//! The trace recorder (docs/JIT_TRACE.md section 4): the protocol and state machine, the prototype opcodes of 4.3, the
//! lockstep check (TR17), the count model (TR5.1) and the snapshots (TR3, TR3a, TR22b, see [`super::snap`]). P3a: the
//! root frame; P3b: `CALL`/`RETURN*` of Lua closures (inlined, 4.4), the `math` intrinsics (TR12), dependency edges at
//! inline time (TR32) and the entry-guard marks (TR6d); decisions in docs/JIT_TRACE_REF.md "P3b decisions".
//!
//! # Protocol
//!
//! The recorder is a [`RecVTable`] consumer ([`VTABLE`]): `rn-core`'s hooked interpreter copy calls [`step`] before
//! every instruction of the recorded frame and [`abort`] when the VM ends the recording (error, hook, frame switch,
//! close). The recording is armed with [`arm`] (what `jit_tr_hot` does at a hot loop head, P4/P6; tests do it from a
//! native). Its state lives in a per-OS-thread cell (one recording per thread, TR16); PI moves it behind `JitSlot.data`
//! without changing this interface. The result is left in a second cell and fetched with [`take_outcome`].
//!
//! ```text
//!   arm  -->  WaitHead (only with RecCfg::wait_head: tests) --pc == H--> Rec --pc == H again--> Closed
//!                                                            |
//!                                                            +--> Aborted(reason)
//! ```
//!
//! A step (1) validates the frame (TR23.5: token, root `CallInfo`, function slot, closure, expected successor pc),
//! (2) checks the previous instruction in lockstep (TR17: the IR interpreter's value of every tracked slot and of every
//! stored-to table / upvalue equals the VM's), (3) closes the loop when `pc == H` again, or (4) records the instruction.
//! Closing produces the *rolled* iteration of 7.8 (`loop_at = None`): `POLL`, `BUDGET n`, the recorded iteration with
//! guards at their instructions, and the writeback list (the slots the iteration wrote and their final refs, which is
//! also the `S_H` map of the peeled layout). P7 turns it into the peeled layout.
//!
//! # Conventions the IR leaves open (decisions, docs/JIT_TRACE_REF.md "P3a decisions")
//!
//! * The running closure is `SLOAD` of the pseudo slot [`FUNC_SLOT`] (type `Lcf`, unchecked): a trace may be entered by
//!   any closure of the proto and TR7 forbids embedding closure addresses.
//! * The TR15 range guard is `UGE uvrel, 16 * nslots` where `uvrel = UVREL uref` is the address of the upvalue's value
//!   relative to the root base (`TOp::Uvrel`, P3c; `interp` reads `Model::uv_rel`).
//! * String constants are `KPTR` instructions of type `ShrStr`.

use super::interp::{self, Model, Val};
use super::ir::*;
use super::mutants;
use super::opt_mem;
use super::snap::{self, SlotMap, SnapMeta};
use crate::fx::{HashMap, HashSet};
use crate::lower::calls::CallEnv;
use crate::lower::{LabelKind, LowerCfg, Lowered};
use rn_core::func::{LClosure, Proto};
use rn_core::instruction::Instruction;
use rn_core::jit_hooks::{self, Abort, RecStep, RecVTable};
use rn_core::meta::Tm;
use rn_core::number::{eq_num, float_to_int, le_num, lt_num, F2I};
use rn_core::state::{Ci, State, StkId, CIST_C, CIST_MMRET, LUA_MINSTACK};
use rn_core::string::StrRef;
use rn_core::table::TableRef;
use rn_core::value::*;
use rn_core::ver::active::OpCode;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// A1: the hash part of a table as the recorder tracks it: per node `(key tag, key payload, chain link, value is empty)` and the
/// `lastfree` index (`Table::hash_image`).
type NrImage = rn_core::table::HashImage;

/// The pseudo slot that `SLOAD` reads the running closure from (the function slot below the root base).
pub const FUNC_SLOT: u16 = u16::MAX;

/// Most recorded steps of one iteration before `TooLong`.
pub const MAX_PATH: usize = 8000;
/// Section 102.2 (`gmtid`): recorded `getmetatable` calls that took the identity-first form (verbose statistics).
pub static GMTID_USED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 105.2 (`dynpol` bits 5 / 7): `dynunroll` sites refused by the nested-loop rules (verbose statistics).
pub static DYNPOL_NESTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Most array elements the lockstep model may *address* (`Charge`, [`RecCfg::max_model_elems`]): the model array of a
/// table is a zero-initialised allocation of its size (untouched pages cost nothing), so this bounds virtual memory;
/// the elements really copied are the ones the IR reads or stores (at most one per recorded instruction).
pub const MAX_MODEL_ELEMS: usize = 1 << 26;
/// Most extent (slots) of a trace (`TooLong`, 4.6).
pub const MAX_EXTENT: usize = 200;
/// Section 131B.1: the head a backward edge at `pc` jumps to (`FORLOOP`, `TFORLOOP`, a backward `JMP`), else `None`.
fn back_edge_head(code: &[u32], pc: usize) -> Option<u32> {
    let i = Instruction(*code.get(pc)?);
    let t = match i.opcode()? {
        OpCode::Forloop | OpCode::Tforloop => pc as i64 + 1 - i64::from(i.bx()),
        OpCode::Jmp if i.sj() < 0 => pc as i64 + 1 + i64::from(i.sj()),
        _ => return None,
    };
    u32::try_from(t).ok()
}
/// Largest integer that converts to a double exactly.
pub(super) const TWO53: i64 = 1 << 53;
/// Section 108.1 (`numwiden`): a widened load of an integer exits unless `|i| < 2^NUMW_SEED_LOG` (the magnitude bound that lets sums and
/// products of a few widened values stay exact in floats without per-operation guards). Shared with the assembler and the IR model.
pub const NUMW_SEED_LOG: u8 = 24;
thread_local! {
    /// Section 108.1: widened loads recorded (verbose statistics).
    pub static NUMW_LOADS: Cell<u64> = const { Cell::new(0) };
    /// Section 108.1: arithmetic over dynamic numbers recorded (verbose statistics).
    pub static NUMW_OPS: Cell<u64> = const { Cell::new(0) };
    /// Section 108.1: dynamic-number stores recorded (verbose statistics).
    pub static NUMW_STORES: Cell<u64> = const { Cell::new(0) };


    /// Section 131B.1 (`retf` bits 13 / 14): side recordings of function-entry families ended at the caller's untraced loop after a pop, and pops
    /// refused into a long loop-free continuation (verbose statistics).
    pub static RETF131_N: [Cell<u64>; 2] = const { [Cell::new(0), Cell::new(0)] };
    /// Section 108.1: dead dynamic-number slots set to nil at a loop end / link instead of a kind guard (verbose statistics).
    pub static NUMW_DEAD: Cell<u64> = const { Cell::new(0) };
}
/// Most IR instructions of a side trace (7.10: side-trace length 1000 IR).
pub const MAX_SIDE_INS: usize = 1000;
/// Deepest inline depth (4.4; the root is depth 0).
pub const MAX_DEPTH: usize = 4;
/// P-E2: most arguments of an inlined `table.pack`.
pub const MAX_PACK: usize = 64;
/// F3: largest preallocated array part (`NEWTABLE C`) a trace allocates (the lockstep model holds a vector of that size).
pub const MAX_NEW_ASIZE: usize = 1 << 12;
/// F3: largest `NEWTABLE B` (hash part of `2^(B-1)` nodes) a trace allocates.
pub const MAX_NEW_HBITS: u32 = 12;
/// P-A: the longest `__index` chain (tables only) a trace follows, and the longest node chain an absent-key proof walks.
pub(super) const MAX_INDEX_CHAIN: usize = 4;
pub(super) const MAX_MISS_CHAIN: usize = 8;

/// Why a recording stopped without a trace (4.6). Reasons that need calls (`CFunc`, `MultRet`, `TailCall` at depth,
/// `Recursion`, `Depth`) and the pipeline (`DepFreed`, `Charge`, `Cap`, `Compile` beyond `const_guard`) belong to later
/// tasks and are listed for completeness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AbortReason {
    /// An opcode outside the recorded set (the raw opcode).
    Nyi(u8),
    /// A call of a C function.
    CFunc,
    /// An operand type or table state that would call a metamethod function, or an error the recorder predicts.
    Metamethod,
    /// String -> number coercion.
    Coerce,
    /// A table with a metatable on a path that needs its absence.
    MetaTable,
    /// Hash-part access (or a non-integer key).
    TableHash,
    /// A nil array element read.
    TableNil,
    /// R2: an integer key outside the array part (data: a table that has not grown yet, not a property of the code: no blacklisting).
    IntMiss,
    /// A store to an empty array slot (a possible insertion).
    Insert,
    /// `VARARG` or a vararg callee.
    Vararg,
    /// A multi-value call or return.
    MultRet,
    /// `TAILCALL`.
    TailCall,
    /// A recursive call.
    Recursion,
    /// Inline depth exceeded.
    Depth,
    /// The root frame returns.
    LeaveFrame,
    /// P-E2: a function-entry recording ended (at the root `RETURN`) before `fnmin` bytecodes: data (a leaf call), not a
    /// fault of the head.
    FnShort,
    /// The loop exited, or a different loop head was reached before `H`.
    LeaveLoop,
    /// A loop head inside the recorded path.
    InnerLoop,
    /// More than the instruction, snapshot, path or extent limits.
    TooLong,
    /// A slot's type at the second visit of `H` differs from its type at the start (TR24c).
    Unstable,
    /// A proto with an edge to the recording was freed.
    DepFreed,
    /// An open upvalue points into the trace's frames.
    UpvalAlias,
    /// A hook was installed.
    Hook,
    /// N3a (RETF): an upvalue store into the region below the root frame was recorded before a `RETF` (the caller's slots would be stale).
    RetfAlias,
    /// Section 89.1 (`lzretfmax`): the recording added more IR instructions after its lazy `RETF` than the budget allows (a long continuation in
    /// the caller); the exit is marked `noretf` and records the native return next time.
    RetfLong,
    /// 5.4: a table whose array accesses were guarded `BITRAS`-clear had the bit set by the recorded path itself (a loop would exit at
    /// every second iteration); the head is re-recorded with plain `ATOUCH`s.
    AtouchFlip,
    /// Section 173AH (`modk`): a divisor local specialised by the recording is written by the recorded path itself (a loop index: the guard would fail at
    /// the next iteration); the head is re-recorded without the specialisation.
    ModkVariant,
    /// An instruction raised.
    Error,
    /// A callback from an unexpected frame or thread (validation, TR23.5).
    Frame,
    /// Lockstep mismatch (TR17).
    Diverge,
    /// The state is closing.
    Close,
    /// A memory or code charge was refused.
    Charge,
    /// `maxtrace` reached.
    Cap,
    /// A later pipeline stage failed (`Compile(reason)`).
    Compile(&'static str),
    /// F2a: a side trace shorter than `TrLimits::sidemin` bytecodes (an opt-in knob, default 0) is not installed.
    SideShort,
    /// F2a: a side recording reached a loop head that has no installed trace (7.8: reaching an untraced head aborts).
    SideUntraced,
    /// P-B: the loop allocates strings in every iteration and the collector steps about as often (a trace would exit at each
    /// allocation: see `RecCfg::storm_step`).
    AllocStorm,
    /// E1 (`recunroll`): an unrolled function-entry recording failed after its root frame's self-call was inlined (a frame of the unroll
    /// chain returned or tail-called before its own self-call, or any other abort in the unrolled part): the recording with `k = 1` would
    /// have ended at that call. Data, not a fault of the head: the per-prototype unroll policy counts it (docs/JIT_TRACE.md section 34.2).
    Unroll,
    /// Section 59 (`reroot`): the root recording completed the path prefix its head must not take again (`RecCfg::avoid`): dropped without penalty,
    /// the next back-edge records again.
    Reroot,
    /// Section 130V: the v2 recorder met a form it does not cover (the old recorder records the head next time; no penalty).
    V2Nyi,
}

impl From<IrAbort> for AbortReason {
    fn from(e: IrAbort) -> AbortReason {
        match e {
            IrAbort::TooLong => {
                super::diag::set_limit("ir");
                AbortReason::TooLong
            }
            IrAbort::ConstGuard => AbortReason::Compile("const_guard"),
        }
    }
}

/// Configuration of one recording.
#[derive(Clone)]
pub struct RecCfg {
    /// Section 59 (`reroot`): a root recording that completes this path prefix (pc, prototype, depth per step) aborts `Reroot`.
    pub avoid: Option<std::rc::Rc<Vec<(u32, usize, u8)>>>,
    /// Section 79.7 (`dynmiss`): the `dynunroll` sites (`Proto.code` address, `FORPREP` pc) banned by the adaptive policy.
    pub dyn_ban: Option<std::rc::Rc<Vec<(u64, u32)>>>,
    /// Section 79.10 (`mfconst`): the extra method keys whose value the region check fixes (constant index, closure address).
    pub mfconst: Option<std::rc::Rc<Vec<(u32, u64)>>>,
    /// Section 89.1 (`lzretf`): the lazy RETF of side recordings of lazy-aware families (set only for such side recordings).
    pub lzretf: bool,
    /// Section 89.1 (`lzretf` bit 1): only into a short continuation of the caller (`cont_short`).
    pub lzretf_short: bool,
    /// Section 89.1 (`lzretf` bit 3): not into a continuation that calls other receiver methods outside a loop (`cont_methods`).
    pub lzretf_loopmeth: bool,
    /// Section 89.1 (`lzretf` bit 4): not into a bare `RETURN0` continuation.
    pub lzretf_noret0: bool,
    /// Section 89.5 (`lzretf` bit 5): a quarter of `lzretfmax` after a pop into a call outside a loop of the caller.
    pub lzretf_noalloc: bool,
    /// Section 108.1 (`numwiden` bit 1): the prototypes (`Proto.code`) whose number field loads are widened.
    pub numsites: Option<std::rc::Rc<std::cell::RefCell<crate::fx::HashSet<u64>>>>,
    /// Section 77.3 (`uvk`): read-only upvalues of a closure held by identity are constants (bit 0); bit 1: not in the root frame of the
    /// recording (no identity guard on the root closure); bit 2: not in side recordings; bit 3: a new identity guard only on a closure created
    /// by a main chunk.
    pub uvk: u32,
    /// Section 116.3 (`gcdefer` with sinking on): the heap's deferred collector step of trace allocations (set when a recording starts).
    pub gcdefer: bool,
    /// Section 118 (`coent`): the knob's bits (bits 1 / 2: stitch at `coroutine.yield` / a `coroutine.wrap` function in a root recording).
    pub coent: u32,
    /// N6: dynamic short-string keys record as `HREFV` (`RUSTYNAIL_JIT_HREFV=0` turns it off: every computed key is specialised on
    /// its address by an `EQREF`, as before).
    pub hrefv: bool,
    /// Constant folding while recording (`-fold`).
    pub fold: bool,
    /// CSE while recording (`-cse`).
    pub cse: bool,
    /// Number of in-place re-records after `Unstable` (TR24c): the recorder restarts at `H` with the types the
    /// finished iteration produced. `0`: the recording aborts with `Unstable` and the driver re-arms (3.3, `rerec`).
    pub restarts: u32,
    /// `+verify`: a lockstep mismatch is a panic instead of `Abort::Diverge`.
    pub verify: bool,
    /// BUNDLE-M C1: run the lockstep cross-check (TR17). Off: the step only does the bookkeeping the recorder itself depends on
    /// ([`Rec::light_new`]); the IR is the same.
    pub lockstep: bool,
    /// The tier-1 block structure of the root proto (any code version has the same, `BlockSig`); computed by
    /// [`lower_for_landing`] when `None`.
    pub landing: Option<Rc<Lowered>>,
    /// Section 111B-R (`tlpred` bit 3): the IR limit of this side recording ([`MAX_SIDE_INS`], or a quarter of it for a predicted one).
    pub side_ins: usize,
    /// Section 160R (`snapwaste`): a root recording is abandoned (`TooLong`) when its snapshot table holds more than this many snapshots (0 = no cap).
    pub snap_cap: u32,
    /// The driver's side of TR32 / TR4b (see [`DepHooks`]); `None`: inlining records no edges (tests, standalone use).
    pub deps: Option<DepHooks>,
    /// F2a: record a side trace from the pc `arm` is given (a hot exit of a parent trace) instead of a loop from its
    /// head; `None`: a root loop (every other field of this configuration applies to both).
    pub side: Option<SideCfg>,
    /// F2b: nest linking for a **root** recording: reaching a loop head of the root frame (other than `H`) whose root
    /// trace is installed ends the recording with a link into it (`Recorded.side`, 7.8 "Nests"); a head without a
    /// trace keeps the prototype's behaviour (`InnerLoop`). `None`: no linking (prototype shape, tests).
    pub nest: Option<HeadQuery>,
    /// F2b: linking exits: a root recording that, inside an inlined frame, reaches a loop head of that frame's prototype
    /// whose root trace is installed ends with an exit that materialises the frames and continues at that head's
    /// dispatch cell (heapsort's `sift`). The question is asked for (prototype, pc).
    pub nest_frame: Option<FrameHeadQuery>,
    /// See `nest_frame_sides`.
    pub nest_frame_roots: bool,
    /// T9 (`TrLimits::innerlink` bit 0, docs/JIT_TRACE.md section 47): a root recording that reaches, inside an inlined frame, the `FORPREP` of a counted
    /// loop with data-dependent bounds whose loop head (the instruction behind the `FORPREP`) has an installed root trace records the prep and links
    /// into that trace at the next step with the frame-linking exit of `nest_frame` (which must be set), instead of aborting `InnerLoop`.
    pub inner_link: bool,
    /// T9 (`TrLimits::innerlink` bit 3): `inner_link` in side recordings after their `RETF` or into a head a root trace links into (the side trace
    /// ends with the frame-linking exit behind the prep).
    pub inner_link_sides: bool,
    /// T9 (`TrLimits::innerlink` bit 1): the side recording belongs to a family whose root head is entered by a root trace's frame-linking exit
    /// (`HeadData::linked_in`): at its root `RETURN` it pops into the caller (`RETF`, also on 5.4, also inside a recursion and in a function-entry
    /// family) when the caller's innermost loop around the call has an installed root trace (the return half of `inner_link`), at any length.
    pub inner_ret: bool,
    /// F2b: stitching at a C function call: a root recording that has executed at least this many bytecodes when it
    /// reaches a `CALL` of a C function it cannot record ends with an always-taken exit at the `CALL` (tier 1 performs
    /// the call and runs on to the next dispatch of the head). 0: off (the call aborts the recording, `CFunc`).
    pub stitch_min: u32,
    /// F4: recursion unroll: a call of a prototype that is already on the frame stack `unroll` times (the root counts)
    /// is not inlined: the recording ends there with a stitching exit (or aborts `Recursion` when it cannot stitch).
    /// 0: any recursion aborts `Recursion` (the prototype's rule).
    pub unroll: u32,
    /// P3 (`ncallee`): callee identity guards (`EQREF`) never use the entry snapshot (see [`TraceIr`] TR6d): a callee mismatch is an ordinary body exit.
    pub ncallee: bool,
    /// P2 bundle 2 (`uvsep`): a `UREF` carries the identity of the real `UpVal` it was recorded on (`aux`), for the loop optimiser's guarded disjointness.
    pub uvsep: bool,
    /// P-E: inlining depth limit (`maxdepth`, at most [`exit::MAX_FRAMES`]); 0 = the default [`MAX_DEPTH`].
    pub max_depth: u32,
    /// P-E2: a function-entry root: the head is pc 0 of the root frame's prototype and the recording ends, with the
    /// stitching-style exit, before the `RETURN` / `TAILCALL` of the root frame (tier 1 performs the return).
    pub fn_root: bool,
    /// P-M3: native self-recursion: the first self-call of the root frame of a function-entry recording ends the
    /// recording with a native frame push (`TraceIr::rec_call`); with `rec_only` nothing else of a function root is
    /// recorded (a recording that reaches the root's `RETURN` / `TAILCALL` or a stitching point aborts).
    pub rec_native: bool,
    /// P-M3: function-entry heads exist for native recursion only (`fnroot = 0`).
    pub rec_only: bool,
    /// P-M3: the root is a continuation head (the pc after a self-`CALL`).
    pub rec_cont: bool,
    /// P-M3: continuation heads and native returns exist (`reccont`).
    pub rec_conts: bool,
    /// R2: a native self-call of the root prototype was recorded before (`recany` gates native returns on it).
    pub rec_seen: bool,
    /// E1 (`recunroll`, docs/JIT_TRACE.md section 34): the unroll factor `k` of a function-entry recording of native recursion: the self-call of
    /// the root frame is inlined up to `k - 1` times (the unroll chain) and the native push happens at depth `k - 1`. 1 = no unrolling.
    pub rec_unroll: u32,
    /// E2 (`idfold`, docs/JIT_TRACE.md section 34): the self upvalue of the root prototype whose `GETUPVAL` folds to the running closure in a
    /// frame that runs the root closure (`None`: no folding; the family rule and the checked entries are the driver's).
    pub idfold: Option<u8>,
    /// E2: the family's region invariant is in force (folding on, or a folded trace of the family installed): every native push and every
    /// inlined frame of the unroll chain is guarded by identity with the closure of the frame that calls (so every frame of a region runs the
    /// closure its checked entry verified).
    pub idfold_ident: bool,
    /// E5 (`midfold`, docs/JIT_TRACE.md section 35.4): the constant index of the root prototype's method key whose `SELF` on register 0 of the
    /// root frame folds to the running closure (`None`: no folding).
    pub midfold: Option<u32>,
    /// Section 75.12 (`mfkeys`): the other method keys of the family (constant index, key address, holding table address), while folding is on.
    pub mfkeys: Option<std::rc::Rc<Vec<(u32, u64, u64)>>>,
    /// E5: the family's method invariant is in force: every native push passes its frame's own register 0 (unchanged) and is guarded by
    /// identity with the running closure; pushes from inlined frames are not made.
    pub midfold_ident: bool,
    /// J2-2: most IR instructions of this recording (0 = the general limit): a deep recording's bound.
    pub max_ins: usize,
    /// BUNDLE-N (`TrLimits::retf`): bit 0 = a side recording that reaches the `RETURN` of its root frame executes `RETF` (the pop is native and the
    /// recording goes on in the caller).
    pub retf: u32,
    /// Section 76.11 (`TrLimits::hdrcse`): reuse header loads of the recording until a header barrier.
    pub hdrcse: bool,
    /// Section 113C (`TrLimits::nofwd` bit 2, with `fwd`): forwarding while recording (`opt_mem::RecFwd`).
    pub rfwd: bool,
    /// N3a: (prototype, pc) head query for the root frame of a side recording AFTER a `RETF` (its root is the caller `C`, not the entry
    /// prototype the side configuration's `head_state` is bound to).
    pub retf_head: Option<FrameHeadQuery>,
    /// F1: `floor` / `ceil` / float `//` as the inline `FFLOOR` (the CPU has SSE4.1).
    pub f1floor: bool,
    /// Section 78.1 (`stitch` bit 0): this root recording starts at a continuation head of a prototype that never recursed (a generic root:
    /// it ends at its root `RETURN` with a pop or the stitching exit).
    pub cont_gen: bool,
    /// Section 78.1 (`stitch` bit 1): a side recording of a loop root stitches at a C call it cannot record (after [`super::cache::STITCH_SIDE_MIN`] steps).
    pub side_cstitch: bool,
    /// Section 78.1 (`stitch` bit 2): the end of a `gmatch` iteration is recorded in side recordings of the loop's frame (`GMATCH_END`).
    pub gm_end: bool,
    /// Section 78.1 (`stitch` bit 3): the root `RETURN` of a generic continuation root or of a side recording pops into the caller when its loop
    /// around the `CALL` is traced (`RETF`), else ends with the stitching exit before the `RETURN`.
    pub cont_ret: bool,
    /// Section 78.1 (`stitch` bit 3): the state of a continuation head of a non-recursive prototype (`cache::cont_head_traced`); a pop links into it.
    pub cont_head: Option<FrameHeadQuery>,
    /// Section 78.2 (`fnleaf`): the minimum length of a function-entry recording that entered no Lua callee (`None`: `fn_min` applies to every
    /// recording).
    pub fn_min_leaf: Option<u32>,
    /// Section 78.4 (`outerlink`): side recordings pass the untraced head of an outer loop of a traced inner loop (see [`super::cache::TrLimits::outerlink`]).
    pub outer_link: bool,
    /// P-E2: fewest bytecodes a function-entry recording must execute (shorter ones abort `LeaveFrame`).
    pub fn_min: u32,
    /// P-B: bytes the collector lets the program allocate between two steps (`Heap::jit_gc_step_hint`) when the allocation storm guard is on
    /// (`TrLimits::allocguard`, not in a GC stress mode), else 0. A recording whose string allocations per iteration (estimated
    /// at [`STORM_BYTES`] each) times [`STORM_FACTOR`] exceed it aborts `AllocStorm`.
    pub storm_step: usize,
    /// Section 137K: the options of the recording (constants of the process limits in a build without `jit-knobs`, where the field does not exist and
    /// [`RecCfg`] dereferences to [`REC_PROCESS`]).
    #[cfg(feature = "jit-knobs")]
    pub o: RecOpts,
}

/// P-B: estimated bytes of one string a class-A helper allocates (header + a typical short body).
pub const STORM_BYTES: usize = 48;
/// P-B: a trace is not worth recording when the collector steps more often than every `STORM_FACTOR` iterations.
pub const STORM_FACTOR: usize = 4;
/// T8: bit of a `pend_str` entry (a VM slot index) that says the helper result is the packed `FINDP` word of the two result slots starting there.
const FINDP_PACK: usize = 1 << 62;
/// T8: bit of a `pend_str` entry that says the helper result is a literal the recorder computed (`FINDM`: the VM slot holds the matched string, not the span).
const FINDP_LIT: usize = 1 << 61;

/// [`HeadQuery`] for any prototype: is `pc` of this prototype a loop head with an installed root trace?
pub type FrameHeadQuery = Rc<dyn Fn(&mut State, &Proto, u32) -> Option<bool>>;

/// The question a side recording asks the trace cache when it reaches a pc of the root frame: `None` = not a loop head,
/// `Some(true)` = a head whose root trace is installed (the recording ends with a link into it), `Some(false)` = a head
/// without a trace (the recording aborts, 7.8).
pub type HeadQuery = Rc<dyn Fn(&mut State, u32) -> Option<bool>>;

/// Configuration of a side recording (F2a, 7.8).
#[derive(Clone)]
pub struct SideCfg {
    /// Root-relative slots whose type the parent's exit snapshot fixes (the exit stub stores them with these tags): the
    /// side trace's `SLOAD`s of them need no typecheck. Slots of the stack the snapshot does not restore keep their
    /// checked `SLOAD`.
    pub known: Vec<(u16, Ty)>,
    /// Exact constant / `KPTR` values the parent exit snapshot guarantees in root-relative slots.
    pub consts: Vec<(u16, Ty, u64)>,
    /// Alias groups `(slot, group_id)` of root-relative slots guaranteed to hold identical values at side-trace entry.
    pub aliases: Vec<(u16, u16)>,
    /// Parent-proven table header / shape / constant-ASTORE / __index-method facts at side-trace entry.
    pub mem: super::exit::SideMemFacts,
    /// See [`HeadQuery`].
    pub head_state: HeadQuery,
    /// Fewest bytecodes the finished side trace must execute (`TrLimits::sidemin`; 0 for a prelude).
    pub min_len: u32,
    /// S1: the inlined frames the exit left virtual (outermost first); the recording starts inside the innermost one. Empty:
    /// the exit is in the root frame.
    pub frames: Vec<super::cache::SideFrame>,
    /// S1: what the parent's entry checks guarantee (stack extent, spare `CallInfo` nodes); a side trace with frames runs
    /// without entry checks, so a recording that needs more aborts `TooLong` / `Depth`.
    pub max_extent: u16,
    /// See `max_extent`: spare `CallInfo` nodes.
    pub max_ci: u8,
    /// H1: fewest bytecodes of a side trace with frames that ends at a stitching exit (`TrLimits::framemin`).
    pub frame_min: u32,
    /// R1 (`regcarry`): the slots the parent's exit hands over in registers (`SideStart::carry`): slot, type, where the exit map has the value. Empty: none.
    pub carry: Vec<(u16, Ty, CarrySrc, bool)>,
    /// Section 50 (`slink`): `carry` is for a carry link only (`cache::SideStart::carry_link`); frames may be virtual.
    pub carry_link: bool,
    /// Section 52 (`resink`): the sunk tables of the parent's exit the recording replays (`cache::SideStart::replay`); empty: none.
    pub replay: Vec<super::exit::ReplayTab>,
}

/// What a closed side recording adds to [`Recorded`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SideInfo {
    /// The pc the side trace starts at (the parent's exit pc, in the root frame).
    pub start_pc: u32,
    /// `rem(start_pc)` of the tier-1 label it is entered at (0 for a pre-count head label): the instructions tier 1 had
    /// prepaid for the rest of that block. The segment's `BUDGET` charges `n - start_rem` (3.7, F2a decisions).
    pub start_rem: u32,
    /// The loop head the trace ends at (its `cell[H]` is the link target) and the snapshot of the link's `POLL`.
    pub link_pc: u32,
    /// Snapshot of the poll before the link: the empty map at `link_pc`, uncharged.
    pub link_snap: u32,
    /// The prototype `link_pc` belongs to (the root's for a link in the root frame).
    pub link_proto: ProtoKey,
    /// F2b: a linking exit: `link_snap` materialises inlined frames (it is the trace's last, always-taken exit) and the
    /// target is a head of an inlined callee's prototype.
    pub frame_link: bool,
    /// P-E2: the side trace ends with an always-taken exit before the root frame's `RETURN` / `TAILCALL` (function-entry
    /// root family) instead of a link: `link_snap` is that exit, there is no target cell.
    pub no_link: bool,
    /// S1: the prototype `start_pc` belongs to (the innermost virtual frame's; the root's when `frameful` is false).
    pub start_proto: ProtoKey,
    /// S1: the trace starts inside inlined frames that are virtual at its entry (no entry checks).
    pub frameful: bool,
    /// A2: the stack tag of every root-relative slot below 256 the parent chain guarantees when the trace is entered
    /// ([`ENTRY_TAG_UNKNOWN`]: nothing; [`ENTRY_TAG_NIL`]: some nil variant; else the exact tag byte): `SideCfg::known`.
    pub entry_tags: [u8; 256],
}

/// [`SideInfo::entry_tags`]: nothing is known about the slot.
pub const ENTRY_TAG_UNKNOWN: u8 = 0xFD;
/// [`SideInfo::entry_tags`]: the slot holds some nil variant.
pub const ENTRY_TAG_NIL: u8 = 0xFE;

/// The edge-registering hook of [`DepHooks`].
pub type RegisterFn = Rc<dyn Fn(&mut State, &Proto) -> bool>;

/// What the recorder needs from the trace cache (P6) to keep TR32: the driver builds it from `cache::register_dep` and
/// `cache::rec_aborted` ([`cache_hooks`]).
#[derive(Clone)]
pub struct DepHooks {
    /// Called **when the recorder inlines** a call to `callee` (not at install): make sure the prototype has a
    /// descriptor (TR4b: compile it to tier 1) and register the edge against the active recording. `false`: refused
    /// (`register_dep` returned false, the compile was refused): the recording aborts with [`AbortReason::DepFreed`].
    pub register: RegisterFn,
    /// Polled before every step: `false` once the recording was flagged because a dependency was freed (TR32).
    pub alive: Rc<dyn Fn(&mut State) -> bool>,
}

/// Resolves an inlined callee to its descriptor handle (`None`: it has none, the compile was refused).
pub type ResolveFn = Rc<dyn Fn(&mut State, &Proto) -> Option<super::cache::ProtoRef>>;

/// [`DepHooks`] over the trace cache for recording `id`: `resolve` maps an inlined callee to its descriptor handle. The
/// hooks only call `cache::register_dep` and `cache::rec_aborted`.
pub fn cache_hooks(id: super::cache::TrId, resolve: ResolveFn) -> DepHooks {
    DepHooks {
        register: Rc::new(move |st, p| match resolve(st, p) {
            Some(pr) => super::cache::register_dep(st, id, pr),
            None => false,
        }),
        alive: Rc::new(move |st| !super::cache::rec_aborted(st, id)),
    }
}

/// Section 137K: the options of a recording that are functions of the limits alone (the rest of [`RecCfg`] depends on the head, the family and
/// the state). With the `jit-knobs` feature they are a field of the configuration ([`RecCfg::o`], set from the state's limits, varied by the
/// tests); without it they are the constant [`REC_PROCESS`] and every test of one folds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecOpts {
    /// Section 79.7 (`dynpol`): static per-site policy bits of `dynunroll`.
    pub dynpol: u32,
    /// F4 (`snapprune`): the snapshots of the root frame leave out the dead numeric temporaries (`snap::prune_snaps`).
    pub snapprune: bool,
    /// Section 111A-L (`prunenil`): dead temporaries holding collectables are restored as nil.
    pub prunenil: bool,
    /// Section 184AS (`snaplive`): see [`TrLimits::snaplive`].
    pub snaplive: u32,
    /// F4 experiment (`snapprune=2`): dead *locals* are pruned as well (`debug.getlocal` of a dead local then shows a stale value).
    pub snapprune_locals: bool,
    /// B1 (`pureb`): `string.byte` ranges guard `j <= #s` once and emit unguarded, DCE-able `LIB BYTE` ops ([`super::ir::F_PUREB`]).
    pub pureb: bool,
    /// Section 163V (`bytenopush`): see [`super::cache::TrLimits::bytenopush`].
    pub bytenopush: bool,
    /// Section 167Z (`libnopush`): [`Rec::lib_tail`] does not define the native's pushed copy of the first result when it is stale.
    pub libnopush: bool,
    /// Section 181AP (`convzero`): [`Rec::ins`] records `CONV(i) + 0.0` as the `CONV`.
    pub convzero: bool,
    /// Section 171AF (`modk`): bit 0 = a loop-invariant divisor local is specialised to its constant, bit 1 = inline float `% 2^k`.
    pub modk: u32,
    /// B2 (`opencall`): the `snapprune` liveness lets an open-result `CALL` define every register from `A` up.
    pub opencall: bool,
    /// Section 75 (`oframe`): snapshots leave out the slots at or above the top of their innermost frame.
    pub oframe: bool,
    /// Section 75.7 (`dynunroll`): the trip-count bound of an inlined `for` whose bounds are not trace constants (0: none).
    pub dynunroll: u32,
    /// Section 75.9 (`recinl`): unroll-chain depth of continuation / loop recordings (0 / 1: off).
    pub recinl: u32,
    /// Section 83.2 (`chainloop`): trip-count bound of a counted loop with run-time bounds in a chain frame (0: none).
    pub chainloop: u32,
    /// Section 83.3 (`sidesub`): side recordings inside chain frames extend the chain.
    pub sidesub: bool,
    /// Section 89.1 (`lzretfmax`): IR budget after a lazy `RETF` (0: none).
    pub lzretfmax: u32,
    /// Section 75.10 (`sidepush`): native pushes from side recordings that start inside chain frames.
    pub sidepush: bool,
    /// Section 75.13 (`mfdeep`): E5's fold in chain frames called with the root closure on the root receiver.
    pub mfdeep: bool,
    /// Section 75.14 (`mfshare`): repeated `mfkeys` lookups of one key share the first value.
    pub mfshare: bool,
    /// Section 79.1 (`chainlive`): the push writeback leaves out the callee's dead numeric temporaries.
    pub chainlive: bool,
    /// Section 79.3 (`rootproto`): a call of the root frame's own closure ref takes no prototype guard.
    pub rootproto: bool,
    /// Section 101.1 (`tailf0`): TAILF before any pop (a side recording's root `TAILCALL` of a Lua closure).
    pub tailf0: bool,
    /// Section 101.1 (`tailf0` bit 1): ... only of a callee loaded by `GETUPVAL` / `GETTABUP` (not a method or table dispatch).
    pub tailf0_static: bool,
    /// Section 111B.6 (`recx`): [`super::cache::TrLimits::recx`].
    pub recx: u32,
    /// Section 120A (`uvge`): [`super::cache::TrLimits::uvge`].
    pub uvge: bool,
    /// Section 102.2 (`gmtid`): `getmetatable(t) == r` guards the identity first and proves `__metatable` absent on `r`.
    pub gmtid: bool,
    /// Section 108.1 (`numwiden`): dynamic numbers (the bits of `TrLimits::numwiden`).
    pub numwiden: u32,

    /// Section 79.4 (`mfside`): E5's fold in any frame of the root prototype under a guard that its register 0 is the root's.
    pub mfside: bool,
    /// Section 116.2 (`recq`, [`super::cache::TrLimits::recq`]): the collector keeps freed watched objects allocated until the recording ends.
    pub recq: bool,
    /// S4 (`shapeguard`): a table's `HREFK`s are covered by one `HSHAPE` guard on its layout id and skip the key compare (`TrLimits::shapeguard`; off for a
    /// family that was demoted, `cache::shape_miss`).
    pub shape: bool,
    /// Ignore steps until the root frame reaches the loop head (tests arm earlier than `H`); production arms at `H`
    /// and a first step elsewhere aborts.
    pub wait_head: bool,
    /// P-G: take the block structures of the root and of inlined callees from the prototypes' caches
    /// (`cache::landing_cached`; always on in the pipeline) instead of lowering them again.
    pub landcache: bool,
    /// Most array elements the lockstep model may address in total (`Charge`); [`MAX_MODEL_ELEMS`] in production.
    pub max_model_elems: usize,
    /// C38 slice 1 (`sidenest`): `nest_frame` also applies to a **side** recording: reaching, inside an inlined frame of a side trace, a loop head of that
    /// frame's prototype whose root trace is installed ends the side trace with the same linking exit (instead of unrolling the loop under `loopany`
    /// or aborting `InnerLoop`). `nest_frame_roots`: the query applies to root recordings (`nest >= 2`).
    pub nest_frame_sides: bool,
    /// T9 (`TrLimits::innerlink` bit 2): `inner_link` also for a loop of a frame deeper than the root frame's callee.
    pub inner_deep: bool,
    /// Section 186AU (`TrLimits::innerlink` bit 6): the prep link of `innerlink` bit 0 is taken only into a loop of a recursive prototype (raytrace's `trace`: the
    /// render loop's root trace inlines it); a non-recursive callee (nbody's `advance` called from a one-line loop) pays the link hop for nothing.
    pub inner_rec_only: bool,
    /// Section 86.3 (`TrLimits::innerlink` bit 4): a backward edge of a `while` / `repeat` loop of an inlined frame whose target is a loop head (or
    /// the function-entry head, when the loop starts the function) of its prototype with an installed root trace ends the recording with the
    /// frame-linking exit into that trace at the next step, instead of unrolling the loop or aborting `InnerLoop`.
    pub back_link: bool,
    /// Section 86.3 (`TrLimits::innerlink` bit 5): at a frame-linking exit, the tables in registers of the linked frame that are dead temporaries at
    /// the head (the liveness of [`super::cache::prune_cached`]) are stored as nil (a sunk record that died in the frame is not materialised).
    pub link_dead_nil: bool,
    /// T5 (`TrLimits::t5`): bit 0 = `GETTABLE` with an object key, bit 1 = `SETTABLE` over a present object key, bit 2 = insertion of an object key.
    pub objkey: u32,
    /// P-E: backward edges of inlined callees' loops that are unrolled per recording (0 = none: `InnerLoop`).
    pub loop_unroll: u32,
    /// BUNDLE-L (`cloreuse`): the callee guard of an inlined call compares with a closure already held by the trace when it is the same object (see `call_lua`).
    pub cloreuse: bool,
    /// R2: native `RETURN0` (`TrLimits::recany`).
    pub rec_any: bool,
    /// B3-4: `CONCAT` takes number operands itself (no `SNEW` per number; `TrLimits::cnum`).
    pub cnum: bool,
    /// R2: stores into existing hash nodes that hold nil are recorded (`TrLimits::nilstore`).
    pub nil_store: bool,
    /// F5: an `HSTORE` into a node with a non-nil recorded value takes the `__newindex` guard of the table instead of the old-value check (`TrLimits::hstoreguard`).
    pub hstore_mt: bool,
    /// K5: a store over a slot the recording already proved non-nil takes no `__newindex` guard (`TrLimits::slotlive`).
    pub slot_live: bool,
    /// Section 93.2 (`smallkeys`): the largest `lsizenode + 1` whose absent-key proofs are the keys of every node (0: off).
    pub smallkeys: u8,
    /// Section 93.2 (`smallkeys` bit 2 of the knob value + 4): a `SELF` lookup covers whatever the cost.
    pub smallkeys_self: bool,
    /// P-E2: record `table.pack(...)` of a fixed argument count (see `Rec::pack_call`).
    pub pack: bool,
    /// N7: record `ipairs(t)` / `pairs(t)`, `TFORPREP` and the end of a traversal (see `Rec::gfor_call`).
    pub gfor: bool,
    /// P-O: record `pcall` / `xpcall` of a Lua closure (see `Rec::pcall_call`).
    pub pcall: bool,
    /// N3: record metamethods that are Lua closures (`__add` ... `__concat`, `__len`, ...) as inlined frames (see `Rec::mm_push`).
    pub mm: bool,
    /// N3b: record `setmetatable(t, mt)` (see `Rec::setmt_call`).
    pub setmt: bool,
    /// F1: `x ^ 2` is `x * x`.
    pub f1pow: bool,
    /// F1: `math.sin` / `cos` / `exp` / `log` and `math.min` / `math.max` of more than two arguments.
    pub f1math: bool,
    /// F1: `string.len(s)` / `s:len()`.
    pub f1strlen: bool,
    /// BUNDLE-G1: `string.format("%s", s)`.
    pub g1fmt: bool,
    /// F2: record integer `math.random(m [, n])` as a helper call (0 = the stitching C call)
    pub f2rand: bool,
    /// BUNDLE-GM: record the `gmatch` iterator step of a generic `for` as a helper call.
    pub gmatch: bool,
    /// F2: inline `string.byte(s, i)` (a bounds check and a load, the helper is the slow path)
    pub f2byte: bool,
    /// F2: record `assert(v, ...)` of a truthy first argument as a type guard (0 = the stitching C call)
    pub f2asrt: bool,
    /// F2: record `rawget` / `rawset` / `rawequal` as inline loads and stores (0 = the stitching C call)
    pub f2raw: bool,
    /// BUNDLE-A: `tonumber(string)` / `next(t [, k])` / plain `string.find` recorded (`TrLimits::libnum` / `libnext` / `libfind`).
    pub libnum: bool,
    pub libnext: bool,
    pub libfind: bool,
    /// BUNDLE-C: `string.format` of a constant format of `%d %x %X %s %c` items recorded (`TrLimits::tfmt`).
    pub tfmt: bool,
    /// BUNDLE-H (`TrLimits::libcall` bit 0): n-ary `string.char`, `math.random()`, `string.lower` / `upper` / `reverse` / `rep` recorded.
    pub libcall: bool,
    /// BUNDLE-H (`TrLimits::libcall` bit 3): `string.rep` recorded too (its result length class varies in typical loops: the kind guard then exits).
    pub libcall_rep: bool,
    /// BUNDLE-R (`TrLimits::libcall` bit 4): the result length class of a recorded `string.rep` is a guard of the trace on the computed length (an ordinary exit that gets side traces), not only the helper's refusal.
    pub libcall_repcls: bool,
    /// BUNDLE-R: the whole `libcall` mask (bit 5 `table.unpack`, bit 6 `table.move`, bit 7 failing `tonumber`, ...).
    pub libcall_mask: u32,
    /// BUNDLE-N: root `RETURN`s a recording may turn into `RETF`.
    pub retfmax: u32,
    /// Section 39.1 (T1, `TrLimits::retfsel`): a function-entry family's side recording may pop its root frame where the selector allows it
    /// ([`super::cache::retf_sel_rule`]; the caller's head state comes from `retf_head`, so the selector is off without it).
    pub retf_sel: bool,
    /// BUNDLE-V V2 (`TrLimits::upbar`): record `SETUPVAL` of a collectable value into a real upvalue cell (`USTORE` + the upvalue write barrier).
    pub upbar: u32,
    /// Section 111A-L (`TrLimits::farr`): float loads from float arrays (`rn_core::table::BITFARR`) are recorded without their tag check.
    pub farr: bool,
    /// Section 113C: `TrLimits::hdrlib` (with `opt_mem::HDR_TNEXT`) for the barriers of [`RecCfg::rfwd`].
    pub rfwd_hdrlib: u32,
    /// Section 113C: `TrLimits::selfst` for [`RecCfg::rfwd`].
    pub rfwd_selfst: bool,
    /// Section 151A.1: `TrLimits::fwdnil` for [`RecCfg::rfwd`].
    pub rfwd_fwdnil: bool,
    /// BUNDLE-K L1 (`lazyci` on): `RETF` does not pop into a caller that may be lazy-aware (the `lazyci` value; bit 2: E4 `lazyloop`, a
    /// prototype with loops may be lazy-aware too).
    pub retf_nolazy: u32,
    /// F2: record `getmetatable(t)` of a table as inline loads (0 = the stitching C call)
    pub f2mt: bool,
    /// F2: record string comparisons (long-string `==`, `<`, `<=`) with a helper (0 = the Nyi abort)
    pub f2cmp: bool,
    /// N3b: record `return f(...)` of a recorded native in an inlined frame (see `Rec::tailcall`).
    pub tailnat: bool,
    /// M1: `RETURN` with the close flag in an inlined frame (see `Rec::ret`).
    pub closeret: bool,
    /// Section 127B.2 (`closrec`): record `CLOSURE` as the `LIB closure` helper (see `Rec::closure_op`).
    pub closrec: bool,
    /// Section 129B.1 (`closrec` bit 1): also main-chunk parents, inherited upvalues and more than two upvalues.
    pub closrec_ext: bool,
    /// BUNDLE-N (K2: the pipeline always sets 3): bit 0 = a `TAILCALL` of a table with a Lua `__call` is recorded; bit 1 = a `TAILCALL` into a vararg Lua function is recorded.
    pub tailx: u32,
    /// BUNDLE-N: an `__index` Lua closure is also inlined at chain depth > 1 (K2: the pipeline always sets 7; bit 1 = `rawget(t, shortstring)` is recorded; bit 2 = a metamethod frame may repeat a prototype on the frame stack up to `unroll`).
    pub idxdeep: u32,
    /// M1: generic `for` loops (`ipairs` / `pairs`) of inlined callees are unrolled.
    pub gfor_inl: bool,
    /// BUNDLE-Q: `TFORCALL` of a Lua closure is recorded (always on in the pipeline).
    pub gfor_lua: bool,
    /// M1: the inlining depth limit ends the recording with a stitching exit instead of aborting `Depth`.
    pub depth_stitch: bool,
    /// Section 158L (`leafdepth`): a callee without calls may sit one frame beyond `max_depth`.
    pub leaf_depth: u32,
    /// M1: every backward edge of an inlined callee (`while`, `repeat`) is unrolled, up to `loop_unroll` per recording.
    pub loop_any: bool,
    /// DYNMASK: dynamic short-string keys use the run-time mask `HREFV` (`HREF_DYN`), loads of absent keys read the static nil node (`HREF_NIL`), absent dynamic stores are `NEWREF`.
    pub dynmask: bool,
    /// M1: an array element that is nil is recorded as an `ALOAD` of type nil.
    pub nilload: bool,
    /// B2: an array read of a non-nil element has no `metatable == 0` guard.
    pub b2mt: bool,
    /// BUNDLE-S S2 (`amt`): array reads and stores of a table with a metatable are recorded (non-nil element: raw; nil element: the TR14 flag guard).
    pub amt: bool,
    /// M1: a side recording of a loop root ends with a stitching exit at a recursive call beyond the unroll limit.
    pub side_stitch: bool,
    /// M1: the least number of recorded steps for it.
    pub side_stitch_min: u32,
    /// BUNDLE-F (`stitch0`): see [`TrLimits::stitch0`].
    pub stitch0: bool,
    /// Section 92.2 (`libsite`): copied into [`TraceIr::lib_site`] at the close (the exit-site classes read it).
    pub lib_site: bool,
    /// Section 78.1 (`stitch` bit 4): `string.format` of a constant short format without `%` is recorded (the result is the format).
    pub fmt0: bool,
    /// Section 78.1 (`stitch` bit 3): a generic `for` of an inlined frame whose loop head has a root trace: the `TFORPREP` (and the first
    /// iterator call) is recorded and the next step, the head, ends with the frame-linking exit (as `innerlink` does for `FORPREP`).
    pub tprep_link: bool,
    /// Section 84.2 (`mrset`): open-result `string.byte` and `SETLIST B=0` with the `ASIZE` growth (see [`super::cache::TrLimits::mrset`]).
    pub mrset: bool,
    /// Section 84.2 (`mrset` bit 1): also open lists left by `VARARG` (`{ ... }`).
    pub mrset_va: bool,
    /// A1: lower the `NEWREF` of a short-string key into a table allocated by the same trace to stores at record-time-known nodes
    /// (see `Rec::nr_plan`).
    pub nrinline: bool,
    /// P1 (`presize`, docs/JIT_TRACE.md section 32): note what the VM did at each helper `NEWREF` of a constant key into a table of this
    /// trace (the pass `presize` turns a group of them into one presizing insertion and inline plans), and leave out the `__newindex`
    /// guard of a `NEWREF` that only the previous `NEWREF` into the same table and pure instructions separate from the last one.
    pub presize: bool,
}

impl Default for RecOpts {
    /// The values of a bare [`RecCfg::default`] (the unit tests of the recorder).
    fn default() -> RecOpts {
        RecOpts {
            dynpol: 0,
            snapprune: false,
            prunenil: false,
            snaplive: 0,
            snapprune_locals: false,
            pureb: super::cache::PUREB_PROCESS != 0,
            bytenopush: super::cache::BYTENOPUSH_PROCESS != 0,
            libnopush: super::cache::LIBNOPUSH_PROCESS != 0,
            convzero: super::cache::CONVZERO_PROCESS != 0,
            modk: super::cache::MODK_PROCESS,
            opencall: super::cache::OPENCALL_PROCESS != 0,
            oframe: super::cache::OFRAME_PROCESS != 0,
            dynunroll: super::cache::DYNUNROLL_PROCESS,
            recinl: super::cache::RECINL_PROCESS,
            chainloop: super::cache::CHAINLOOP_PROCESS,
            sidesub: super::cache::SIDESUB_PROCESS != 0,
            lzretfmax: super::cache::LZRETFMAX_PROCESS,
            sidepush: super::cache::SIDEPUSH_PROCESS != 0,
            mfdeep: super::cache::MFDEEP_PROCESS != 0,
            mfshare: super::cache::MFSHARE_PROCESS != 0,
            chainlive: super::cache::CHAINLIVE_PROCESS != 0,
            rootproto: super::cache::ROOTPROTO_PROCESS != 0,
            tailf0: false,
            tailf0_static: false,
            recx: 0,
            uvge: false,
            gmtid: super::cache::GMTID_PROCESS != 0,
            numwiden: super::cache::NUMWIDEN_PROCESS,

            mfside: super::cache::MFSIDE_PROCESS != 0,
            recq: super::cache::RECQ_PROCESS != 0,
            shape: false,
            wait_head: false,
            landcache: false,
            max_model_elems: MAX_MODEL_ELEMS,
            nest_frame_sides: false,
            inner_deep: false,
            inner_rec_only: false,
            back_link: false,
            link_dead_nil: false,
            objkey: 0,
            loop_unroll: 0,
            cloreuse: false,
            rec_any: false,
            cnum: false,
            nil_store: false,
            hstore_mt: false,
            slot_live: false,
            smallkeys: 0,
            smallkeys_self: false,
            pack: false,
            gfor: false,
            pcall: false,
            mm: false,
            setmt: false,
            f1pow: false,
            f1math: false,
            f1strlen: false,
            g1fmt: false,
            f2rand: false,
            gmatch: false,
            f2byte: false,
            f2asrt: false,
            f2raw: false,
            libnum: false,
            libnext: false,
            libfind: false,
            tfmt: false,
            libcall: false,
            libcall_rep: false,
            libcall_repcls: false,
            libcall_mask: 0,
            retfmax: 0,
            retf_sel: false,
            upbar: 0,
            farr: false,
            rfwd_hdrlib: 0,
            rfwd_selfst: false,
            rfwd_fwdnil: false,
            retf_nolazy: 0,
            f2mt: false,
            f2cmp: false,
            tailnat: false,
            closeret: false,
            closrec: false,
            closrec_ext: false,
            tailx: 0,
            idxdeep: 0,
            gfor_inl: false,
            gfor_lua: false,
            depth_stitch: false,
            leaf_depth: 0,
            loop_any: false,
            dynmask: false,
            nilload: false,
            b2mt: false,
            amt: false,
            side_stitch: false,
            side_stitch_min: 0,
            stitch0: false,
            lib_site: false,
            fmt0: false,
            tprep_link: false,
            mrset: false,
            mrset_va: false,
            nrinline: false,
            presize: false,
        }
    }
}

impl RecOpts {
    /// The options of a recording under the limits `l` (both drivers).
    #[allow(clippy::nonminimal_bool)]
    pub const fn from_limits(l: &super::cache::TrLimitsVals) -> RecOpts {
        RecOpts {
            dynpol: l.dynpol,
            snapprune: l.snapprune != 0,
            prunenil: l.prunenil != 0,
            snaplive: l.snaplive,
            snapprune_locals: l.snapprune >= 2,
            pureb: l.pureb != 0,
            bytenopush: l.bytenopush & 1 != 0,
            libnopush: l.libnopush != 0,
            convzero: l.convzero != 0,
            modk: l.modk,
            opencall: l.opencall != 0,
            oframe: l.oframe != 0,
            dynunroll: l.dynunroll,
            recinl: l.recinl,
            chainloop: l.chainloop,
            sidesub: l.sidesub != 0,
            lzretfmax: l.lzretfmax,
            sidepush: l.sidepush != 0,
            mfdeep: l.mfdeep != 0,
            mfshare: l.mfshare != 0,
            chainlive: l.chainlive != 0,
            rootproto: l.rootproto != 0,
            tailf0: l.tailf0 != 0,
            tailf0_static: l.tailf0 & 2 != 0,
            recx: l.recx,
            uvge: l.uvge != 0,
            gmtid: l.gmtid != 0,
            numwiden: l.numwiden,

            mfside: l.mfside != 0,
            recq: l.recq != 0,
            shape: l.shapeguard != 0,
            wait_head: false,
            landcache: true,
            max_model_elems: MAX_MODEL_ELEMS,
            nest_frame_sides: l.sidenest != 0,
            inner_deep: l.innerlink & 4 != 0,
            inner_rec_only: l.innerlink & 64 != 0,
            back_link: l.innerlink & 16 != 0,
            link_dead_nil: l.innerlink & 32 != 0,
            objkey: l.t5,
            loop_unroll: l.loopunroll,
            cloreuse: l.cloreuse != 0,
            rec_any: l.recany != 0,
            cnum: true,
            nil_store: l.nilstore != 0,
            hstore_mt: l.hstoreguard != 0,
            slot_live: l.slotlive != 0,
            smallkeys: (l.smallkeys & 3) as u8,
            smallkeys_self: l.smallkeys & 4 != 0,
            pack: true,
            gfor: true,
            pcall: true,
            mm: true,
            setmt: true,
            f1pow: true,
            f1math: true,
            f1strlen: true,
            g1fmt: true,
            f2rand: true,
            gmatch: true,
            f2byte: true,
            f2asrt: true,
            f2raw: true,
            libnum: true,
            libnext: true,
            libfind: true,
            tfmt: l.tfmt != 0,
            libcall: l.libcall & 1 != 0,
            libcall_rep: l.libcall & 8 != 0,
            libcall_repcls: l.libcall & 16 != 0,
            libcall_mask: l.libcall,
            retfmax: l.retfmax,
            retf_sel: l.retfsel != 0,
            upbar: l.upbar,
            farr: l.farr != 0,
            rfwd_hdrlib: l.hdrlib
                | if l.tnextinl & 1 != 0 {
                    super::opt_mem::HDR_TNEXT
                } else {
                    0
                },
            rfwd_selfst: l.selfst != 0,
            rfwd_fwdnil: l.fwdnil != 0,
            retf_nolazy: if l.lazyci != 0 && l.lazyloop != 0 {
                l.lazyci | 4
            } else {
                l.lazyci
            },
            f2mt: true,
            f2cmp: true,
            tailnat: true,
            closeret: true,
            closrec: l.closrec != 0,
            closrec_ext: l.closrec & 2 != 0,
            tailx: 3,
            idxdeep: 7,
            gfor_inl: true,
            gfor_lua: true,
            depth_stitch: true,
            leaf_depth: l.leafdepth,
            loop_any: l.loopany != 0,
            dynmask: l.dynmask != 0,
            nilload: true,
            b2mt: true,
            amt: l.amt != 0,
            side_stitch: true,
            side_stitch_min: l.sidestitchmin,
            stitch0: l.stitch0 != 0,
            lib_site: l.libsite != 0,
            fmt0: l.stitch & 16 != 0,
            tprep_link: l.stitch & 8 != 0,
            mrset: l.mrset & 1 != 0,
            mrset_va: l.mrset & 2 != 0,
            nrinline: true,
            presize: l.presize != 0,
        }
    }
}

/// Section 137K: the recording options of a process (a build without `jit-knobs`).
pub static REC_PROCESS: RecOpts = RecOpts::from_limits(&super::cache::PROCESS_LIMITS);

#[cfg(not(feature = "jit-knobs"))]
impl std::ops::Deref for RecCfg {
    type Target = RecOpts;
    #[inline(always)]
    fn deref(&self) -> &RecOpts {
        &REC_PROCESS
    }
}

#[cfg(feature = "jit-knobs")]
impl std::ops::Deref for RecCfg {
    type Target = RecOpts;
    #[inline(always)]
    fn deref(&self) -> &RecOpts {
        &self.o
    }
}

#[cfg(feature = "jit-knobs")]
impl std::ops::DerefMut for RecCfg {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut RecOpts {
        &mut self.o
    }
}

impl Default for RecCfg {
    fn default() -> RecCfg {
        RecCfg {
            #[cfg(feature = "jit-knobs")]
            o: RecOpts::default(),
            avoid: None,
            dyn_ban: None,
            mfconst: None,
            lzretf: super::cache::LZRETF_PROCESS != 0,
            lzretf_short: super::cache::LZRETF_PROCESS & 2 != 0,
            lzretf_loopmeth: super::cache::LZRETF_PROCESS & 8 != 0,
            lzretf_noret0: super::cache::LZRETF_PROCESS & 16 != 0,
            lzretf_noalloc: super::cache::LZRETF_PROCESS & 32 != 0,
            numsites: None,
            // (section 77.3: the driver sets it from `TrLimits::uvk`; recorder unit tests replay against handle models that cannot evaluate an
            // identity guard on a closure address, and tr_core covers the knob)
            uvk: 0,
            gcdefer: false,
            coent: 0,
            hrefv: true,
            fold: true,
            cse: true,
            restarts: 0,
            verify: false,
            lockstep: true,
            landing: None,
            side_ins: MAX_SIDE_INS,
            snap_cap: 0,
            deps: None,
            side: None,
            nest: None,
            nest_frame: None,
            nest_frame_roots: false,
            inner_link: false,
            inner_link_sides: false,
            inner_ret: false,
            retf_head: None,
            stitch_min: 0,
            unroll: 0,
            max_depth: 0,
            ncallee: false,
            uvsep: false,
            fn_root: false,
            rec_native: false,
            rec_only: false,
            rec_cont: false,
            rec_conts: false,
            rec_seen: false,
            rec_unroll: 1,
            idfold: None,
            idfold_ident: false,
            midfold: None,
            mfkeys: None,
            midfold_ident: false,
            max_ins: 0,
            retf: 0,
            hdrcse: false,
            rfwd: false,
            f1floor: false,
            cont_gen: false,
            side_cstitch: false,
            gm_end: false,
            cont_ret: false,
            cont_head: None,
            fn_min_leaf: None,
            outer_link: false,
            fn_min: 0,
            storm_step: 0,
        }
    }
}

/// A closed recording: the rolled iteration of 7.8.
#[derive(Clone, Debug)]
pub struct Recorded {
    /// The IR (`loop_at = None`, snapshots with `refund` / `land` patched, `counts = [n]`).
    pub ir: TraceIr,
    /// The writeback list: the slots the iteration wrote and their final refs (the `S_H` map).
    pub writeback: Vec<SnapEntry>,
    /// The recorded path: the pc of every fetched instruction of the iteration (TR5.1).
    pub path: Vec<u32>,
    /// Per step of `path`, the instructions tier 1 counts for it ([`snap::step_cost`]: 1, plus the unfetched
    /// `TFORCALL` / `TFORLOOP` chains, which the prototype never records).
    pub cost: Vec<u32>,
    /// Per snapshot, the index into `path` of the instruction it belongs to (snapshot 0: 0).
    pub snap_step: Vec<u32>,
    /// The prototype of every step of `path` (a pc alone is ambiguous across inlined frames).
    pub path_proto: Vec<ProtoKey>,
    /// The inline depth of every step of `path` (0 = the root frame).
    pub path_depth: Vec<u8>,
    /// TR6c: the stack room the entry check needs, root-relative: the maximum over every call site of `required_top +
    /// required_room` (Lua call: `top + maxstacksize(callee)`; intrinsic: `top + LUA_MINSTACK`), checked strictly as
    /// `stack_size - (ci.func + 1 + room) > 0`; `0` when the path has no call. `ir.extent` is at least this.
    pub room: u32,
    /// TR6d: the snapshot that entry-valid guards (callee identity) use instead of their instruction's own: the empty
    /// map at `H`, charged (`refund = n`, it is the slice's `S0R`); `None` when no guard used it. A guard with this
    /// snapshot may be placed in the entry segment (and re-checked by links); every other guard stays in place.
    pub entry_snap: Option<u32>,
    /// Instructions one iteration counts (`counts[0]`, the sum of `cost`).
    pub n: u32,
    /// In-place re-records (`Unstable`) before this recording succeeded.
    pub rerec: u32,
    /// F2a: `Some` for a side trace (rolled iteration without a back-edge: it ends with a link to a loop head).
    pub side: Option<SideInfo>,
    /// F2b: the recording ends with an always-taken exit at a `CALL` of a C function (stitching): no loop, no back-edge.
    pub stitched: bool,
    /// T9 (`innerlink`): the recording ends with the frame-linking exit behind a data-dependent `FORPREP` of an inlined frame (bit 0).
    pub inner_link: bool,
    /// T9: the recording took a `RETF` the return half allows (bit 1).
    pub inner_ret: bool,
    /// Section 78.1 (`stitch`): what the recording used: bit 0 a generic continuation root, bit 1 a stitch at a C call of a side recording,
    /// bit 2 the end of a `gmatch` iteration, bit 3 a pop of `stitch` bit 3, bit 4 a frame link behind a `TFORPREP`.
    pub stitch_use: u8,
    /// Section 101.1 (`tailf0`): the recording's TAILF before any pop was its first step (the side trace starts at the `TAILCALL`).
    pub tailf0_first: bool,
    /// Section 78.7: the continuation head (prototype, pc) the recording's final stitching exit leads into, if any.
    pub stitch_feeds: Option<(usize, u32)>,
    /// Section 121D (`coent` bit 10): the recording ends with the stitching exit before a `CALL` of `coroutine.yield` (kind 1) or of a
    /// `coroutine.wrap` function (kind 2) at depth 0: `(kind, the CALL instruction, its pc)`. The back end gives the exits at that pc the
    /// switch stub (`asm::CoEnd`): the slots stored, the switch performed by a helper, then the yield exit / tier 1 behind the `CALL`.
    pub co_end: Option<(u8, u32, u32)>,
}

/// The result of a recording.
#[derive(Clone, Debug)]
pub enum RecOutcome {
    /// The loop closed.
    Closed(Box<Recorded>),
    /// The recording stopped.
    Aborted(AbortReason),
}

thread_local! {
    /// 5.4: heads (entry proto, pc) whose recording ended in [`AbortReason::AtouchFlip`]: recorded with plain `ATOUCH`s from then on.
    static NOATG: RefCell<std::collections::HashSet<(usize, u32)>> = RefCell::new(std::collections::HashSet::new());
    /// Section 173AH: heads (entry proto, pc) whose recording ended in [`AbortReason::ModkVariant`]: recorded without the `modk` divisor specialisation from then on.
    static NOMODK: RefCell<std::collections::HashSet<(usize, u32)>> = RefCell::new(std::collections::HashSet::new());
    /// `%` / `//` instructions (by address) recorded with a specialised divisor; true once an exit there became hot (see [`modk_site_hot`]).
    static MODK_SITES: RefCell<std::collections::HashMap<u64, bool>> = RefCell::new(std::collections::HashMap::new());
    static REC: RefCell<Option<Box<Rec>>> = const { RefCell::new(None) };
    static OUT: RefCell<Option<(u64, RecOutcome)>> = const { RefCell::new(None) };
}

/// An exit of the instruction at address `site` became hot. True, once per site, when that instruction was specialised for a divisor: the divisor
/// changes at run time, so the family must be recorded again without the specialisation. A side trace cannot replace it: it would link back to a
/// root whose entry checks the old divisor (or, specialising again, chain one more trace to every new value).
pub(crate) fn modk_site_hot(site: u64) -> bool {
    !mutants::active("modk_hot_keep")
        && MODK_SITES.with(|n| {
            n.borrow_mut()
                .get_mut(&site)
                .is_some_and(|hot| !std::mem::replace(hot, true))
        })
}

/// Section 111B-R (`RPOOL`): the containers of the last recording of this thread, emptied, for the next one.
#[derive(Default)]
struct Spare {
    reg: HashMap<usize, u64>,
    cl_reg: HashMap<usize, u64>,
    uv_cells: HashMap<usize, u32>,
    low_of: HashMap<usize, u32>,
    kstr: HashMap<(usize, usize), Ref>,
    efilled: HashSet<u64>,
    nfilled: HashSet<u64>,
    tabs: Vec<TableRef>,
    filled: Vec<bool>,
    cls: Vec<rn_core::value::Gc<LClosure>>,
    cl_filled: Vec<bool>,
    frames: Vec<RecFrame>,
    lows: Vec<Rc<Lowered>>,
    deps: Vec<ProtoKey>,
    meta: Vec<SnapMeta>,
    known: Vec<Option<Ty>>,
    ls_memo: Vec<(Ref, u64, u64)>,
    vals: Vec<u64>,
    taint: Vec<bool>,
    path: Vec<u32>,
    path_proto: Vec<ProtoKey>,
    path_depth: Vec<u8>,
    cost: Vec<u32>,
    oframe_lims: Vec<(u32, u16)>,
    hdr_cache: Vec<(Ref, Ref, Ty, Ref)>,
    m_slots: Vec<Val>,
    m_tables: Vec<interp::MTable>,
    m_closures: Vec<Vec<Val>>,
    m_uv_rel: Vec<Vec<u64>>,
    m_uv_cell: Vec<Vec<u32>>,
    m_cells: Vec<Val>,
    sm: SlotMap,
    st_sm: SlotMap,
    entry_sm: SlotMap,
    ir_ins: Vec<Ins>,
    ir_snaps: Vec<Snap>,
    ir_snapmap: Vec<SnapEntry>,
    ir_k: Vec<KVal>,
    ir_frames: Vec<FrameLink>,
    /// Section 114C: the forwarding state of the last recording (`RecFwd::renew` makes it new).
    rfwd: Option<Box<opt_mem::RecFwd>>,
    /// Section 114C: [`Rec::frbuf`].
    frbuf: Vec<snap::FrameRec>,
    /// Section 136G: [`Rec::memo`].
    memo: Option<Box<RecMemo>>,
}

thread_local! {
    static SPARE: RefCell<Option<Box<Spare>>> = const { RefCell::new(None) };
    /// Section 114C: the box of the spare set the last recording emptied (its containers moved into that recording).
    static SPARE_BOX: RefCell<Option<Box<Spare>>> = const { RefCell::new(None) };
    /// Section 115C: the allocation of the last recording's `Rec` (its contents dropped by [`Rec::recycle`]), reused by the next [`arm`]: no
    /// new box per recording.
    static REC_BOX: RefCell<Option<Box<std::mem::MaybeUninit<Rec>>>> = const { RefCell::new(None) };
}

/// Section 111B-R: the largest capacity (elements) of a container that is kept for the next recording.
const SPARE_CAP: usize = 1024;

/// Section 111B-R: the spare set of this thread (empty containers with the capacity the last recording left), or a new one.
fn spare_take() -> Box<Spare> {
    SPARE.with(|s| s.borrow_mut().take()).unwrap_or_default()
}

/// The recorder's entry points for `jit_hooks::install_rec`.
pub const VTABLE: RecVTable = RecVTable { step, abort };

/// Registers [`VTABLE`] with the VM (first registration wins; returns whether this call installed it).
pub fn install() -> bool {
    jit_hooks::install_rec(VTABLE)
}

/// The outcome of the last finished recording of this OS thread, with the token it belonged to.
pub fn take_outcome() -> Option<(u64, RecOutcome)> {
    OUT.with(|o| o.borrow_mut().take())
}

/// Is a recording held by this OS thread?
pub fn is_recording() -> bool {
    REC.with(|r| r.borrow().is_some())
}

/// Drops the recorder state and the pending outcome of this OS thread (tests).
pub fn discard() {
    REC.with(|r| *r.borrow_mut() = None);
    OUT.with(|o| *o.borrow_mut() = None);
}

/// The tier-1 block structure of `p`, lowered with the production configuration (calls on), for the count model.
pub fn lower_for_landing(p: &Proto) -> Option<Lowered> {
    crate::lower::lower_sig(
        p.code(),
        LowerCfg {
            code_addr: p.code_ptr() as usize,
            interrupt_addr: jit_hooks::interrupt_flag_addr(),
            calls: Some(CallEnv {
                stack_off: 0,
                proto_code: 0,
                proto_k: 0,
                jret: 0,
                ic: 0,
                call_helper: 0,
                ccall_helper: 0,
                cowrap_helper: 0,
                armm: false,
                tail_helper: 0,
                tail_fast: false,
                tail_mut: 0,
                idx_name: 0,
                idx_hash: 0,
                idx_levels: 0,
                str_mt: 0,
                inl: 0,
                inl_mut: 0,
                t1q: 0,
                t1exit: 0,
                t1g: 0,
                hints: std::ptr::null(),
                tset: 0,
                co_thunk_off: 0,
                co_enabled_off: 0,
                t1_stubs_off: 0,
            }),
            consts: p.k(),
            t15_warmup: None,
        },
    )
}

/// The head of the first loop that starts at or after `pc`: the target of the first back-edge of `low` whose head is
/// `>= pc` (a test helper; the production arm site knows its head).
pub fn first_head_after(low: &Lowered, pc: u32) -> Option<u32> {
    low.backedges
        .iter()
        .filter(|&&(_, h)| h >= pc)
        .map(|&(_, h)| h)
        .min()
}

thread_local! {
    /// N3a: the recording armed last executed a `RETF` (read by the driver when the recording fails: the exit is retried without `RETF`).
    static RETF_USED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// Section 160R (`snapwaste`): the last recording was abandoned at the snapshot cap.
    static SNAPWASTE_HIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Section 160R: did the last recording end at the `snapwaste` cap? (and clears the flag)
pub fn take_snapwaste() -> bool {
    SNAPWASTE_HIT.with(|c| c.replace(false))
}

/// N3a: did the last (side) recording execute a `RETF`? (and clears the flag)
pub fn take_retf_used() -> bool {
    RETF_USED.with(|c| c.replace(false))
}

thread_local! {
    /// Section 77.3 (`uvk`): the closures the recording closed last holds by identity (`None`: it read no read-only upvalue as a constant).
    static UVK_CLOSED: std::cell::RefCell<Option<Vec<usize>>> = const { std::cell::RefCell::new(None) };
}

/// Section 77.3: the closures (addresses) the recording closed last holds by identity, `Some` when it folded read-only upvalues (and clears it).
pub fn take_uvk_closures() -> Option<Vec<usize>> {
    UVK_CLOSED.with(|c| c.borrow_mut().take())
}

/// Arms a recording rooted at the Lua frame `ci` for the loop whose head is `head` (a pc of the frame's proto). Returns
/// the token (also given to the callbacks), or `None` when nothing was armed (not a Lua frame, hook installed,
/// recording already armed, the proto does not lower).
pub fn arm(st: &mut State, ci: Ci, head: u32, cfg: RecCfg) -> Option<u64> {
    RETF_USED.with(|c| c.set(false));
    UVK_CLOSED.with(|c| *c.borrow_mut() = None);
    let why = super::diag::set_why;
    let cl = st.ci_lclosure(ci).or_else(|| {
        why("NoLuaFrame");
        None
    })?;
    let p = cl.proto();
    let low = match &cfg.landing {
        Some(l) => l.clone(),
        None if cfg.landcache => super::cache::landing_cached(&p).or_else(|| {
            why("NoLanding");
            None
        })?,
        None => Rc::new(lower_for_landing(&p).or_else(|| {
            why("NoLanding");
            None
        })?),
    };
    let frameful = cfg.side.as_ref().is_some_and(|sd| !sd.frames.is_empty());
    let token = if frameful {
        jit_hooks::rec_arm_chain(st, ci, st.ci())
    } else {
        jit_hooks::rec_arm(st, ci)
    }
    .or_else(|| {
        // (the hook slot is taken: another recording, a debug hook, or a coroutine without the room)
        why("HookBusy");
        None
    })?;
    st.heap().unwatch_all();
    st.heap().set_quarantine(cfg.recq);
    st.heap().set_jit_defer(cfg.gcdefer);
    let b = REC_BOX
        .with(|s| s.borrow_mut().take())
        .unwrap_or_else(Box::new_uninit);
    let mut rec = Rec::new_boxed(b, token, st, ci, &p, cl.as_ptr() as usize, head, low, cfg);
    if frameful && rec.seed_frames(st).is_none() {
        jit_hooks::rec_disarm(st);
        rec.recycle();
        why("SeedFrames");
        return None;
    }
    REC.with(|r| *r.borrow_mut() = Some(rec));
    OUT.with(|o| *o.borrow_mut() = None);
    Some(token)
}

thread_local! {
    /// Section 104.1 (`abpred`): the inline depth of the last recording that aborted in [`step`], and whether its frame reached the abort pc on
    /// every path from the function's entry (no branch, loop or return before it: [`straight_prefix`]).
    static ABORT_AT: Cell<(usize, bool, usize, u32)> = const { Cell::new((0, false, 0, 0)) };
}

/// Section 104.1: `(depth, straight, steps, pc)` of the last recording that aborted in [`step`].
pub fn abort_at() -> (usize, bool, usize, u32) {
    ABORT_AT.with(Cell::get)
}

/// Section 169AC (`doomed` bit 2): makes [`abort_at`] answer the signature `sig` (`1 | steps << 1 | depth << 24 | pc << 32`, as `finish_abort` builds it) for a
/// predicted `FnShort` sample that was not recorded.
pub fn set_abort_at_sig(sig: u64) {
    let steps = ((sig >> 1) & 0x7f_ffff) as usize;
    let depth = ((sig >> 24) & 0xff) as usize;
    ABORT_AT.with(|c| c.set((depth, false, steps, (sig >> 32) as u32)));
}

/// Section 104.1 (`abpred` bit 2): does every execution of the function that starts at its entry reach `pc` (the code before it holds no
/// conditional, loop instruction, backward jump or return)?
pub fn straight_prefix(code: &[u32], pc: usize) -> bool {
    use OpCode as O;
    pc < code.len()
        && code[..pc].iter().all(|&w| {
            let i = Instruction(w);
            match i.opcode() {
                Some(O::Jmp) => i.sj() >= 0,
                Some(
                    O::Eq
                    | O::Lt
                    | O::Le
                    | O::Eqk
                    | O::Eqi
                    | O::Lti
                    | O::Lei
                    | O::Gti
                    | O::Gei
                    | O::Test
                    | O::Testset
                    | O::Forprep
                    | O::Forloop
                    | O::Tforprep
                    | O::Tforcall
                    | O::Tforloop
                    | O::Return
                    | O::Return0
                    | O::Return1
                    | O::Tailcall,
                ) => false,
                Some(_) => true,
                None => false,
            }
        })
}

/// Section 116.2: does the closed trace hold one of the quarantined (dead) objects `q` as a constant: a closure of `uvk` (held by identity)
/// or the address of a pointer constant of `k`?
fn quar_hit(q: &[usize], uvk: &[usize], k: &[KVal]) -> bool {
    if q.is_empty() {
        return false;
    }
    q.iter().any(|a| {
        uvk.contains(a)
            || k.iter()
                .any(|v| matches!(v, KVal::Ptr(b, _) if *b as usize == *a))
    })
}

fn finish_with(token: u64, o: RecOutcome) {
    if let Some(path) = recdump_path() {
        recdump(path, &o);
    }
    OUT.with(|c| *c.borrow_mut() = Some((token, o)));
}

/// Section 114C (the recorder oracle): `RUSTYNAIL_JIT_RECDUMP=<file>` appends every recording's outcome to the file: the recorded IR with its
/// snapshots (map, frames, landing, `top`), the writeback, the path and the counts, or the abort reason. Two runs of one program (`rec2=0` and
/// `rec2=1`, equal-length binary paths and limits strings) must write the same file, addresses aside (`scripts/rec-oracle.sh`).
fn recdump_path() -> Option<&'static str> {
    static P: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        std::env::var("RUSTYNAIL_JIT_RECDUMP")
            .ok()
            .filter(|s| !s.is_empty())
    })
    .as_deref()
}

/// [`recdump_path`]: the text of one outcome, appended.
fn recdump(path: &str, o: &RecOutcome) {
    use std::fmt::Write as _;
    use std::io::Write as _;
    let mut s = String::new();
    match o {
        RecOutcome::Aborted(why) => {
            let (d, _, steps, pc) = ABORT_AT.with(Cell::get);
            let _ = writeln!(s, "== abort {why:?} depth {d} steps {steps} pc {pc}");
        }
        RecOutcome::Closed(r) => {
            let ir = &r.ir;
            let _ = writeln!(
                s,
                "== closed head pc {} n {} rerec {} side {} stitched {} entry_snap {:?} room {} extent {} depth {} k {}",
                ir.head.1,
                r.n,
                r.rerec,
                r.side.is_some(),
                r.stitched,
                r.entry_snap,
                r.room,
                ir.extent,
                ir.depth,
                ir.k.len()
            );
            s.push_str(&super::print::dump(ir));
            for (n, sn) in ir.snaps.iter().enumerate() {
                let _ = writeln!(
                    s,
                    "s{n} land {:?} top {} nframes {} frame {} refund {} seg {} step {}",
                    sn.land,
                    sn.top,
                    sn.nframes,
                    sn.frame,
                    sn.refund,
                    sn.seg,
                    r.snap_step.get(n).copied().unwrap_or(u32::MAX)
                );
            }
            for f in &ir.frames {
                let _ = writeln!(
                    s,
                    "frame slot {} call_pc {} nres {} tail {} nextra {} mm {}",
                    f.func_slot, f.call_pc, f.nresults, f.tail, f.nextra, f.mm
                );
            }
            let _ = writeln!(s, "writeback {:?}", r.writeback);
            let _ = writeln!(s, "path {:?}", r.path);
            let _ = writeln!(s, "depths {:?}", r.path_depth);
            let _ = writeln!(s, "cost {:?}", r.cost);
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(s.as_bytes());
    }
}

/// `RecVTable::step`: before each instruction of the recorded frame.
pub fn step(st: &mut State, ci: Ci, pc: *const u32, token: u64) -> RecStep {
    let Some(mut rec) = REC.with(|r| r.borrow_mut().take()) else {
        return RecStep::Leave; // nothing armed here: a foreign or stale callback is a no-op
    };
    if rec.token != token {
        REC.with(|r| *r.borrow_mut() = Some(rec)); // not our recording: leave it alone
        return RecStep::Leave;
    }
    let r = rec.on_step(st, ci, pc);
    rec.pin_kstr(st);
    match r {
        Ok(Flow::Keep) => {
            rec.watch_new(st);
            REC.with(|r| *r.borrow_mut() = Some(rec));
            RecStep::Keep
        }
        Ok(Flow::Closed(done)) => {
            if crate::tr3::rec::on() {
                crate::tr3::rec::old_closed(&done.ir);
            }
            // section 116.2: an object the collector freed during the recording (kept allocated until `unwatch_all`) must not be a constant
            // of the trace: a closure held by identity or any pointer constant
            let dead = quar_hit(st.heap().quarantined(), &rec.uvk_cl, &done.ir.k);
            // read before `unwatch_all`, which frees the quarantined tables of `tabs`
            let atg_flipped = rec.atg_flipped();
            st.heap().unwatch_all();
            if dead {
                finish_with(token, RecOutcome::Aborted(AbortReason::DepFreed));
                return RecStep::Leave;
            }
            if rec.uvk_used {
                UVK_CLOSED.with(|c| *c.borrow_mut() = Some(rec.uvk_cl.clone()));
            }
            if rec.modk_var && !mutants::active("modk_variant_ok") {
                NOMODK.with(|n| n.borrow_mut().insert((rec.entry_proto, rec.head)));
                finish_with(token, RecOutcome::Aborted(AbortReason::ModkVariant));
            } else if atg_flipped {
                NOATG.with(|n| n.borrow_mut().insert((rec.entry_proto, rec.head)));
                finish_with(token, RecOutcome::Aborted(AbortReason::AtouchFlip));
            } else {
                finish_with(token, RecOutcome::Closed(done));
            }
            rec.recycle();
            RecStep::Leave
        }
        Err(why) => {
            crate::tr3::rec::old_aborted();
            st.heap().unwatch_all();
            // E1: any abort in the unrolled part of a function-entry recording is an unroll failure (the `k = 1` recording would have
            // closed at the root frame's self-call); the original reason goes to the verbose log only
            let why0 = why;
            // Section 158L: a recording that went through a `leafdepth` extra frame and then ended at the recursion limit ends `Depth` (what it ended
            // with before the extension: `sideblf` blacklists such an exit at once, a `Recursion` abort is retried)
            let why = if why == AbortReason::Recursion && rec.leaf_depth_abort() {
                AbortReason::Depth
            } else {
                why
            };
            let why =
                if rec.unr_started && !matches!(why, AbortReason::DepFreed | AbortReason::Close) {
                    AbortReason::Unroll
                } else {
                    why
                };
            if super::diag::enabled() {
                let line = rec.frames.last().map_or(0, |f| {
                    // SAFETY: the frame's prototype is alive for as long as the recording is (it is a dependency of it)
                    unsafe { (*(f.proto as *const rn_core::func::Proto)).linedefined }
                });
                let op = rn_core::instruction::opcode_from_u8(rec.cur_op)
                    .map_or_else(|| format!("op{}", rec.cur_op), |o| format!("{o:?}"));
                let lim = super::diag::limit_tag();
                let mut lim = if lim.is_empty() {
                    String::new()
                } else {
                    format!("[{lim}]")
                };
                if let Some(l) = super::diag::take_src() {
                    if matches!(why, AbortReason::Nyi(_)) {
                        lim.push_str(&format!("[record.rs:{l}]"));
                    }
                }
                super::diag::set_site(format!("L{line}:{}:{op}{lim}", rec.cur_pc));
            }
            if super::cache::verbose_aborts() {
                eprintln!(
                    "[trace] abort {:?} at pc {} (depth {}, op {}, steps {}){}",
                    why,
                    rec.cur_pc,
                    rec.cur_depth,
                    rec.cur_op,
                    rec.path.len(),
                    if why0 != why {
                        format!(" (in the unroll chain: {why0:?})")
                    } else {
                        String::new()
                    }
                );
            }
            let straight = why == AbortReason::InnerLoop
                && rec.frames.get(rec.cur_depth).is_some_and(|f| {
                    // SAFETY: the frame's prototype is alive for as long as the recording is (it is a dependency of it)
                    let p = unsafe { &*(f.proto as *const rn_core::func::Proto) };
                    straight_prefix(p.code(), rec.cur_pc as usize)
                })
                // (section 169AC: a `FnShort` of the root frame after a prefix with no branch and no call: every invocation ends at the same instruction)
                || (why == AbortReason::FnShort
                    && rec.cur_depth == 0
                    && rec.frames.first().is_some_and(|f| {
                        // SAFETY: as above
                        let p = unsafe { &*(f.proto as *const rn_core::func::Proto) };
                        straight_prefix(p.code(), rec.cur_pc as usize)
                            && !p.code()[..rec.cur_pc as usize].iter().any(|&w| {
                                matches!(
                                    Instruction(w).opcode(),
                                    Some(OpCode::Call | OpCode::Tailcall | OpCode::SelfOp)
                                )
                            })
                    }));
            ABORT_AT.with(|c| c.set((rec.cur_depth, straight, rec.path.len(), rec.cur_pc)));
            finish_with(token, RecOutcome::Aborted(why));
            rec.recycle();
            RecStep::Leave
        }
    }
}

/// Section 140I: drops the armed recording of `token` without an outcome (the v3 recorder recorded the steps instead: its recording is
/// compiled, or it fell back and the head records again with this recorder).
pub fn discard_armed(st: &mut State, token: u64) {
    st.heap().unwatch_all();
    let Some(rec) = REC.with(|r| r.borrow_mut().take()) else {
        return;
    };
    if rec.token != token {
        REC.with(|r| *r.borrow_mut() = Some(rec));
        return;
    }
    rec.recycle();
}

/// Section 140I: the step table of prototype `p` lowered as `low` ([`step_info`], made once per `Lowered`): per pc [`SI_DEAD`] and the step's
/// tier-1 count in bits 1-2.
pub fn step_table<'a>(st: &mut State, low: &'a Lowered, p: &Proto) -> &'a [u8] {
    low.stepinfo
        .get_or_init(|| step_info(low, p.code(), super::cache::head_pcs(st, p).as_deref()))
}

/// `RecVTable::abort`: the VM ended the recording.
pub fn abort(st: &mut State, why: Abort, token: u64) {
    crate::tr3::rec::old_aborted();
    st.heap().unwatch_all();
    let Some(rec) = REC.with(|r| r.borrow_mut().take()) else {
        return;
    };
    if rec.token != token {
        REC.with(|r| *r.borrow_mut() = Some(rec));
        return;
    }
    let why = match why {
        Abort::Error => AbortReason::Error,
        Abort::Frame => AbortReason::Frame,
        Abort::Hook => AbortReason::Hook,
        Abort::Close => AbortReason::Close,
    };
    finish_with(token, RecOutcome::Aborted(why));
    rec.recycle();
}

// ---- value mapping --------------------------------------------------------------------------------------------

/// `libcall` bit 12: `table.concat(t [, sep])` recorded.
const LC_CONCAT: u32 = 4096;
/// The most elements `t` may have when `table.concat(t, sep)` is recorded. Recording saves the stitch (a fixed cost), so it pays when
/// the call itself is cheap; with longer tables the traces that then run across the call cost more to compile than they save
/// (`real/wordfreq`: 4 % more instructions).
const CONCAT_SEP_MAX: u64 = 4;
/// `libcall` bit 13: `string.format` float / precision / sign items recorded.
const LC_FMTEXT: u32 = 8192;
/// `libcall` bit 14: `string.char` of four or five codes recorded.
const LC_CHARN: u32 = 16384;
/// `libcall` bit 15: `string.gsub(s, p, repl)` with a string replacement recorded.
const LC_GSUB: u32 = 32768;
/// `libcall` bit 16: `string.match` with several captures recorded.
const LC_MATCHN: u32 = 65536;
/// `libcall` bit 17: `string.find` with captures recorded.
const LC_FINDN: u32 = 131072;

/// The length of `table.concat(t)` of a table without a metatable: `None` when an element is not a string or a number, or the
/// result exceeds [`lib::REP_MAX`] bytes.
fn concat_len(
    t: rn_core::table::TableRef,
    st: &rn_core::state::State,
    sep: usize,
) -> Option<usize> {
    let n = t.len(&st.g().heap);
    let mut total = sep.checked_mul((n as usize).saturating_sub(1))?;
    if total > lib::REP_MAX {
        return None;
    }
    for i in 1..=n as i64 {
        let v = t.get_int(i);
        let l = if let Some(s) = v.as_string() {
            s.as_bytes().len()
        } else {
            rn_core::number::with_tostring(v.as_number()?, <[u8]>::len)
        };
        total = total.checked_add(l)?;
        if total > lib::REP_MAX {
            return None;
        }
    }
    Some(total)
}

/// Does an argument of IR type `t` fit a `string.format` item of kind `k` (see `rn_std::lib_string::jit_fmt_shape`)?
fn fmt_arg_ok(k: u8, t: Ty, ext: bool) -> bool {
    matches!(
        (k, t),
        (0, Ty::Int) | (1 | 2, Ty::ShrStr | Ty::LngStr | Ty::Int) | (3, Ty::Int | Ty::Num)
    ) || (ext && matches!((k, t), (1 | 2, Ty::Num)))
}

/// The IR type of a VM value (`None`: a tag the prototype recorder does not model).
pub fn ty_of_value(v: &Value) -> Option<Ty> {
    let t = v.tag();
    Some(match t {
        LUA_VNIL => Ty::Nil,
        LUA_VFALSE => Ty::False,
        LUA_VTRUE => Ty::True,
        LUA_VNUMINT => Ty::Int,
        LUA_VNUMFLT => Ty::Num,
        LUA_VLIGHTUSERDATA => Ty::LUdata,
        LUA_VLCF => Ty::Lfn,
        _ if t == ctb(LUA_VSHRSTR) => Ty::ShrStr,
        _ if t == ctb(LUA_VLNGSTR) => Ty::LngStr,
        _ if t == ctb(LUA_VTABLE) => Ty::Tab,
        _ if t == ctb(LUA_VLCL) => Ty::Lcf,
        _ if t == ctb(LUA_VCCL) => Ty::Ccl,
        _ if t == ctb(LUA_VUSERDATA) => Ty::Udata,
        _ if t == ctb(LUA_VTHREAD) => Ty::Thread,
        _ => return None,
    })
}

/// May a value of this type be collectable (needs `TBAR` when stored into a table)?
pub(super) fn collectable(t: Ty) -> bool {
    matches!(
        t,
        Ty::ShrStr | Ty::LngStr | Ty::Tab | Ty::Lcf | Ty::Ccl | Ty::Udata | Ty::Thread
    )
}

pub(super) fn falsy(t: Ty) -> bool {
    matches!(t, Ty::Nil | Ty::False)
}

/// Payload bits of a non-table value as the IR interpreter models them.
pub(super) fn payload_bits(v: &Value, t: Ty) -> u64 {
    match t {
        Ty::Int => v.as_int().unwrap_or(0) as u64,
        Ty::Num => v.as_float().unwrap_or(0.0).to_bits(),
        Ty::Nil | Ty::False | Ty::True => 0,
        Ty::LUdata => v.as_light_userdata().map_or(0, |p| p as usize as u64),
        Ty::Lfn => v.as_native().map_or(0, |f| f as usize as u64),
        _ => v.as_gc().map_or(0, |p| p as usize as u64),
    }
}

// ---- the recorder ---------------------------------------------------------------------------------------------

enum Flow {
    Keep,
    Closed(Box<Recorded>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    WaitHead,
    Rec,
}

/// What the previous instruction left to verify.
#[derive(Clone, Copy)]
struct Pend {
    /// The expected pc index of the next step.
    next: usize,
    /// The inline depth of the frame the next step belongs to (a `CALL` expects the callee, a `RETURN` the caller).
    depth: usize,
}

/// Is a `CONCAT` of constant strings recorded as the constant result? (`RUSTYNAIL_CONCATFOLD=0` turns it off, for the A/B.)
fn concat_fold_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("RUSTYNAIL_CONCATFOLD").map_or(true, |v| v != "0"))
}

/// Read-only view of the frame being recorded (the innermost one).
struct Vm<'a> {
    st: &'a mut State,
    /// Absolute stack index of register 0 of this frame.
    base: usize,
    /// Absolute stack index of register 0 of the root frame (root-relative slots are offsets from it).
    root_base: usize,
    k: &'a [Value],
    code: &'a [u32],
    cl: rn_core::value::Gc<LClosure>,
}

impl Vm<'_> {
    /// Register `n` of this frame.
    fn slot(&self, n: usize) -> Value {
        self.st.get(StkId(self.base + n))
    }

    /// Root-relative slot `n` (any frame).
    fn root_slot(&self, n: usize) -> Value {
        self.st.get(StkId(self.root_base + n))
    }
}

/// S1: can a side recording start inside `frames` (the frames the exit restored, outermost first; the running frame is the
/// innermost)? Every frame must be a non-vararg Lua frame whose `CIST_MMRET` mark agrees with the snapshot, and a metamethod
/// frame's caller must be an instruction the recorder inlines a metamethod call for (the policy asks before it arms).
pub fn side_frames_supported(st: &mut State, frames: &[super::cache::SideFrame]) -> bool {
    let mut c = st.ci();
    for f in frames.iter().rev() {
        let Some(cl) = st.ci_lclosure(c) else {
            return false;
        };
        if cl.proto().is_vararg() || (c.r().callstatus & CIST_MMRET != 0) != f.mm {
            return false;
        }
        let Some(caller) = c.previous() else {
            return false;
        };
        if f.mm {
            let Some(ccl) = st.ci_lclosure(caller) else {
                return false;
            };
            if Rec::mm_fin_at(ccl.proto().code(), f.call_pc).is_none() {
                return false;
            }
        }
        c = caller;
    }
    true
}

/// One frame of the recorder's frame stack (4.2): index 0 is the root.
#[derive(Clone)]
struct RecFrame {
    /// The frame's `CallInfo` (address); 0 until its first step (a callee is bound at its first step).
    ci: usize,
    /// Absolute stack index of the function slot.
    func_abs: usize,
    /// The prototype (address).
    proto: usize,
    /// The closure object (address).
    closure: usize,
    /// Root-relative slot of register 0.
    base_off: usize,
    /// `maxstacksize`.
    nslots: usize,
    /// The caller's `CALL` pc (root: 0).
    call_pc: u32,
    /// Results the call wants (root: 0).
    nresults: i16,
    /// Index into `Rec::lows` of this proto's `Lowered`.
    low: u32,
    /// The ref of the closure in the function slot (callee frames; the root's is the `FUNC_SLOT` load).
    cref: Ref,
    /// F4: the frame was entered by a `TAILCALL` (`CIST_TAIL`).
    tail: bool,
    /// P-E: a vararg callee whose `VARARGPREP` has not been recorded yet: the total argument count the frame will have
    /// (`max(nargs, numparams)`, what `luaT_adjustvarargs` reads as `totalargs`).
    vpending: Option<usize>,
    /// P-E: a vararg frame after its `VARARGPREP`: `totalargs + 1`, how far `func`, the parameters and the registers moved
    /// up (`base_off`/`func_abs` are the shifted ones); 0 for every other frame.
    vdelta: usize,
    /// P-E: a vararg frame after its `VARARGPREP`: the number of extra arguments (below the shifted function slot).
    nextra: usize,
    /// P-O: a protected call (`pcall` / `xpcall` of a Lua closure) is inlined here: how far above the native's function slot the
    /// callee's function slot lies (2 for `pcall`, 4 for `xpcall`); 0 for every other frame. The native's `CallInfo` sits
    /// between this frame's `CallInfo` and its caller's, and the frame's results go through `finishpcall` (`true` first).
    pc_shift: usize,
    /// P-O: the results the inlined `pcall` call site wants (`C - 1`).
    pc_wanted: i32,
    /// N3: the frame is a metamethod run in place (`CIST_MMRET`): how its result reaches the caller's instruction.
    mm: Option<MmFin>,
    /// N3b: the state before the instruction that called this metamethod (see [`EntryCtx`]).
    ectx: Option<std::rc::Rc<EntryCtx>>,
    /// Generic `for` over a Lua iterator: the frame was called by a `TFORCALL`; its return also runs the `TFORLOOP` behind it.
    tfor: Option<TforRet>,
    /// E1 (`recunroll`): an inlined self-call of the unroll chain (the root prototype called by its caller frame under the conditions of a native
    /// push): the final native push turns it into a lazy frame.
    unr: bool,
}

/// The `TFORLOOP` the interpreter runs unfetched after the iterator returned (see [`RecFrame::tfor`]).
#[derive(Clone, Copy, Debug)]
struct TforRet {
    /// Register `A` of the loop.
    a: usize,
    /// `Bx` of the `TFORLOOP` (the jump back).
    bx: u32,
}

/// N3: how the result of a metamethod frame reaches the caller (what `mm_return` does for the instruction that called it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MmFin {
    /// The first result (nil when there is none) is stored in register `r` of the caller (arithmetic, unary, `#`, `..`).
    Reg(u16),
    /// A comparison (`__eq`, `__lt`, `__le`): the result's truth value is the instruction's condition, `k` the instruction's flag (when the
    /// condition differs from it the caller skips the `JMP` behind the comparison, else the `JMP` is dispatched).
    Cond(bool),
    /// The results are discarded (`__newindex`).
    Drop,
}

/// N3: a metamethod call prepared by the instruction that triggers it (guards emitted), pushed by [`Rec::mm_push`].
#[derive(Clone)]
struct MmCall {
    cl: rn_core::value::Gc<LClosure>,
    cref: Ref,
    args: [Ref; 3],
    nargs: usize,
    fin: MmFin,
}

/// N3: an operand of a metamethod-triggering instruction.
#[derive(Clone, Copy)]
struct MmOpd {
    r: Ref,
    t: Ty,
    v: Value,
}

/// P-O: the state before an inlined protected call (taken at its `CALL`): every guard of the call's body uses a snapshot built from
/// it, so an exit re-executes the real `pcall` from the start (the body has no side effect before any such guard, which the
/// recorder checks: [`Rec::guard_with`]).
#[derive(Clone)]
struct PcallCtx {
    sm: SlotMap,
    frames: Vec<snap::FrameRec>,
    top: u16,
    pc: u32,
    step: u32,
    low: u32,
    /// The snapshot built from this context (on the first guard of the body).
    snap: Option<u32>,
    /// First IR instruction of the body not yet checked for side effects.
    scan: usize,
    /// A side-effecting instruction was emitted: no guard may follow before the body returns.
    impure: bool,
}

/// N3b: the state before the instruction that called a metamethod (taken at the triggering step): an allocation guard in the metamethod's
/// body whose body has changed nothing yet exits through a snapshot built from it, so the interpreter re-executes the triggering
/// instruction in the caller's frame instead of finishing the callee (a frame-restoring exit leaves compiled code for the interpreter
/// until the next loop tick; a frame-less one continues in tier 1).
struct EntryCtx {
    sm: SlotMap,
    frames: Vec<snap::FrameRec>,
    top: u16,
    pc: u32,
    step: u32,
    low: u32,
    /// First IR instruction of the callee's body.
    ins_at: usize,
}

/// BUNDLE-C: reusable buffers of the lockstep evaluation of one IR instruction.
#[derive(Default)]
struct Scratch {
    mini: TraceIr,
    extra: Vec<Val>,
    vbuf: Vec<u64>,
}

struct Rec {
    token: u64,
    cfg: RecCfg,
    /// Section 111B-R (`RMODEL`): no lockstep in this recording: the model keeps no contents (section 114C:
    /// none at all: no value of the frame's slots at `begin`, no copy of a hash node, an array element, a closure's upvalues, the caller's
    /// registers at a `RETF` or a `TNEXT` result; what stays is what the recorder itself reads: the handles of the tables it rebuilds or watches).
    light: bool,
    /// Section 114C (`rec2`, stage 2): the header guards of a hash access memoised per table reference (`HDR_MEMO` entries, direct mapped
    /// by the ref): `(table ref, lsizenode, epoch of the builder's forwarding, the node-vector load)`. The `lsizenode` load, its guard and
    /// the node-vector load of an `HREFK` are the same instructions again while the forwarding epoch is unchanged (the header loads are
    /// still value sources, the guard is found by CSE): [`Rec::hash_ref_k`] takes the node-vector load from here.
    hdr_memo: [(Ref, u8, u32, Ref); HDR_MEMO],
    /// Section 128V (S1): the `HREFK` of a constant key per table reference (`HREFK_MEMO` entries, direct mapped): `(table, key, lsizenode,
    /// forwarding epoch, HREFK)`.
    hrefk_memo: [(Ref, Ref, u8, u32, Ref); HREFK_MEMO],
    /// Section 136G: the constant memos of the field-access path ([`RecMemo`]).
    memo: Option<Box<RecMemo>>,
    /// Section 114C: the buffer of the frame list of [`Rec::step_snap`].
    frbuf: Vec<snap::FrameRec>,
    thread: usize,
    root_ci: usize,
    root_func: usize,
    proto: usize,
    head: u32,
    nslots: usize,
    /// The `Lowered` of every proto of the frame stack seen so far (index 0: the root).
    lows: Vec<Rc<Lowered>>,
    low_of: HashMap<usize, u32>,
    phase: Phase,
    // the frame stack
    frames: Vec<RecFrame>,
    cur_depth: usize,
    next_depth: usize,
    cur_len: usize,
    /// Slots of extent so far (largest `base_off + maxstacksize` or written slot + 1).
    ext: usize,
    /// TR6c room (see [`Recorded::room`]).
    room: u32,
    /// TR6b: most `CallInfo` nodes needed after the root's.
    max_ci: u8,
    /// Inlined protos (not the root), in inline order.
    deps: Vec<ProtoKey>,
    /// Protos inlined by the current instruction whose edge is not registered yet.
    want_dep: Vec<rn_core::value::Gc<Proto>>,
    /// Mutant `dep_edge_at_install`: every inlined proto, registered at close instead.
    late_dep: Vec<rn_core::value::Gc<Proto>>,
    /// P-E: backward edges of inlined callees' loops taken so far (see [`RecCfg::loop_unroll`]).
    inl_back: std::cell::Cell<u32>,
    /// `loop_any` sites (callee prototype, loop head pc) already charged to the budget by this recording.
    la_seen: std::cell::RefCell<Vec<(usize, usize)>>,
    /// Index of the first `ASTORE` / `USTORE` (TR6d: no entry guard after it).
    first_store: Option<usize>,
    entry_snap: Option<u32>,
    /// R1: the slot map of the entry snapshot: empty, except for a side trace entered through a carry entry (the slots the parent's exit hands over in
    /// registers are defined by carried loads and the stack holds nothing for them, so the entry snapshot must name them like snapshot 0 does).
    entry_sm: SlotMap,
    // the trace under construction
    b: Builder,
    sm: SlotMap,
    path: Vec<u32>,
    path_proto: Vec<ProtoKey>,
    path_depth: Vec<u8>,
    cost: Vec<u32>,
    meta: Vec<SnapMeta>,
    pend: Option<Pend>,
    budget_at: Ref,
    func_ref: Ref,
    kstr: HashMap<(usize, usize), Ref>,
    /// Real `UpVal` address -> model cell + 1 (`Model::uv_cell`).
    uv_cells: HashMap<usize, u32>,
    /// P2 bundle 2 (`uvsep`): identity (1, 2, ...) of each real `UpVal` address a `UREF` of this recording names.
    uv_ids: HashMap<usize, u32>,
    cur_pc: u32,
    /// Address of the code of the prototype `cur_pc` is in.
    cur_code: u64,
    cur_op: u8,
    cur_snap: Option<u32>,
    /// Length of the IR when the instruction being recorded began (5.4: the BITRAS guard of an array access looks for table-length
    /// ops emitted since).
    insn_ir_start: usize,
    /// 5.4: the tables (their `tabs` index) whose array accesses were recorded as `BITRAS`-clear guards, and whether the guard form is
    /// allowed for this head (see [`AbortReason::AtouchFlip`]).
    #[cfg_attr(not(rustynail_lua54), allow(dead_code))]
    atg_tabs: Vec<usize>,
    #[cfg_attr(not(rustynail_lua54), allow(dead_code))]
    atg_ok: bool,
    /// Section 173AH: may this head specialise a divisor local (`modk` bit 0)? The divisor slots specialised so far with their `SLOAD`, and whether the path
    /// has written one of them since (see [`AbortReason::ModkVariant`]).
    modk_ok: bool,
    modk_slots: Vec<(usize, Ref)>,
    modk_var: bool,
    /// P-O: the inlined protected call whose body is being recorded (see [`PcallCtx`]).
    pcall: Option<PcallCtx>,
    // the lockstep model
    model: Model,
    reg: HashMap<usize, u64>,
    tabs: Vec<TableRef>,
    /// F8: how many of `tabs` are watched by the collector (`Heap::watch_object`).
    pinned: usize,
    /// How many of `cls` are watched by the collector (`Heap::watch_object`).
    cls_pinned: usize,
    /// Per table handle: the model array has its true size (allocated by `touch`).
    filled: Vec<bool>,
    /// Array elements (`h << 32 | index`) already copied from the VM (first read or store by the IR).
    efilled: HashSet<u64>,
    /// Array elements stored to by the IR (`(h, index)`), compared with the VM at every step.
    stored: Vec<(u64, usize)>,
    /// F1: hash nodes (`h << 32 | index`) already copied from the VM into the model (at record time: see
    /// [`Rec::fill_node`]), and the ones the IR stored to (`(h, index)`), compared with the VM at every step.
    nfilled: HashSet<u64>,
    stored_nodes: Vec<(u64, u32)>,
    /// The IR interpreter's value of every IR instruction evaluated so far (`vals[ref - REF_BIAS]`) and whether it
    /// derives from a `CALLN` (its NaN payload is not comparable, see [`Rec::same`]); `evald` instructions are done.
    vals: Vec<u64>,
    taint: Vec<bool>,
    evald: usize,
    /// Model cells (`kind` 0 array / 1 upvalue, handle, index) holding a value derived from a `CALLN`.
    cell_taint: HashSet<(u8, u64, usize)>,
    /// Address of the root base slot (the origin of `UVREL`).
    root_ptr: usize,
    cl_reg: HashMap<usize, u64>,
    cls: Vec<rn_core::value::Gc<LClosure>>,
    cl_filled: Vec<bool>,
    elems: usize,
    ups_dirty: bool,
    rerec: u32,
    restarts_left: u32,
    /// F2a side recording: types the parent's snapshot fixes, per root-relative slot (`None`: check at the first read).
    known: Vec<Option<Ty>>,
    /// Exact constant / `KPTR` values guaranteed by the parent exit snapshot, per root-relative slot.
    side_const: Vec<Option<(Ty, u64)>>,
    /// Alias group ID per root-relative slot guaranteed to hold identical values at side-trace entry.
    side_group: Vec<Option<u16>>,
    /// First SSA ref loaded for each alias group (indexed by group ID).
    side_group_ref: Vec<Option<Ref>>,
    /// Parent-proven table header / shape / constant-ASTORE / __index-method facts at side-trace entry.
    side_mem: super::exit::SideMemFacts,
    /// Mapping from side-trace SSA `Ref` (table loaded from an entry slot) to `SideTab::Slot`.
    side_tab_map: Vec<(Ref, super::exit::SideTab)>,
    /// Scan cursor into `self.b.ir.ins` for `side_hdr_valid` / `side_hval_valid`.
    side_hdr_scan: usize,
    /// True while every instruction emitted so far is `opt_mem::header_safe`.
    side_hdr_valid: bool,
    /// True while every instruction emitted so far is `header_safe` and not `TOp::Hstore`.
    side_hval_valid: bool,
    /// Scan cursor into `self.b.ir.ins` for invalidating `side_mem.astores`.
    side_astore_scan: usize,
    /// F2a: `rem(head)` of the label the side trace is entered at (see [`SideInfo::start_rem`]).
    start_rem: u32,
    /// S1: the inline depth the recording starts at and the prototype of that frame.
    start_depth: usize,
    start_proto: ProtoKey,
    /// F2a: the loop head the side recording ended at.
    link: Option<u32>,
    /// F2b: the linking exit (snapshot and prototype of the callee's head) of a root that ends inside an inlined frame.
    frame_link: Option<(u32, ProtoKey)>,
    /// P-E2: the snapshot of the exit that ended the recording (`end_exit`).
    end_snap: Option<u32>,
    /// F2b: the instruction being recorded ended the recording with a stitching exit.
    stitched: bool,
    /// P-M3: the native self-call that ended the recording (`end_rec_call`).
    rec_call: Option<RecCall>,
    /// Section 75 (`oframe`): per snapshot taken by `cur_snapshot`, the root-relative top of its innermost frame (slots at or above it are dropped).
    oframe_lims: Vec<(u32, u16)>,
    /// Section 75: the top of the frame that executes the native self-call (its writeback leaves out the slots above it).
    oframe_wb: Option<u16>,
    /// Section 79.1 (`chainlive`): the root-relative slots of the pushed frame whose writeback entries may be left out when they hold a number,
    /// `nil` or a boolean (dead temporaries of the callee at its entry).
    chainlive_dead: Vec<u16>,
    /// Section 75: a `CALL` being recorded whose arguments reach above the calling frame's top (`__call` shifts them one slot up, a native
    /// self-call pushes them): (pc, depth, root-relative end of the arguments); snapshots of that instruction keep the slots below it.
    oframe_floor: Option<(u32, usize, usize)>,
    /// Section 75.14 (`mfshare`): the value refs of the `mfkeys` lookups made so far in this recording, by constant index.
    mfk_seen: Vec<(u32, Ref)>,
    /// Section 76.11 (`hdrcse`): the `FLOAD`s since the last header barrier, `(table ref, field, type, load ref)`, and how many IR
    /// instructions were checked for barriers.
    hdr_cache: Vec<(Ref, Ref, Ty, Ref)>,
    hdr_scan: usize,
    /// Section 111A-L (`farr`): the float-array guards (`ATOUCH` with `F_GUARD`: table ref, guard ref) still valid at the instruction `farr_scan`
    /// (every instruction since each of them is [`super::ir::farr_safe`]), and the clears (`ATOUCH` without: table ref, clear ref) of the recording.
    farr_chks: Vec<(Ref, Ref)>,
    farr_scan: usize,
    farr_clrs: Vec<(Ref, Ref)>,
    /// Section 77.3 (`uvk`): closure refs whose identity the trace knows (guarded by `EQREF` with the closure's address, or a `KPTR` constant read
    /// from a read-only upvalue), with the address.
    uvk_known: Vec<(Ref, usize)>,
    /// Section 77.3: the addresses of the closures guarded by identity (watched while recording, registered at install).
    uvk_cl: Vec<usize>,
    /// The result of a folded `CONCAT`, to be pinned behind the step ([`Rec::pin_kstr`]).
    kstr_pin: Option<Vec<u8>>,
    /// Section 77.3: how many of `uvk_cl` are on the collector's watch list.
    uvk_watched: usize,
    /// Section 77.3: a read-only upvalue was read as a constant.
    uvk_used: bool,
    /// P-M3: the native `RETURN1` that ended the recording (`end_rec_ret`) and the returned value.
    rec_ret: Option<(RecRet, Ref)>,
    /// F3: absolute stack index of the register the last recorded class-A instruction (`NEWTABLE`, `LEN`) writes; the
    /// lockstep reads its value from the VM (`post_val`) before it evaluates the instruction's IR, because the result
    /// of an allocation (the table's address) and of a border (a hidden-state function) exists only in the VM.
    post_slot: Option<usize>,
    /// F3: root-relative slots whose value the lockstep does not compare until the recorded code defines them again.
    /// The interpreter's GC step inside an allocating instruction (`NEWTABLE` sets `top = ra + 1` first) clears the dead
    /// stack slice above `top`; the IR keeps the stale values (a trace runs no GC step: when one would be due it exits
    /// before the instruction, and an exit writes the slots exactly as the interpreter without a step would have them).
    stale: HashSet<usize>,
    /// BUNDLE-C: per root-relative slot, the `(ref, tag word, payload bits)` the lockstep last found equal to the model: the same ref (its
    /// model value never changes) against the same raw VM value compares equal again, so the slot is skipped.
    ls_memo: Vec<(Ref, u64, u64)>,
    /// F3: the value `post_slot` holds after the VM ran the instruction.
    post_val: Option<Value>,
    /// BUNDLE-R: the lengths the lockstep hands to the `TLEN` ops of strings a recorded library call emitted itself (in emission order; they are not the result of the VM instruction).
    pend_lens: std::collections::VecDeque<i64>,
    /// F3b: the `(key, value)` of the `TNEXT` just recorded as the model will see them (the lockstep hands them to
    /// `Model::next_result` when it evaluates the instruction).
    pending_next: Option<(Val, Val)>,
    /// F3b: the stack slots (absolute) whose VM values the model's `SNEW` / `CONCAT` results are (read after the
    /// instruction ran, in emission order; `usize::MAX`: unknown, the result is not used by anything), and the values the
    /// lockstep read from them.
    pend_str: Vec<usize>,
    /// T8: the model's value of the helper result of each `pend_str` entry marked [`FINDP_LIT`], in emission order.
    pend_lit: Vec<u64>,
    /// BUNDLE-C: scratch of `eval_one` (the one-instruction IR, its operand values, the interpreter's value buffer).
    scratch: Scratch,
    /// N3b: the native being recorded is the target of a `TAILCALL` (its results land in the returning frame's function slot).
    tail_lib: bool,
    /// P-B: string-allocating helpers recorded so far (the allocation storm guard).
    str_allocs: usize,
    /// F3b: the integer the model's `STRTO` yields (converted by the recorder from the VM's string).
    pending_strto: Option<Val>,
    post_strs: std::collections::VecDeque<u64>,
    /// F3: the string keys of the `NEWREF`s emitted and not yet evaluated, in order (the model learns the node index the
    /// VM chose from the table after the instruction ran).
    newref_keys: std::collections::VecDeque<StrRef>,
    /// A1: for each `NEWREF` in `newref_keys` order: the trace table (`TNEW` ref) and the hash image the inline insertion is
    /// expected to leave (checked against the VM's table when the model syncs), or `None` for a helper `NEWREF`.
    newref_exp: std::collections::VecDeque<Option<(Ref, NrImage)>>,
    /// A1: per `TNEW` ref, the hash image of its table after the last inline `NEWREF` (`None`: poisoned, a helper `NEWREF` or
    /// anything else changed it).
    nr_img: HashMap<Ref, Option<NrImage>>,
    /// P1: the note (index into `TraceIr::presize`) of the last noted `NEWREF` and its table, until the next step reads the table.
    p1_pend: Option<(usize, TableRef)>,
    /// P1: `(table ref, IR length before the NEWREF)` of the last `NEWREF` into a table of this trace that took (or skipped) the
    /// `__newindex` guard and whose key cannot create a metamethod: the next `NEWREF` into it needs no guard while nothing but that
    /// insertion and pure instructions lie in between ([`Rec::p1_memo_holds`]).
    p1_memo: Option<(Ref, usize)>,
    /// BUNDLE-M C1 (lockstep off): for each `NEWREF` / `TSET` in IR order, the table the recorder knew at record time (`None`: a table
    /// of this trace made by a `TNEW` of the same step, see [`Rec::light_new`]).
    ls_tabs: std::collections::VecDeque<Option<TableRef>>,
    /// Section 84.2: the tables of the `ASIZE` helpers emitted since the last light step (the element budget of their model, as `ls_tabs`).
    ls_asize: std::collections::VecDeque<TableRef>,
    /// BUNDLE-M C1 (lockstep off): model handle of every `TNEW` ref adopted so far.
    ls_tnew: HashMap<Ref, u64>,
    /// Section 108.1 (`numwiden`): the dynamic numbers of this recording: float ref -> (kind ref, `log2` bound of the magnitude of the value when it is
    /// an integer: the arithmetic over them needs no exactness guard while the bound stays below 53).
    dk: HashMap<Ref, (Ref, u8)>,
    /// Section 108.1 (`numwiden` bit 2): the fields (table address, key address) this recording stored a dynamic number into.
    dfield: HashSet<(usize, u64)>,
    /// Section 108.1: the dynamic numbers that may hold `-0.0` with an integer kind (a product or a negation: Lua's integer is `0`, whose float is
    /// `+0.0`); normalised ([`Rec::dnorm0`]) only where the sign can matter: an operation with a float operand, `/`, `^`, a negation.
    dnz: HashSet<Ref>,
    /// Section 108.1: the instruction being recorded reads dynamic numbers as they are (an arithmetic, a comparison, a move, a field store, a return, a
    /// call of a Lua function); every other reader of a slot that holds one guards its kind first ([`Rec::dres`]).
    dok: bool,
    /// Section 108.1: the recorded value of the `SETFIELD` being recorded (its register operand).
    dsv: Option<Value>,
    /// A1: IR position of the latest `TSET` (its position in the hash part is data dependent): tables allocated before it are
    /// never given inline `NEWREF`s.
    last_tset: usize,
    /// MUTANT `hstore_mt_stale`: tables whose `__newindex` guard was recorded once.
    hs_guarded: Vec<Ref>,
    /// S4: the tables (addresses) that an insertion of this recording went into: later accesses to them carry no shape guard (the layout is not an
    /// invariant of the trace).
    shape_dirty: Vec<usize>,
    /// Section 93.2 (`smallkeys`): the node-vector refs whose every node key this recording has guarded.
    sk_covered: Vec<Ref>,
    /// MUTANTS `shape_stale_across_rehash` / `shape_header_fact_kept_over_alloc`: tables guarded once, with the IR position of the guard.
    shape_guarded: Vec<(usize, usize)>,
    /// F4 (TR22b relaxed): the root-relative slot the interpreter's `thread.top` holds after the instruction just recorded
    /// (a producer of a multiple-result sequence: `CALL C=0`, a `RETURN` into one, an intrinsic with `C=0`); the lockstep
    /// compares it with the VM and the next step moves it to `top_in`.
    top_rel: Option<usize>,
    /// F4: the `top` the instruction being recorded reads (`CALL B=0`, `RETURN B=0`, `TAILCALL B=0`, `SETLIST B=0`); every
    /// snapshot of that instruction carries it.
    top_in: Option<usize>,
    /// N3: an arithmetic instruction whose `MMBIN*` follower will call a metamethod: the call (guards already emitted at the
    /// arithmetic instruction) the `MMBIN*` step pushes. The follower has no tier-1 label and is counted as one fetched instruction.
    mm_bridge: Option<MmCall>,
    /// N3b: the state at the start of the last step that is not an `MMBIN*` follower (see [`EntryCtx`]).
    st_sm: SlotMap,
    /// N3b: the deepest `CCALLS` check already on the trace (see `Rec::mm_ccalls`).
    ccalls_done: u32,
    st_pc: u32,
    /// Section 113C: a guard of this step was replaced by the recorder's forwarding (a load by an earlier value, a covered bounds check,
    /// the old-value check of an `HSTORE`) before the step had its snapshot: the snapshot the step takes next is the state of that moment
    /// ([`Rec::step_snap`]), as the replaced guard would have taken it: the length of the slot map's journal, the frame depth and the
    /// `top` then.
    elided: Option<(usize, usize, u16)>,

    st_step: u32,
    st_top: u16,
    st_low: u32,
    /// N3: the next step is the `JMP` behind a comparison whose metamethod returned (the interpreter dispatches it; in the plain path
    /// it never does, tier 1 has no label there).
    mm_jmp: bool,
    /// N3: an `__index` / `__newindex` function call the lookup / store helpers prepared (their result is `NOREF` / `()`): the
    /// instruction pushes it.
    mm_pending: Option<MmCall>,
    /// N2c (RETF): the segments of the recording (`segs[0]` = the entry root, pushed at the first `RETF`); empty when no `RETF` was recorded.
    segs: Vec<Seg>,
    /// Section 39.1 (T1, `retfsel`): the selector allows the pop at the root `RETURN` this step executes (computed in `on_step`, where the
    /// state is at hand; false at every other step).
    retf_sel_ok: bool,
    /// Section 77.7 (`retf` bit 6): the caller's innermost loop around its `CALL` has a root trace (computed in `on_step`, at a root `RETURN`).
    retf_self_traced: bool,
    /// T9 (`inner_link`): the `FORPREP` this step executes may record a data-dependent prep inside an inlined frame (its loop head has an installed root
    /// trace; computed in `on_step`, false at every other step).
    prep_link_ok: bool,
    /// T9: `(depth, pc)` of the loop head the recorded `FORPREP` of `prep_link_ok` entered: the next step, at that head, ends with the frame-linking exit.
    prep_link: Option<(usize, u32)>,
    /// Pending `io.write(string.char(b))` fusion: `(depth, io_write_pc, io_write_a)` already emitted as `LIB IOWRITE_BYTE`.
    fused_iowrite: Option<(usize, usize, usize)>,
    /// Section 86.3: the target of the backward edge the instruction of this step may take that links (computed in `on_step`).
    back_ok: Option<u32>,
    /// Section 86.3: `(depth, pc)` of the head the backward edge recorded by `target` went to: the next step there links.
    back_link: std::cell::Cell<Option<(usize, u32)>>,
    /// T9 (`inner_ret`): the return half allows the pop at the root `RETURN` this step executes (computed in `on_step`; false at every other step).
    inner_ret_ok: bool,
    /// Section 78.1 (`stitch` bit 3): at a `RETURN` of the root frame (before any pop), the caller's loop around its `CALL` is traced.
    cont_ret_ok: bool,
    /// Section 78.1: the caller of the returning root frame is not lazy-aware (see `on_step`).
    cont_pop_lazy_ok: bool,
    /// Section 78.1: the instruction being recorded is a `TFORPREP` of an inlined frame whose loop head links (`tprep_link`).
    tprep_ok: bool,
    /// Section 88.2: `prep_link` was set by a `TFORPREP` (`tprep_ok`), not by a numeric `FORPREP` (T9).
    prep_tfor: bool,
    /// Section 78.1: [`Recorded::stitch_use`] so far.
    stitch_use: u8,
    /// Section 78.2: a step of the recording ran in an inlined Lua frame.
    entered_lua: bool,
    /// Section 78.7: see [`Recorded::stitch_feeds`].
    stitch_feeds: Option<(usize, u32)>,
    /// Section 121D: see [`Recorded::co_end`].
    co_end: Option<(u8, u32, u32)>,
    /// Section 78.4: the recording passed the head of an outer loop (`outer_link`): it links at the inner head at any length.
    outer_pass: bool,
    /// Section 78.1: the instruction being recorded is a `CALL` followed by such a `TFORPREP` (`string.gmatch` may be recorded in the frame).
    tprep_ahead: bool,
    /// Section 84.3: `string.gmatch` on trace in the root frame (not a function root, or one whose loop behind the call has a root trace).
    gm_root_ok: bool,
    /// T9: a `RETF` of this recording was taken where the return half allows it.
    inner_ret_used: bool,
    /// T9: the recording ended with the frame link behind a recorded data-dependent `FORPREP`.
    inner_linked: bool,
    /// N2c: slots between the current root frame and the entry root (the sum of the `A + 1` of the `RETF`s).
    shift: usize,
    /// N2c: the path index of the first step of each segment after a `RETF` (snapshots of those steps belong to segment `k`).
    seg_steps: Vec<u32>,
    /// N2c: the values of the caller's registers `0..A+1` for each `RETF` not yet evaluated by the lockstep (the model is rebased when the
    /// lockstep evaluates the instruction, see `eval_one`).
    retf_below: std::collections::VecDeque<Vec<Val>>,
    /// N3a: the model handles of the closures of the segments after each `RETF` not yet evaluated, and the handle `Sload FUNC_SLOT` evaluates to now.
    retf_funcs: std::collections::VecDeque<u64>,
    model_func: u64,
    /// N3a (R4): an upvalue store below the root frame was recorded since the last `RETF`.
    uv_below_stores: Vec<usize>,
    /// N2c: the `CallInfo` of the caller the VM is about to return into (the step re-roots the VM-side recording after the instruction).
    reroot: Option<usize>,
    /// Section 89.1 (`lzretf`): the `RETF` being recorded is the lazy form (the root frame pops into a frame of its own closure in the region).
    lzretf_now: bool,
    /// Section 101.1: [`Rec::retf`] stops at its point of no return and answers `Some(0)` (the pop is possible), without recording anything.
    retf_dry: bool,
    /// Section 101.1: the snapshot the next [`Rec::retf`] guards with (taken before the native of a root tail call, see [`Rec::root_tailnat`]).
    retf_snap: Option<u32>,
    /// Section 101.1: [`Recorded::tailf0_first`] so far.
    tailf0_first: bool,
    /// Section 111B.6 (`recx` bit 2): the recording is inside the body of a short pure Lua function that the root frame tail-called (frame 1, an
    /// alias of the root frame's base): the snapshot taken before the `TAILCALL`, which every guard of the body and the final native return use.
    tinl: Option<u32>,
    /// Section 111B.6 (`recx` bit 4): [`TraceIr::entry_top`] of this root recording.
    entry_top: u16,
    /// Section 89.1 (`lzretfmax`): the IR length at the lazy `RETF` (0: none yet).
    lzretf_at: usize,
    /// Section 89.5: the IR budget of the current lazy pop (`lzretfmax`, or a quarter of it outside a loop with `lzretf` bit 5).
    lzretf_budget: u32,
    /// Section 86.1: the closure the root frame runs after the `TAILCALL` the step recorded as a `TAILF` (the step re-targets the VM-side root).
    retail: Option<usize>,
    /// Section 86.5 (`retf` bit 12): at a root `RETURN` of a function-entry family's side recording, the caller's loop around the call is untraced.
    retf_untraced_loop: bool,
    /// N2c: the prototype of the entry root (the current root's, `proto`, changes at a `RETF`).
    entry_proto: usize,
    /// N2c: entry-relative extent, `room` and spare-`CallInfo` count of the segments before the current one.
    ext_entry: usize,
    room_entry: u32,
    ci_entry: u8,
    /// BUNDLE-N: the argument refs of a `TAILCALL` of a table (`__call`: the object first), consumed by the tail path of [`Rec::call_lua`] (the shifted slots may lie beyond the frame).
    tail_args: Option<Vec<Ref>>,
    /// E1: the root frame's self-call was inlined as the first level of an unroll chain (an abort from here on is an `Unroll` failure: the
    /// recording with `k = 1` would have ended at that call).
    unr_started: bool,
    /// Section 158L: the recording went through a `leafdepth` extra frame (a later `Recursion` abort is reported `Depth`, as it was before).
    leaf_used: std::cell::Cell<bool>,
    /// E2: a `GETUPVAL` was folded to the running closure (the trace relies on the region invariant: `TraceIr::idfold`).
    idfolded: bool,
    /// Section 63: see [`TraceIr::rec_trip`].
    rec_trip: u64,
    /// E5: a method `SELF` was folded to the running closure (`TraceIr::midfold`).
    midfolded: bool,
}

type R<T> = Result<T, AbortReason>;

/// `n` model values, all `nil`, from a zero-initialised allocation (untouched pages stay unmapped, so a huge table
/// costs address space, not memory).
fn zeroed_vals(n: usize) -> Vec<Val> {
    const _: () = assert!(Ty::Nil as u8 == 0);
    if n == 0 {
        return Vec::new();
    }
    let layout = std::alloc::Layout::array::<Val>(n).expect("model array layout");
    // SAFETY: `Val` is `{Ty, u64}` and the all-zero pattern is valid: `Ty::Nil` is discriminant 0 (asserted above)
    // and `Val::NIL` has `bits == 0`. The allocation comes from the global allocator with `Val`'s array layout and
    // is handed over with `len == capacity == n`, as `Vec` requires.
    unsafe {
        let p = std::alloc::alloc_zeroed(layout).cast::<Val>();
        if p.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Vec::from_raw_parts(p, n, n)
    }
}

/// Section 114C: entries of [`Rec::hdr_memo`].
const HDR_MEMO: usize = 16;
/// Section 128V: entries of [`Rec::hrefk_memo`].
const HREFK_MEMO: usize = 64;
/// Section 136G: entries of [`RecMemo::fkey`].
const FKEY_MEMO: usize = 64;
/// Section 136G: entries of [`RecMemo::kint`].
const KINT_MEMO: usize = 32;

/// Section 136G: direct-mapped memos of interned constants on the field-access path. An entry is used only when the constant it names is
/// the value looked up: the recorder's constants are interned (one ref per value, never removed during a recording), so that ref is the
/// one [`TraceIr::konst`] would return, whatever recording wrote the entry. Kept across recordings in the spare set, never cleared.
#[derive(Clone)]
struct RecMemo {
    /// The constant of a field key by the string's address: `(payload bits, constant)` ([`Rec::field_key`]).
    fkey: [(u64, Ref); FKEY_MEMO],
    /// [`Rec::kint`]'s integer constants, `(value, constant)`, by the value modulo `KINT_MEMO`.
    kint: [(i64, Ref); KINT_MEMO],
}

impl Default for RecMemo {
    fn default() -> RecMemo {
        RecMemo {
            fkey: [(0, NOREF); FKEY_MEMO],
            kint: [(0, NOREF); KINT_MEMO],
        }
    }
}

/// 5.4: arrays up to this size record an append (`t[#t + 1] = v`) as the generic insertion, see [`Rec::array_set`].
const APPEND_TSET_ASIZE: u32 = 8;
/// K5: how many instructions back [`Rec::slot_live`] looks for the access that proves a slot non-nil.
const SLOT_LIVE_SCAN: usize = 400;

/// K5: the location [`Rec::slot_live`] asks about.
#[derive(Clone, Copy)]
enum SlotKey {
    /// An `HREFK` ref.
    Hash(Ref),
    /// An array element: table ref, and the 0-based index in `opt_mem::canon` form (`base + off`).
    Arr { tab: Ref, base: Ref, off: i64 },
}

fn same_val_ir(ir: &TraceIr, x: Ref, y: Ref, depth: u32) -> bool {
    if x == y {
        return true;
    }
    if depth == 0 || !TraceIr::is_ins(x) || !TraceIr::is_ins(y) {
        return false;
    }
    let (x, y) = (x.min(y), x.max(y));
    let (ix, iy) = (*ir.at(x), *ir.at(y));
    if ix.op != iy.op {
        return false;
    }
    match ix.op {
        TOp::Fload => ix.b == iy.b && same_val_ir(ir, ix.a, iy.a, depth - 1),
        TOp::Hrefk => {
            ix.b == iy.b
                && aux_bits(ix.aux) == aux_bits(iy.aux)
                && same_val_ir(ir, ix.a, iy.a, depth - 1)
        }
        TOp::Hload => {
            if ix.t != iy.t
                || ix.flags & iy.flags & F_GUARD == 0
                || !same_val_ir(ir, ix.a, iy.a, depth - 1)
            {
                return false;
            }
            let probe = opt_mem::MemOp {
                class: opt_mem::Class::Hash,
                store: false,
                a: ix.a,
                b: NOREF,
                val: NOREF,
                tid: 0,
            };
            (usize::from(x - REF_BIAS) + 1..usize::from(y - REF_BIAS)).all(|k| {
                mutants::active("slotlive_hload_stale") || {
                    let i = &ir.ins[k];
                    match i.op {
                        TOp::Hstore => opt_mem::locate(ir, i)
                            .is_some_and(|o| opt_mem::alias(ir, &o, &probe) == opt_mem::Alias::No),
                        TOp::Astore => true,
                        op => slot_neutral(op),
                    }
                }
            })
        }
        _ => false,
    }
}

fn slot_live_ir(ir: &TraceIr, slot: SlotKey) -> bool {
    if let SlotKey::Hash(loc) = slot {
        if !TraceIr::is_ins(loc) || ir.at(loc).op != TOp::Hrefk {
            return false;
        }
    }
    // the location of an `HLOAD` / `HSTORE` / `ALOAD` / `ASTORE`: `Some(true)` the slot itself, `Some(false)` provably another slot,
    // `None` unknown (may alias)
    let rel = |i: &Ins| -> Option<bool> {
        let o = opt_mem::locate(ir, i)?;
        match slot {
            SlotKey::Hash(loc) => {
                if o.class != opt_mem::Class::Hash {
                    return Some(false);
                }
                if same_val_ir(ir, o.a, loc, 4) {
                    return Some(true);
                }
                let probe = opt_mem::MemOp {
                    class: opt_mem::Class::Hash,
                    store: false,
                    a: loc,
                    b: NOREF,
                    val: NOREF,
                    tid: 0,
                };
                (opt_mem::alias(ir, &o, &probe) == opt_mem::Alias::No).then_some(false)
            }
            SlotKey::Arr { tab, base, off } => {
                if o.class != opt_mem::Class::Array {
                    return Some(false);
                }
                let (b2, o2) = opt_mem::canon(ir, o.b);
                if b2 == base
                    && (o2 == off || mutants::active("slotlive_index_off"))
                    && same_val_ir(ir, o.a, tab, 4)
                {
                    return Some(true);
                }
                // provably another index (the rule of `opt_mem::alias`, whatever the tables)
                ((b2 == base || (b2 == NOREF && base == NOREF)) && o2 != off).then_some(false)
            }
        }
    };
    let n = ir.ins.len();
    for k in (n.saturating_sub(SLOT_LIVE_SCAN)..n).rev() {
        let i = &ir.ins[k];
        let ok = match i.op {
            TOp::Hload | TOp::Aload => match rel(i) {
                Some(true) => {
                    return i.t != Ty::Nil && i.flags & F_GUARD != 0 && aux_bits(i.aux) & 1 != 0
                }
                _ => true,
            },
            TOp::Hstore | TOp::Astore => match rel(i) {
                Some(true) => return ir.ty_of(i.b) != Ty::Nil,
                Some(false) => true,
                None => ir.ty_of(i.b) != Ty::Nil || mutants::active("slotlive_nil_between"),
            },
            op => slot_neutral(op),
        };
        if !ok {
            return false;
        }
    }
    false
}

/// K5: may [`Rec::slot_live`] look past an instruction of this op? Pure ops, guards, loads and reference computations cannot write a slot; the
/// stores are judged one by one by the caller; everything else (calls, insertions, allocations, `LIB`, `TSET`, ...) is unknown.
fn slot_neutral(op: TOp) -> bool {
    matches!(
        op,
        TOp::Ustore
            | TOp::Tbar
            | TOp::Atouch
            | TOp::Poll
            | TOp::Budget
            | TOp::Hload
            | TOp::Aload
            | TOp::Uload
            | TOp::Fload
            | TOp::Aref
            | TOp::Uref
            | TOp::Hrefk
            | TOp::Hrefv
            | TOp::Hmiss
            | TOp::Hshape
            | TOp::Kint
            | TOp::Knum
            | TOp::Kpri
            | TOp::Kptr
            | TOp::Sload
            | TOp::Add
            | TOp::Sub
            | TOp::Mul
            | TOp::Neg
            | TOp::Band
            | TOp::Bor
            | TOp::Bxor
            | TOp::Bnot
            | TOp::Shl
            | TOp::Shr
            | TOp::Idiv
            | TOp::Mod
            | TOp::Fadd
            | TOp::Fsub
            | TOp::Fmul
            | TOp::Fdiv
            | TOp::Fneg
            | TOp::Fabs
            | TOp::Fsqrt
            | TOp::Ffloor
            | TOp::Fmin
            | TOp::Fmax
            | TOp::ConvNumInt
            | TOp::F2iExact
            | TOp::Eq
            | TOp::Ne
            | TOp::Lt
            | TOp::Le
            | TOp::Gt
            | TOp::Ge
            | TOp::Ult
            | TOp::Uge
            | TOp::Uvge
            | TOp::Fcmp
            | TOp::Eqref
    )
}

impl Rec {
    #[allow(clippy::too_many_arguments)]
    fn new_boxed(
        mut dst_box: Box<std::mem::MaybeUninit<Rec>>,
        token: u64,
        st: &mut State,
        ci: Ci,
        p: &Proto,
        clp: usize,
        head: u32,
        low: Rc<Lowered>,
        cfg: RecCfg,
    ) -> Box<Rec> {
        let nslots = usize::from(p.maxstacksize);
        let restarts_left = cfg.restarts;
        let proto = p as *const Proto as usize;
        let root_func = ci.r().func.0;
        let mut sp = spare_take();
        let mut known = std::mem::take(&mut sp.known);
        let mut side_const = Vec::new();
        let mut side_group = Vec::new();
        let mut side_group_ref = Vec::new();
        let side_mem = cfg
            .side
            .as_ref()
            .map(|sd| sd.mem.clone())
            .unwrap_or_default();
        let side_hdr_valid = !side_mem.is_empty();
        let side_hval_valid = !side_mem.mt_lcf.is_empty() || side_mem.has_field_tab();
        if let Some(sd) = cfg.side.as_ref() {
            let n = sd
                .known
                .iter()
                .map(|k| usize::from(k.0) + 1)
                .max()
                .unwrap_or(0);
            known.resize(n, None);
            for &(slot, t) in &sd.known {
                known[usize::from(slot)] = Some(t);
            }
            if !sd.consts.is_empty() {
                let cn = sd
                    .consts
                    .iter()
                    .map(|c| usize::from(c.0) + 1)
                    .max()
                    .unwrap_or(0);
                side_const.resize(cn, None);
                for &(slot, ty, bits) in &sd.consts {
                    side_const[usize::from(slot)] = Some((ty, bits));
                }
            }
            if !sd.aliases.is_empty() {
                let an = sd
                    .aliases
                    .iter()
                    .map(|a| usize::from(a.0) + 1)
                    .max()
                    .unwrap_or(0);
                let gn = sd
                    .aliases
                    .iter()
                    .map(|a| usize::from(a.1) + 1)
                    .max()
                    .unwrap_or(0);
                side_group.resize(an, None);
                side_group_ref.resize(gn, None);
                for &(slot, gid) in &sd.aliases {
                    side_group[usize::from(slot)] = Some(gid);
                }
            }
        }
        let mut lows = std::mem::take(&mut sp.lows);
        lows.push(low);
        let mut low_of = std::mem::take(&mut sp.low_of);
        low_of.insert(proto, 0);
        let mut frames = std::mem::take(&mut sp.frames);
        frames.push(RecFrame {
            ci: ci.as_ptr() as usize,
            func_abs: root_func,
            proto,
            closure: clp,
            base_off: 0,
            nslots,
            call_pc: 0,
            nresults: 0,
            low: 0,
            cref: NOREF,
            tail: false,
            vpending: None,
            vdelta: 0,
            nextra: 0,
            pc_shift: 0,
            pc_wanted: 0,
            mm: None,
            ectx: None,
            tfor: None,
            unr: false,
        });
        let mut sm = std::mem::take(&mut sp.sm);
        sm.reinit(nslots);
        let mut entry_sm = std::mem::take(&mut sp.entry_sm);
        entry_sm.reinit(0);
        let mut st_sm = std::mem::take(&mut sp.st_sm);
        st_sm.reinit(0);
        let mut b = Builder::for_recording_in(
            cfg.fold,
            cfg.cse,
            std::mem::take(&mut sp.ir_ins),
            std::mem::take(&mut sp.ir_snaps),
            std::mem::take(&mut sp.ir_snapmap),
        );
        b.ir.kmemo_set(true);
        if cfg.rfwd {
            b.rfwd = Some(match sp.rfwd.take() {
                Some(mut f) => {
                    f.renew(cfg.rfwd_hdrlib, cfg.rfwd_selfst, cfg.uvsep);
                    f.fwdnil = cfg.rfwd_fwdnil;
                    f
                }
                None => {
                    let mut f = Box::new(opt_mem::RecFwd::new(
                        cfg.rfwd_hdrlib,
                        cfg.rfwd_selfst,
                        cfg.uvsep,
                    ));
                    f.fwdnil = cfg.rfwd_fwdnil;
                    f
                }
            });
            if let Some(f) = b.rfwd.as_deref_mut() {
                f.set_chain(true);
            }
        }
        let frbuf = std::mem::take(&mut sp.frbuf);
        b.ir.k = std::mem::take(&mut sp.ir_k);
        b.ir.frames = std::mem::take(&mut sp.ir_frames);
        let mut model = Model::new();
        model.slots = std::mem::take(&mut sp.m_slots);
        model.tables = std::mem::take(&mut sp.m_tables);
        model.closures = std::mem::take(&mut sp.m_closures);
        model.uv_rel = std::mem::take(&mut sp.m_uv_rel);
        model.uv_cell = std::mem::take(&mut sp.m_uv_cell);
        model.cells = std::mem::take(&mut sp.m_cells);
        // Pre-compute anything that could allocate/read TLS before writing fields directly into `dst_box`.
        let light = !cfg.lockstep || mutants::active("recd_model_light_always");
        let memo = Some(sp.memo.take().unwrap_or_default());
        let thread = jit_hooks::thread_ptr(st) as usize;
        let phase = if cfg.wait_head {
            Phase::WaitHead
        } else {
            Phase::Rec
        };
        let path = with_room(std::mem::take(&mut sp.path));
        let path_proto = with_room(std::mem::take(&mut sp.path_proto));
        let path_depth = with_room(std::mem::take(&mut sp.path_depth));
        let cost = with_room(std::mem::take(&mut sp.cost));
        let atg_ok = !NOATG.with(|n| n.borrow().contains(&(proto, head)));
        let modk_ok = !NOMODK.with(|n| n.borrow().contains(&(proto, head)));
        let dst = dst_box.as_mut_ptr();
        macro_rules! put {
            ($($f:ident : $v:expr),* $(,)?) => {
                // SAFETY: `dst` points to the owned, aligned `MaybeUninit<Rec>` allocation; every field
                // of `Rec` is written exactly once below, and none of the RHS expressions can panic.
                unsafe {
                    $(std::ptr::write(std::ptr::addr_of_mut!((*dst).$f), $v);)*
                }
            };
        }
        put!(
            token: token,
            light: light,
            hdr_memo: [(NOREF, 0, 0, NOREF); HDR_MEMO],
            hrefk_memo: [(NOREF, NOREF, 0, 0, NOREF); HREFK_MEMO],
            memo: memo,
            frbuf: frbuf,
            thread: thread,
            root_ci: ci.as_ptr() as usize,
            root_func: root_func,
            proto: proto,
            head: head,
            nslots: nslots,
            lows: lows,
            low_of: low_of,
            phase: phase,
            frames: frames,
            cur_depth: 0,
            next_depth: 0,
            cur_len: 0,
            ext: nslots,
            room: 0,
            max_ci: 0,
            deps: std::mem::take(&mut sp.deps),
            want_dep: Vec::new(),
            late_dep: Vec::new(),
            inl_back: std::cell::Cell::new(0),
            la_seen: Default::default(),
            first_store: None,
            entry_snap: None,
            entry_sm: entry_sm,
            b: b,
            sm: sm,
            path: path,
            path_proto: path_proto,
            path_depth: path_depth,
            cost: cost,
            meta: std::mem::take(&mut sp.meta),
            pend: None,
            budget_at: NOREF,
            func_ref: NOREF,
            kstr: std::mem::take(&mut sp.kstr),
            uv_cells: std::mem::take(&mut sp.uv_cells),
            uv_ids: HashMap::default(),
            cur_pc: 0,
            cur_code: 0,
            cur_op: 0,
            cur_snap: None,
            insn_ir_start: 0,
            atg_tabs: Vec::new(),
            atg_ok: atg_ok,
            modk_ok: modk_ok,
            modk_slots: Vec::new(),
            modk_var: false,
            pcall: None,
            model: model,
            reg: std::mem::take(&mut sp.reg),
            tabs: std::mem::take(&mut sp.tabs),
            pinned: 0,
            cls_pinned: 0,
            filled: std::mem::take(&mut sp.filled),
            efilled: std::mem::take(&mut sp.efilled),
            stored: Vec::new(),
            nfilled: std::mem::take(&mut sp.nfilled),
            stored_nodes: Vec::new(),
            vals: std::mem::take(&mut sp.vals),
            taint: std::mem::take(&mut sp.taint),
            evald: 0,
            cell_taint: HashSet::default(),
            root_ptr: 0,
            cl_reg: std::mem::take(&mut sp.cl_reg),
            cls: std::mem::take(&mut sp.cls),
            cl_filled: std::mem::take(&mut sp.cl_filled),
            elems: 0,
            ups_dirty: false,
            rerec: 0,
            restarts_left: restarts_left,
            known: known,
            side_const: side_const,
            side_group: side_group,
            side_group_ref: side_group_ref,
            side_mem: side_mem,
            side_tab_map: Vec::new(),
            side_hdr_scan: 0,
            side_hdr_valid: side_hdr_valid,
            side_hval_valid: side_hval_valid,
            side_astore_scan: 0,
            start_rem: 0,
            start_depth: 0,
            start_proto: ProtoKey(proto),
            link: None,
            frame_link: None,
            end_snap: None,
            stitched: false,
            rec_call: None,
            oframe_lims: std::mem::take(&mut sp.oframe_lims),
            oframe_wb: None,
            chainlive_dead: Vec::new(),
            oframe_floor: None,
            mfk_seen: Vec::new(),
            hdr_cache: std::mem::take(&mut sp.hdr_cache),
            hdr_scan: 0,
            farr_chks: Vec::new(),
            farr_scan: 0,
            farr_clrs: Vec::new(),
            uvk_known: Vec::new(),
            uvk_cl: Vec::new(),
            kstr_pin: None,
            uvk_watched: 0,
            uvk_used: false,
            rec_ret: None,
            post_slot: None,
            stale: HashSet::default(),
            ls_memo: std::mem::take(&mut sp.ls_memo),
            post_val: None,
            pend_lens: std::collections::VecDeque::new(),
            pending_next: None,
            pend_str: Vec::new(),
            pend_lit: Vec::new(),
            scratch: Scratch::default(),
            tail_lib: false,
            str_allocs: 0,
            pending_strto: None,
            post_strs: std::collections::VecDeque::new(),
            newref_keys: Default::default(),
            newref_exp: Default::default(),
            nr_img: HashMap::default(),
            p1_pend: None,
            p1_memo: None,
            ls_tabs: Default::default(),
            ls_asize: Default::default(),
            ls_tnew: HashMap::default(),
            dk: HashMap::default(),
            dfield: HashSet::default(),
            dnz: HashSet::default(),
            dok: false,
            dsv: None,
            last_tset: 0,
            hs_guarded: Vec::new(),
            shape_dirty: Vec::new(),
            sk_covered: Vec::new(),
            shape_guarded: Vec::new(),
            top_rel: None,
            top_in: None,
            mm_bridge: None,
            st_sm: st_sm,
            ccalls_done: 0,
            st_pc: 0,
            elided: None,
            st_step: 0,
            st_top: 0,
            st_low: 0,
            mm_jmp: false,
            mm_pending: None,
            tail_args: None,
            unr_started: false,
            leaf_used: std::cell::Cell::new(false),
            idfolded: false,
            rec_trip: 0,
            midfolded: false,
            segs: Vec::new(),
            retf_sel_ok: false,
            retf_self_traced: false,
            prep_link_ok: false,
            prep_link: None,
            fused_iowrite: None,
            back_ok: None,
            back_link: std::cell::Cell::new(None),
            inner_ret_ok: false,
            cont_ret_ok: false,
            cont_pop_lazy_ok: false,
            tprep_ok: false,
            prep_tfor: false,
            tprep_ahead: false,
            gm_root_ok: false,
            stitch_use: 0,
            entered_lua: false,
            stitch_feeds: None,
            co_end: None,
            outer_pass: false,
            inner_ret_used: false,
            inner_linked: false,
            retf_below: Default::default(),
            retf_funcs: Default::default(),
            model_func: 1,
            uv_below_stores: Vec::new(),
            shift: 0,
            seg_steps: Vec::new(),
            reroot: None,
            lzretf_now: false,
            retf_dry: false,
            retf_snap: None,
            tailf0_first: false,
            tinl: None,
            entry_top: 0,
            lzretf_at: 0,
            lzretf_budget: 0,
            retail: None,
            retf_untraced_loop: false,
            entry_proto: proto,
            ext_entry: 0,
            room_entry: 0,
            ci_entry: 0,
            cfg: cfg,
        );
        // Compile-time guard: fails to compile if a field is ever added to `Rec` without being initialized above.
        #[cfg(debug_assertions)]
        let _exhaustive_check = |r: &Rec| {
            let Rec {
                token: _,
                light: _,
                hdr_memo: _,
                hrefk_memo: _,
                memo: _,
                frbuf: _,
                thread: _,
                root_ci: _,
                root_func: _,
                proto: _,
                head: _,
                nslots: _,
                lows: _,
                low_of: _,
                phase: _,
                frames: _,
                cur_depth: _,
                next_depth: _,
                cur_len: _,
                ext: _,
                room: _,
                max_ci: _,
                deps: _,
                want_dep: _,
                late_dep: _,
                inl_back: _,
                la_seen: _,
                first_store: _,
                entry_snap: _,
                entry_sm: _,
                b: _,
                sm: _,
                path: _,
                path_proto: _,
                path_depth: _,
                cost: _,
                meta: _,
                pend: _,
                budget_at: _,
                func_ref: _,
                kstr: _,
                uv_cells: _,
                uv_ids: _,
                cur_pc: _,
                cur_code: _,
                cur_op: _,
                cur_snap: _,
                insn_ir_start: _,
                atg_tabs: _,
                atg_ok: _,
                modk_ok: _,
                modk_slots: _,
                modk_var: _,
                pcall: _,
                model: _,
                reg: _,
                tabs: _,
                pinned: _,
                cls_pinned: _,
                filled: _,
                efilled: _,
                stored: _,
                nfilled: _,
                stored_nodes: _,
                vals: _,
                taint: _,
                evald: _,
                cell_taint: _,
                root_ptr: _,
                cl_reg: _,
                cls: _,
                cl_filled: _,
                elems: _,
                ups_dirty: _,
                rerec: _,
                restarts_left: _,
                known: _,
                side_const: _,
                side_group: _,
                side_group_ref: _,
                side_mem: _,
                side_tab_map: _,
                side_hdr_scan: _,
                side_hdr_valid: _,
                side_hval_valid: _,
                side_astore_scan: _,
                start_rem: _,
                start_depth: _,
                start_proto: _,
                link: _,
                frame_link: _,
                end_snap: _,
                stitched: _,
                rec_call: _,
                oframe_lims: _,
                oframe_wb: _,
                chainlive_dead: _,
                oframe_floor: _,
                mfk_seen: _,
                hdr_cache: _,
                hdr_scan: _,
                farr_chks: _,
                farr_scan: _,
                farr_clrs: _,
                uvk_known: _,
                uvk_cl: _,
                kstr_pin: _,
                uvk_watched: _,
                uvk_used: _,
                rec_ret: _,
                post_slot: _,
                stale: _,
                ls_memo: _,
                post_val: _,
                pend_lens: _,
                pending_next: _,
                pend_str: _,
                pend_lit: _,
                scratch: _,
                tail_lib: _,
                str_allocs: _,
                pending_strto: _,
                post_strs: _,
                newref_keys: _,
                newref_exp: _,
                nr_img: _,
                p1_pend: _,
                p1_memo: _,
                ls_tabs: _,
                ls_asize: _,
                ls_tnew: _,
                dk: _,
                dfield: _,
                dnz: _,
                dok: _,
                dsv: _,
                last_tset: _,
                hs_guarded: _,
                shape_dirty: _,
                sk_covered: _,
                shape_guarded: _,
                top_rel: _,
                top_in: _,
                mm_bridge: _,
                st_sm: _,
                ccalls_done: _,
                st_pc: _,
                elided: _,
                st_step: _,
                st_top: _,
                st_low: _,
                mm_jmp: _,
                mm_pending: _,
                tail_args: _,
                unr_started: _,
                leaf_used: _,
                idfolded: _,
                rec_trip: _,
                midfolded: _,
                segs: _,
                retf_sel_ok: _,
                retf_self_traced: _,
                prep_link_ok: _,
                prep_link: _,
                fused_iowrite: _,
                back_ok: _,
                back_link: _,
                inner_ret_ok: _,
                cont_ret_ok: _,
                cont_pop_lazy_ok: _,
                tprep_ok: _,
                prep_tfor: _,
                tprep_ahead: _,
                gm_root_ok: _,
                stitch_use: _,
                entered_lua: _,
                stitch_feeds: _,
                co_end: _,
                outer_pass: _,
                inner_ret_used: _,
                inner_linked: _,
                retf_below: _,
                retf_funcs: _,
                model_func: _,
                uv_below_stores: _,
                shift: _,
                seg_steps: _,
                reroot: _,
                lzretf_now: _,
                retf_dry: _,
                retf_snap: _,
                tailf0_first: _,
                tinl: _,
                entry_top: _,
                lzretf_at: _,
                lzretf_budget: _,
                retail: _,
                retf_untraced_loop: _,
                entry_proto: _,
                ext_entry: _,
                room_entry: _,
                ci_entry: _,
                cfg: _,
            } = r;
        };
        SPARE_BOX.with(|s| *s.borrow_mut() = Some(sp));
        // SAFETY: every field of `Rec` was initialized above.
        unsafe { dst_box.assume_init() }
    }

    /// Section 111B-R (`RPOOL`): the recording is over: its containers, emptied, become the spare set of the next recording of
    /// this thread (what the close moved into the `Recorded` is gone with it). Mutant `recd_pool_dirty`: the table registry keeps its entries.
    fn recycle(mut self: Box<Rec>) {
        // (section 114C: the spare set's own box is reused too)
        let mut sp = SPARE_BOX
            .with(|s| s.borrow_mut().take())
            .unwrap_or_default();
        // (a container that one recording made large is not kept: emptying a hash table costs its capacity, at every later recording)
        macro_rules! keep {
            ($($f:ident),*) => {$(
                if self.$f.capacity() <= SPARE_CAP {
                    self.$f.clear();
                    sp.$f = std::mem::take(&mut self.$f);
                }
            )*};
        }
        let dirty_reg = mutants::active("recd_pool_dirty").then(|| std::mem::take(&mut self.reg));
        keep!(
            reg,
            cl_reg,
            uv_cells,
            low_of,
            kstr,
            efilled,
            nfilled,
            tabs,
            filled,
            cls,
            cl_filled,
            frames,
            lows,
            deps,
            meta,
            known,
            ls_memo,
            vals,
            taint,
            path,
            path_proto,
            path_depth,
            cost,
            oframe_lims,
            hdr_cache
        );
        if let Some(r) = dirty_reg {
            sp.reg = r;
        }
        let m = &mut self.model;
        m.slots.clear();
        m.tables.clear();
        m.closures.clear();
        m.uv_rel.clear();
        m.uv_cell.clear();
        m.cells.clear();
        sp.m_slots = std::mem::take(&mut m.slots);
        sp.m_tables = std::mem::take(&mut m.tables);
        sp.m_closures = std::mem::take(&mut m.closures);
        sp.m_uv_rel = std::mem::take(&mut m.uv_rel);
        sp.m_uv_cell = std::mem::take(&mut m.uv_cell);
        sp.m_cells = std::mem::take(&mut m.cells);
        sp.sm = std::mem::take(&mut self.sm);
        sp.st_sm = std::mem::take(&mut self.st_sm);
        sp.entry_sm = std::mem::take(&mut self.entry_sm);
        let ir = &mut self.b.ir;
        ir.ins.clear();
        ir.snaps.clear();
        ir.snapmap.clear();
        ir.k.clear();
        ir.frames.clear();
        sp.ir_ins = std::mem::take(&mut ir.ins);
        sp.ir_snaps = std::mem::take(&mut ir.snaps);
        sp.ir_snapmap = std::mem::take(&mut ir.snapmap);
        sp.ir_k = std::mem::take(&mut ir.k);
        sp.ir_frames = std::mem::take(&mut ir.frames);
        sp.rfwd = self.b.rfwd.take();
        self.frbuf.clear();
        sp.frbuf = std::mem::take(&mut self.frbuf);
        sp.memo = self.memo.take();
        SPARE.with(|s| *s.borrow_mut() = Some(sp));
        // (section 115C: the box stays for the next recording)
        let raw = Box::into_raw(self);
        // SAFETY: `raw` is the owned, initialised `Rec` of the box just released: dropped in place exactly once, after which the allocation
        // is an uninitialised `Rec` of the same layout, owned again by the `Box<MaybeUninit<Rec>>`.
        let b = unsafe {
            std::ptr::drop_in_place(raw);
            Box::from_raw(raw.cast::<std::mem::MaybeUninit<Rec>>())
        };
        REC_BOX.with(|s| *s.borrow_mut() = Some(b));
    }

    /// S1: the completion (`MmFin`) of the metamethod call that the instruction at `call_pc` of `code` made: what `ret_from`
    /// does when the metamethod frame returns (`None`: an instruction the recorder never inlines a metamethod call for).
    fn mm_fin_at(code: &[u32], call_pc: u32) -> Option<MmFin> {
        let i = Instruction(*code.get(call_pc as usize)?);
        Some(match i.opcode()? {
            OpCode::Mmbin | OpCode::Mmbini | OpCode::Mmbink => {
                let prev = Instruction(*code.get((call_pc as usize).checked_sub(1)?)?);
                MmFin::Reg(prev.a() as u16)
            }
            OpCode::Unm | OpCode::Bnot | OpCode::Len | OpCode::Concat => MmFin::Reg(i.a() as u16),
            OpCode::Eq
            | OpCode::Lt
            | OpCode::Le
            | OpCode::Lti
            | OpCode::Lei
            | OpCode::Gti
            | OpCode::Gei => MmFin::Cond(i.k() != 0),
            OpCode::Geti
            | OpCode::Gettable
            | OpCode::Getfield
            | OpCode::Gettabup
            | OpCode::SelfOp => MmFin::Reg(i.a() as u16),
            OpCode::Seti | OpCode::Settable | OpCode::Setfield | OpCode::Settabup => MmFin::Drop,
            _ => return None,
        })
    }

    /// S1: a side recording that starts inside inlined frames: the frame stack is rebuilt from the exit snapshot and the live
    /// `CallInfo` chain (the exit's restore built it; the recorded frames stay virtual in the trace). Only plain Lua frames
    /// (the policy checked `ExitSnap::frame_side_ok`); every frame is verified against the live chain.
    fn seed_frames(&mut self, st: &mut State) -> Option<()> {
        let fr = self.cfg.side.as_ref()?.frames.clone();
        let mut cis = Vec::with_capacity(fr.len());
        let mut c = st.ci();
        for _ in 0..fr.len() {
            cis.push(c);
            c = c.previous()?;
        }
        if c.as_ptr() as usize != self.root_ci {
            return None;
        }
        cis.reverse();
        for (f, ci) in fr.iter().zip(cis) {
            let cl = st.ci_lclosure(ci)?;
            let p = cl.proto();
            let key = &*p as *const Proto as usize;
            let func_abs = self.root_func + 1 + usize::from(f.func_slot);
            if ci.r().func.0 != func_abs || p.is_vararg() {
                return None;
            }
            // a metamethod frame: how its result reaches the caller's instruction (from the caller's code at `call_pc`)
            let mm = if f.mm {
                if ci.r().callstatus & CIST_MMRET == 0 {
                    return None;
                }
                let caller = ci.previous()?;
                let ccl = st.ci_lclosure(caller)?;
                let fin = Self::mm_fin_at(ccl.proto().code(), f.call_pc)?;
                (!mutants::active("fside_mm_plain")).then_some(fin)
            } else {
                if ci.r().callstatus & CIST_MMRET != 0 {
                    return None;
                }
                None
            };
            let nslots = usize::from(p.maxstacksize);
            let base_off = usize::from(f.func_slot) + 1;
            self.need_ext(base_off + nslots).ok()?;
            let low = self.low_for(&p).ok()?;
            if !self.deps.iter().any(|k| k.0 == key) {
                self.deps.push(ProtoKey(key));
                self.want_dep.push(p);
            }
            self.frames.push(RecFrame {
                ci: ci.as_ptr() as usize,
                func_abs,
                proto: key,
                closure: cl.as_ptr() as usize,
                base_off,
                nslots,
                call_pc: f.call_pc + u32::from(mutants::active("fside_call_pc_off")),
                nresults: f.nresults + i16::from(mutants::active("fside_nresults_off")),
                low,
                cref: NOREF,
                tail: f.tail && !mutants::active("fside_tail_dropped"),
                vpending: None,
                vdelta: 0,
                nextra: 0,
                pc_shift: 0,
                pc_wanted: 0,
                // Section 75.10 (`sidepush`): a plain frame of the root prototype called for a fixed number of results is a chain frame (the exit
                // left it virtual; a native push from this recording materialises it as E1's push does); `vararg` frames were refused above
                unr: self.cfg.sidepush
                    && key == self.frames[0].proto
                    && !f.tail
                    && mm.is_none()
                    && f.nresults >= 0
                    && recinl_shape(p.code(), f.call_pc),
                mm,
                ectx: None,
                tfor: None,
            });
        }
        let d = fr.len();
        self.cur_depth = d;
        self.next_depth = d;
        // the frame at depth `k` needed `k` spare `CallInfo` nodes behind the root's
        self.max_ci = d as u8;
        self.start_depth = d;
        self.start_proto = ProtoKey(self.frames[d].proto);
        self.pend = Some(Pend {
            next: self.head as usize,
            depth: d,
        });
        Some(())
    }

    /// Discards the recorded iteration (an in-place re-record, TR24c).
    fn reset(&mut self) {
        self.dk.clear();
        self.dfield.clear();
        self.dnz.clear();
        self.stitch_use = 0;
        self.entered_lua = false;
        self.stitch_feeds = None;
        self.outer_pass = false;
        self.b = Builder::for_recording(self.cfg.fold, self.cfg.cse);
        self.b.ir.kmemo_set(true);
        self.hdr_memo = [(NOREF, 0, 0, NOREF); HDR_MEMO];
        self.hrefk_memo = [(NOREF, NOREF, 0, 0, NOREF); HREFK_MEMO];
        if self.cfg.rfwd {
            let mut f = Box::new(opt_mem::RecFwd::new(
                self.cfg.rfwd_hdrlib,
                self.cfg.rfwd_selfst,
                self.cfg.uvsep,
            ));
            f.fwdnil = self.cfg.rfwd_fwdnil;
            f.set_chain(true);
            self.b.rfwd = Some(f);
        }
        self.sm = SlotMap::new(self.nslots);
        self.frames.truncate(1);
        self.cur_depth = 0;
        self.next_depth = 0;
        self.ext = self.nslots;
        self.room = 0;
        self.max_ci = 0;
        self.retail = None;
        self.tinl = None;
        self.entry_top = 0;
        self.deps.clear();
        self.want_dep.clear();
        self.late_dep.clear();
        // (section 75: per-recording state that names snapshots / refs of the discarded IR)
        self.oframe_lims.clear();
        self.oframe_wb = None;
        self.side_tab_map.clear();
        self.side_mem = self
            .cfg
            .side
            .as_ref()
            .map(|sd| sd.mem.clone())
            .unwrap_or_default();
        self.side_hdr_scan = 0;
        self.side_hdr_valid = !self.side_mem.is_empty();
        self.side_hval_valid = !self.side_mem.mt_lcf.is_empty() || self.side_mem.has_field_tab();
        self.side_astore_scan = 0;
        self.chainlive_dead.clear();
        self.oframe_floor = None;
        self.mfk_seen.clear();
        self.hdr_cache.clear();
        self.hdr_scan = 0;
        self.uvk_known.clear();
        self.uvk_cl.clear();
        self.kstr_pin = None;
        self.uvk_watched = 0;
        self.uvk_used = false;
        self.side_group_ref.fill(None);
        self.inl_back.set(0);
        self.la_seen.borrow_mut().clear();
        self.first_store = None;
        self.ccalls_done = 0;
        self.entry_snap = None;
        self.entry_sm = SlotMap::new(0);
        self.path.clear();
        self.path_proto.clear();
        self.path_depth.clear();
        self.cost.clear();
        self.meta.clear();
        self.pend = None;
        self.budget_at = NOREF;
        self.func_ref = NOREF;
        self.kstr.clear();
        self.uv_cells.clear();
        self.uv_ids.clear();
        self.model = Model::new();
        self.reg.clear();
        self.tabs.clear();
        self.pinned = 0;
        self.cls_pinned = 0;
        self.filled.clear();
        self.efilled.clear();
        self.stored.clear();
        self.nfilled.clear();
        self.stored_nodes.clear();
        self.vals.clear();
        self.taint.clear();
        self.evald = 0;
        self.cell_taint.clear();
        self.cl_reg.clear();
        self.cls.clear();
        self.cl_filled.clear();
        self.elems = 0;
        self.ups_dirty = false;
        self.post_slot = None;
        self.stale.clear();
        self.ls_memo.clear();
        self.post_val = None;
        self.pend_lens.clear();
        self.newref_keys.clear();
        self.newref_exp.clear();
        self.nr_img.clear();
        self.p1_pend = None;
        self.p1_memo = None;
        self.ls_tabs.clear();
        self.ls_asize.clear();
        self.ls_tnew.clear();
        self.last_tset = 0;
        self.shape_dirty.clear();
        self.sk_covered.clear();
        self.shape_guarded.clear();
        self.top_rel = None;
        self.top_in = None;
        self.pcall = None;
        self.mm_bridge = None;
        self.mm_jmp = false;
        self.mm_pending = None;
        self.tail_args = None;
        // state of the discarded iteration that `new` starts empty (a root recording at its closing step holds none of the pending ones, the
        // accumulating ones refer to refs / handles of the discarded builder)
        self.atg_tabs.clear();
        self.hs_guarded.clear();
        self.pend_str.clear();
        self.pend_lit.clear();
        self.pending_next = None;
        self.pending_strto = None;
        self.post_strs.clear();
        self.str_allocs = 0;
        self.unr_started = false;
        self.leaf_used.set(false);
        self.idfolded = false;
        self.rec_trip = 0;
        self.midfolded = false;
        self.prep_link_ok = false;
        self.prep_link = None;
        self.fused_iowrite = None;
        self.prep_tfor = false;
        self.back_ok = None;
        self.back_link.set(None);
    }

    fn diverge<T>(&self, msg: impl FnOnce() -> String) -> R<T> {
        if self.cfg.verify {
            panic!(
                "recorder lockstep (TR17) after pc {} (op {}): {}\n{}",
                self.cur_pc,
                self.cur_op,
                msg(),
                super::print::dump(&self.b.ir)
            );
        }
        Err(AbortReason::Diverge)
    }

    /// P-E: the instruction being recorded belongs to an inlined callee and loops of callees are unrolled.
    fn unrolling(&self) -> bool {
        self.cur_depth > 0 && self.cfg.loop_unroll > 0
    }

    /// The `Lowered` of the frame being recorded.
    fn cur_low(&self) -> &Rc<Lowered> {
        &self.lows[self.frames[self.cur_depth].low as usize]
    }

    /// One callback (4.2 "Step"): a quiet step ([`Rec::step_quiet`]) or the full one.
    #[inline(always)]
    fn on_step(&mut self, st: &mut State, ci: Ci, pc: *const u32) -> R<Flow> {
        // (section 114C: the probes `rec.pre` (the step up to the bytecode's recording, `begin` included), `rec.one`, `rec.post`)
        let tp = super::phase::p0();
        if let Some(r) = self.step_quiet(st, ci, pc, tp) {
            return r;
        }
        self.on_step_full(st, ci, pc, tp)
    }

    /// [`Rec::on_step`] when the step is not quiet (out of line: its frame is large).
    #[inline(never)]
    fn on_step_full(&mut self, st: &mut State, ci: Ci, pc: *const u32, tp: u64) -> R<Flow> {
        if st.hook_mask() != 0 {
            return Err(AbortReason::Hook);
        }
        let Some(cl) = st.ci_lclosure(ci) else {
            return Err(AbortReason::Frame);
        };
        let p = cl.proto();
        let code = p.code();
        let idx = (pc as usize).wrapping_sub(code.as_ptr() as usize) / 4;
        if self.phase == Phase::WaitHead && ci.as_ptr() as usize != self.root_ci {
            return Ok(Flow::Keep); // a call made before the head (tests arm early): not recorded
        }
        let depth = self.pend.map_or(0, |e| e.depth);
        // lazy validation (TR23.5): the same thread, the expected frame (by identity, function slot and closure; a
        // callee is bound at its first step: its caller is the expected caller `CallInfo`), the expected successor
        // pc and frame depth
        if !mutants::active("rec_no_validate") {
            let ok = self.frames.get(depth).is_some_and(|f| {
                jit_hooks::thread_ptr(st) as usize == self.thread
                    && &*p as *const Proto as usize == f.proto
                    && cl.as_ptr() as usize == f.closure
                    && ci.r().func.0 == f.func_abs
                    && idx < code.len()
                    && self.pend.is_none_or(|e| e.next == idx)
                    && if f.ci != 0 {
                        ci.as_ptr() as usize == f.ci
                    } else if f.pc_shift != 0 {
                        // P-O: the native's `CallInfo` (a C frame) lies between the callee's and the caller's
                        depth > 0
                            && ci
                                .previous()
                                .is_some_and(|m| m.r().callstatus & CIST_C != 0)
                            && ci
                                .previous()
                                .and_then(|m| m.previous())
                                .map(|c| c.as_ptr() as usize)
                                == Some(self.frames[depth - 1].ci)
                    } else {
                        depth > 0
                            && ci.previous().map(|c| c.as_ptr() as usize)
                                == Some(self.frames[depth - 1].ci)
                    }
            });
            if !ok {
                return Err(AbortReason::Frame);
            }
        }
        if idx >= code.len() || depth >= self.frames.len() {
            return Err(AbortReason::Frame);
        }
        if self.frames[depth].ci == 0 {
            // N3: a metamethod frame is the interpreter's own `mm_frame` (marked `CIST_MMRET`) and nothing else is
            // (a metamethod it calls through `ccall` would be a nested activation the trace cannot model)
            if self.frames[depth].mm.is_some() != (ci.r().callstatus & CIST_MMRET != 0) {
                return Err(AbortReason::Frame);
            }
            self.frames[depth].ci = ci.as_ptr() as usize;
        }
        // (section 114C, `rec2`: what the step asks about its instruction, computed once per prototype: the questions below that need a `FORPREP`, a
        // `TFORPREP`, a return or a backward jump are not asked at any other instruction)
        let si = {
            let l = &self.lows[self.frames[depth].low as usize];
            l.stepinfo
                .get_or_init(|| step_info(l, code, super::cache::head_pcs(st, &p).as_deref()))[idx]
        };
        let ask = si & SI_ASK != 0;
        // (section 128V: a head query is `None` / not traced at a pc without a block-head label; MUTANT `sihead_all_skipped`: never asked)
        let head_pc = si & SI_HEAD != 0 && !mutants::active("sihead_all_skipped");
        if let Some((fd, fi, _)) = self.fused_iowrite {
            if fd != depth || fi != idx {
                return Err(AbortReason::Diverge);
            }
        }
        // F2a: a side recording ends (links) when it reaches a loop head of the root frame after its first step
        let reached_head = match &self.cfg.side {
            Some(sd) if depth == 0 && !self.path.is_empty() && self.segs.is_empty() => {
                if head_pc {
                    (sd.head_state)(st, idx as u32)
                } else {
                    None
                }
            }
            // N3a: after a `RETF` the root is the caller: its loop heads are asked with its own prototype
            Some(_) if depth == 0 && !self.path.is_empty() => self
                .cfg
                .retf_head
                .as_ref()
                .and_then(|q| q(st, &p, idx as u32))
                .or_else(|| self.cont_head_at(st, &p, idx)),
            // section 78.1 (`stitch` bit 3): a generic continuation root after its pop asks the caller's loop heads the same way
            None if depth == 0 && !self.path.is_empty() && !self.segs.is_empty() => self
                .cfg
                .retf_head
                .as_ref()
                .and_then(|q| q(st, &p, idx as u32))
                .or_else(|| self.cont_head_at(st, &p, idx)),
            _ => None,
        };
        // F2b: a nest root ends (links) when it reaches a loop head of the root frame, other than its own, that has a
        // root trace. A backward arrival at any other pc is the inner loop of the prototype: the same abort as before.
        let cont_unroll = self.cont_unroll() && depth == 0;
        let nest_head = match &self.cfg.nest {
            Some(q)
                if self.cfg.side.is_none()
                    && depth == 0
                    && !self.path.is_empty()
                    && self.segs.is_empty()
                    && idx as u32 != self.head
                    && !cont_unroll =>
            {
                let h = if head_pc { q(st, idx as u32) } else { None };
                let back = self.path_depth.last() == Some(&0)
                    && self.path.last().is_some_and(|&p| idx as u32 <= p);
                if back && h != Some(true) {
                    return Err(if idx as u32 > self.head {
                        AbortReason::InnerLoop
                    } else {
                        AbortReason::LeaveLoop
                    });
                }
                h
            }
            _ => None,
        };
        // F2b: a linking exit (see `RecCfg::nest_frame`)
        let frame_head = match &self.cfg.nest_frame {
            Some(q)
                if (if self.cfg.side.is_none() {
                    self.cfg.nest_frame_roots
                } else {
                    (self.cfg.nest_frame_sides || !self.segs.is_empty())
                        && !mutants::active("side_frame_link_never")
                }) && depth > 0
                    && !self.path.is_empty() =>
            {
                head_pc && q(st, &p, idx as u32) == Some(true)
            }
            _ => false,
        };
        // T9 (`inner_link`): the step behind a recorded data-dependent `FORPREP` of an inlined frame is its loop head: it links (or, the head lost its
        // trace meanwhile, aborts as the prep used to)
        let mut prep_hit = self.prep_link.take() == Some((depth, idx as u32));
        // section 88.2: a side recording that reaches the head behind a linking `TFORPREP` while still short does not abort `SideShort`: unlike a
        // numeric `FORPREP` (T9) the generic loop can be recorded through, so it goes on under the ordinary frame-head rule (msgpack_pure: the
        // side trace of `map`'s loop into `packers.table`'s `pairs` loop was lost, +0.61 %). Not when the loop's frame is a recursion of a frame
        // below it (lua_parser's `fold` walking its children: the side traces that record through the recursive frame cost 7 %)
        if prep_hit
            && std::mem::take(&mut self.prep_tfor)
            && self.cfg.side.is_some()
            && self.frame_link_short()
            && depth < self.frames.len()
            && !self.frames[..depth]
                .iter()
                .any(|f| f.proto == self.frames[depth].proto)
        {
            prep_hit = false;
            self.stitch_use &= !16;
        }
        // section 86.3: the step behind a recorded backward edge to a traced head of an inlined frame links there (the head lost its trace meanwhile:
        // the abort the edge used to be)
        let back_hit = self.back_link.take() == Some((depth, idx as u32));
        if back_hit
            && !super::cache::proto_ref(&p)
                .is_some_and(|pr| super::cache::head_traced_any(st, pr, idx as u32) == Some(true))
        {
            return Err(AbortReason::InnerLoop);
        }
        let prep_hit = prep_hit || back_hit;
        let frame_head = if back_hit {
            self.inner_linked = true;
            true
        } else if prep_hit {
            let traced = self
                .cfg
                .nest_frame
                .as_ref()
                .is_some_and(|q| q(st, &p, idx as u32) == Some(true));
            if !traced {
                return Err(AbortReason::InnerLoop);
            }
            self.inner_linked = true;
            true
        } else {
            frame_head
        };
        // (only where the return half can follow: the loop's frame is called by the root frame (`inner_deep`: or by any inlined frame) with a plain
        // `CALL` (no metamethod, tail, protected or vararg frame), its prototype may pop natively and its caller may be popped into (`RETF`
        // refuses lazy-aware prototypes and callers that may be lazy-aware))
        // (section 111B-R: asked at a `FORPREP` only: every other conjunct is a read that the opcode test makes moot)
        self.prep_link_ok = ask
            && Instruction(code[idx]).opcode() == Some(OpCode::Forprep)
            && (if self.cfg.side.is_none() {
                self.cfg.inner_link
            } else {
                // (a side recording: after its `RETF` (the caller calls the callee again and the side trace closes the nest), or into a head a root
                // trace links into already (the nest exists, its exits have the return half))
                self.cfg.inner_link_sides
                    && (!self.segs.is_empty()
                        || super::cache::proto_ref(&p)
                            .is_some_and(|pr| super::cache::head_linked_in(st, pr, idx as u32 + 1)))
            })
            && !mutants::active("innerlink_prep_never")
            && (!self.cfg.inner_rec_only
                || mutants::active("innerlink_rec_ignored")
                || super::cache::proto_ref(&p)
                    .is_some_and(|pr| super::cache::proto_recursive(st, pr)))
            && (depth == 1 || (self.cfg.inner_deep && depth > 1))
            && Instruction(code[idx]).opcode() == Some(OpCode::Forprep)
            && self.frames[depth].mm.is_none()
            && !self.frames[depth].tail
            && self.frames[depth].pc_shift == 0
            && self.frames[depth].tfor.is_none()
            && !p.is_vararg()
            && super::cache::proto_ref(&p).is_some_and(|pr| {
                !super::cache::proto_lazy(st, pr) && !super::cache::proto_lazy_cand(st, pr)
            })
            && {
                // SAFETY: the caller frame's prototype is alive for the whole recording (its closure is on the stack below the callee).
                let cp = unsafe { &*(self.frames[depth - 1].proto as *const Proto) };
                self.pop_into_ok(cp)
            }
            && self
                .cfg
                .nest_frame
                .as_ref()
                .is_some_and(|q| q(st, &p, idx as u32 + 1) == Some(true));
        // section 78.1 (`stitch` bit 3): a generic `for` of an inlined frame whose loop head has a root trace (frame conditions as for `prep_link_ok`)
        let tprep_at = |k: usize| -> bool {
            self.cfg.tprep_link
                && depth > 0
                && Instruction(code[k]).opcode() == Some(OpCode::Tforprep)
                && self.frames[depth].mm.is_none()
                && !self.frames[depth].tail
                && self.frames[depth].pc_shift == 0
                && self.frames[depth].tfor.is_none()
                && !p.is_vararg()
                && !mutants::active("stitch_tprep_never")
        };
        let tq = |st: &mut State, k: usize| -> bool {
            self.cfg
                .nest_frame
                .as_ref()
                .is_some_and(|q| q(st, &p, k as u32) == Some(true))
                && super::cache::proto_ref(&p).is_some_and(|pr| {
                    !super::cache::proto_lazy(st, pr) && !super::cache::proto_lazy_cand(st, pr)
                })
        };
        self.tprep_ok = ask && tprep_at(idx) && tq(st, idx + 1);
        self.tprep_ahead = ask
            && idx + 2 < code.len()
            && Instruction(code[idx]).opcode() == Some(OpCode::Call)
            && tprep_at(idx + 1)
            && tq(st, idx + 2);
        // section 84.3: in the root frame of a function root, `gmatch` on trace only when its loop has a root trace to link to (else the root
        // records into the loop body: csv_ini_yaml's recursive `yaml_scalar` then inlined its self-call and woke the recursion machinery, +0.43 %)
        self.gm_root_ok = depth == 0
            && (!self.cfg.fn_root
                || ask
                    && idx + 2 < code.len()
                    && Instruction(code[idx]).opcode() == Some(OpCode::Call)
                    && Instruction(code[idx + 1]).opcode() == Some(OpCode::Tforprep)
                    && tq(st, idx + 2));
        // section 86.3: may the backward edge this instruction may take (a `while` / `repeat` of an inlined frame) link into a traced head?
        self.back_ok = None;
        if ask
            && self.cfg.back_link
            && depth > 0
            && self.frames[depth].mm.is_none()
            && self.frames[depth].pc_shift == 0
            && self.frames[depth].tfor.is_none()
            && !p.is_vararg()
        {
            if let Some(t) = back_edge_target(code, idx) {
                if super::cache::proto_ref(&p).is_some_and(|pr| {
                    !super::cache::proto_lazy(st, pr)
                        && !super::cache::proto_lazy_cand(st, pr)
                        && super::cache::head_traced_any(st, pr, t as u32) == Some(true)
                }) {
                    self.back_ok = Some(t as u32);
                }
            }
        }
        // F8: a table the recording holds a handle to was freed by a collector step since the last step
        if st.heap().watch_hit() {
            return Err(AbortReason::DepFreed);
        }
        // P1: the VM has run the `NEWREF`'s instruction: what it left in the table
        if let Some((ix, t)) = self.p1_pend.take() {
            if let Some(n) = self.b.ir.presize.get_mut(ix) {
                n.after = Some((t.flags(), t.hash_image()));
            }
        }
        // TR32: a dependency freed since the last step flags the recording
        if let Some(h) = self.cfg.deps.as_ref() {
            if !(h.alive)(st) {
                return Err(AbortReason::DepFreed);
            }
        }
        // section 101.1 (`tailf0`): the root-return questions below are also asked at a root `TAILCALL` and in the segment of a TAILF before
        // any pop (the caller of the replaced frame is the caller of the original root frame)
        let root_ret_step = ask
            && (self.segs.is_empty() || (self.cfg.tailf0 && self.seg_pops() == 0))
            && match Instruction(code[idx]).opcode() {
                Some(OpCode::Return | OpCode::Return0 | OpCode::Return1) => true,
                Some(OpCode::Tailcall) => self.cfg.tailf0,
                _ => false,
            };
        // (section 128V: every question below needs `root_ret_step`; at any other step they are all false)
        if root_ret_step {
            // section 39.1 (T1, `retfsel`): at a `RETURN` of the root frame of a function-entry family's side recording (before the first pop), ask
            // the selector with the caller's head state; `ret` reads the answer
            self.retf_sel_ok = self.cfg.retf_sel
                && self.cfg.fn_root
                && self.cfg.side.is_some()
                && depth == 0
                && root_ret_step
                && self.retf_sel_check(st, ci);
            // section 86.5 (`retf` bit 12): the caller's innermost loop around its `CALL` exists and has no installed root trace
            let fn_ret = self.cfg.fn_root && self.cfg.side.is_some() && depth == 0 && root_ret_step;
            // (section 131B.1, `retf` bit 14: nor into a long loop-free continuation)
            let long_cont = fn_ret && self.cfg.retf & 16384 != 0 && !self.pop_cont_ok(st, ci);
            if long_cont {
                RETF131_N.with(|c| c[1].set(c[1].get() + 1));
            }
            self.retf_untraced_loop = long_cont
                || (fn_ret
                    && self.cfg.retf & 4096 != 0
                    && self.caller_loop_state(st, ci) == Some(false));
            // section 77.7 (`retf` bit 6): the caller's loop around the call is traced
            self.retf_self_traced = self.cfg.retf & 64 != 0
                && self.cfg.fn_root
                && self.cfg.side.is_some()
                && depth == 0
                && root_ret_step
                && self.caller_loop_traced(st, ci);
            // T9 (`inner_ret`): the same question without the recursion test, for any family whose root head a root trace links into
            self.inner_ret_ok = self.cfg.inner_ret
                && self.cfg.side.is_some()
                && depth == 0
                && root_ret_step
                && !mutants::active("innerret_never")
                && self.caller_loop_traced(st, ci);
            // section 78.1 (`stitch` bit 3): the same question for a generic continuation root and for any side recording
            self.cont_ret_ok = self.cfg.cont_ret
                && (self.cfg.side.is_some() || self.cfg.cont_gen)
                && depth == 0
                && root_ret_step
                && (self.caller_loop_traced(st, ci) || self.caller_cont_traced(st, ci))
                // section 84.3: not out of a recursion (the pops of recursive code replaced its recursion machinery: sudoku_solver +2.1 %)
                && !Self::ret_in_recursion(st, ci);
            // (the caller's prototype is known not to be lazy-aware: its table exists and it is neither lazy nor a candidate, so I9's static
            // "may be lazy-aware" does not have to hold for this pop)
            self.cont_pop_lazy_ok = self.cont_ret_ok
                && ci
                    .previous()
                    .and_then(|c| st.ci_lclosure(c))
                    .and_then(|c| super::cache::proto_ref(&c.proto()))
                    .is_some_and(|pr| {
                        !super::cache::proto_lazy(st, pr) && !super::cache::proto_lazy_cand(st, pr)
                    });
        } else {
            self.retf_sel_ok = false;
            self.retf_untraced_loop = false;
            self.retf_self_traced = false;
            self.inner_ret_ok = false;
            self.cont_ret_ok = false;
            self.cont_pop_lazy_ok = false;
        }
        // section 78.4: asked before the step borrows the state
        let outer_ok = reached_head == Some(false)
            && self.cfg.outer_link
            && self.outer_of_traced(st, code, idx);
        // (section 131B.1, asked here while `st` is free: see the stop in front of the edge below)
        let back_untraced = depth == 0
            && self.cfg.side.is_some()
            && self.caller_loop_after_pop(depth)
            && self.cfg.fn_root
            && back_edge_head(code, idx)
                .and_then(|h| self.cfg.retf_head.as_ref().and_then(|q| q(st, &p, h)))
                == Some(false);
        let vm = Vm {
            base: ci.r().func.0 + 1,
            root_base: self.root_func + 1,
            k: p.k(),
            code,
            cl,
            st,
        };
        // (the stack may have been reallocated since the last step: open upvalues of closures met from now on are located relative to the
        // current address of the root base)
        self.root_ptr = vm.st.slot_ptr(StkId(vm.root_base)) as usize;
        self.cur_depth = depth;
        self.next_depth = depth;
        self.cur_len = code.len();
        self.entered_lua |= depth > 0;
        // (section 114C: the sub-timer only where the lockstep runs: two counter reads per step were about 150 of the step's instructions in the
        // counter mode, measuring the light step's few)
        if !self.cfg.lockstep {
            self.lockstep(&vm)?;
        } else {
            let t_ls = super::phase::now();
            let r_ls = self.lockstep(&vm);
            super::phase::add(super::phase::LOCKSTEP, t_ls);
            r_ls?;
        }
        self.top_in = self.top_rel.take();
        let at = idx as u32;
        // Section 111B.6 (`recx` bit 4): a root whose head is a consumer of a multiple-result sequence right behind its producer `CALL` (a
        // continuation head after `CALL A B 0`): the recording takes the interpreter's `top` as it is now (the head snapshot of `begin`
        // carries it), and the trace's entry checks compare `thread.top` with it ([`TraceIr::entry_top`])
        if self.path.is_empty()
            && at == self.head
            && self.cfg.recx & 16 != 0
            && self.cfg.side.is_none()
            && depth == 0
            && self.top_in.is_none()
            && idx > 0
            && top_consumer_after_call(code, idx)
            && !mutants::active("recx_etop_never")
        {
            let t = vm.st.top().0.wrapping_sub(vm.root_base);
            let a = Instruction(code[idx - 1]).a() as usize;
            if t >= a && t <= self.nslots && t < 250 {
                self.top_in = Some(t);
                self.entry_top = t as u16 + 1;
                RECX_N.with(|c| c[4].set(c[4].get() + 1));
            }
        }
        if self.phase == Phase::WaitHead {
            if at != self.head {
                return Ok(Flow::Keep);
            }
            self.begin(&vm)?;
        } else if self.path.is_empty() && at != self.head {
            return Err(AbortReason::Frame); // production arm sites arm at H (or at the exit pc of a side trace)
        } else if self.path.is_empty() {
            self.begin(&vm)?;
        }
        // Section 111B.6 (`recx` bit 4): no link of any kind while a multiple-result sequence is open: the instruction is its consumer, and a
        // head there ([`TraceIr::entry_top`]) is entered with the interpreter's `thread.top`, which a linking trace has not written
        // (no mutant: no program of the suite links at a consumer)
        if self.top_in.is_some()
            && !self.path.is_empty()
            && (reached_head == Some(true) || frame_head || nest_head == Some(true))
        {
            return Err(AbortReason::MultRet);
        }
        let mut retf_stop = false;
        if self.cfg.side.is_some() {
            match reached_head {
                // (T9: the head behind a recorded data-dependent `FORPREP` always links: the loop cannot be unrolled)
                None if frame_head && (prep_hit || !self.frame_link_short()) => {
                    // C38 slice 1 (`sidenest`): a callee loop head with a root trace ends the side trace with the linking exit
                    if self.pcall.is_some() {
                        return Err(AbortReason::CFunc);
                    }
                    let n: u32 = self.cost.iter().sum();
                    let min = if self.inner_ret_used {
                        0
                    } else {
                        self.cfg.side.as_ref().map_or(0, |s| s.min_len)
                    };
                    if n < min && !mutants::active("side_short_ignored") {
                        return Err(AbortReason::SideShort);
                    }
                    return self.close_frame_link(&vm, at, &p);
                }
                None => {}
                // R2: a loop of a recursive function is unrolled (see `target`); section 131B.1 (`retf` bit 13): not the caller's loop after a pop
                Some(false) if self.side_unroll() && !self.caller_loop_after_pop(depth) => {}
                // section 78.4 (`outerlink`): the untraced head of an outer loop around a traced inner loop (same frame or caller after `RETF`):
                // record past it once to link directly back into the inner loop head instead of stitching an extra side trace at the outer head
                Some(false)
                    if self.cfg.outer_link
                        && !self.outer_pass
                        && !mutants::active("outerlink_never")
                        && ((self.segs.is_empty() && outer_ok)
                            || (self.seg_pops() == 1 && !self.cfg.fn_root)) =>
                {
                    self.outer_pass = true;
                    self.stitch_use |= 32;
                }
                // N3a: the caller's loop head has no root trace (yet): the recording ends with the stitching exit before it (tier 1 dispatches the head)
                Some(false)
                    if !self.segs.is_empty() && !mutants::active("retf_untraced_aborts") =>
                {
                    retf_stop = true
                }
                Some(false) => return Err(AbortReason::SideUntraced),
                Some(true) => {
                    let n: u32 = self.cost.iter().sum();
                    // (T9: a side trace that popped into a linking caller and reaches its loop head closes the nest at any length; section 78.4: so
                    // does one that passed the outer loop's head)
                    let min = if self.inner_ret_used || self.outer_pass {
                        0
                    } else {
                        self.cfg.side.as_ref().map_or(0, |s| s.min_len)
                    };
                    if n < min && !mutants::active("side_short_ignored") {
                        return Err(AbortReason::SideShort);
                    }
                    self.dsettle(&vm, at)?;
                    self.link = Some(at);
                    return Ok(Flow::Closed(Box::new(self.close())));
                }
            }
        } else if frame_head && !mutants::active("frame_link_never") {
            if self.pcall.is_some() {
                return Err(AbortReason::CFunc);
            }
            return self.close_frame_link(&vm, at, &p);
        } else if !self.segs.is_empty() && depth == 0 {
            // section 78.1: a generic continuation root after its pop links at a traced loop head of the caller, and ends with the stitching exit
            // at an untraced one
            match reached_head {
                Some(true) => {
                    self.dsettle(&vm, at)?;
                    self.link = Some(at);
                    return Ok(Flow::Closed(Box::new(self.close())));
                }
                Some(_) => retf_stop = true,
                None => {}
            }
        } else if nest_head == Some(true) && !mutants::active("nest_link_never") {
            self.dsettle(&vm, at)?;
            self.link = Some(at);
            return Ok(Flow::Closed(Box::new(self.close())));
        } else if depth == 0 && at == self.head && !self.path.is_empty() {
            // section 108.1: the next iteration reads typed slots
            self.dsettle(&vm, at)?;
            if let Some((slot, from, to)) = self.sm.unstable(&self.b.ir) {
                if super::cache::verbose_aborts() {
                    eprintln!(
                        "[trace] unstable: slot {slot} {from:?} -> {to:?} at head {} (restarts left {})",
                        self.head, self.restarts_left
                    );
                }
                if self.restarts_left == 0 || mutants::active("restarts_never") {
                    return Err(AbortReason::Unstable);
                }
                // TR24c: re-record in place from the types the finished iteration produced
                if !mutants::active("restarts_unbounded") {
                    self.restarts_left -= 1;
                }
                self.rerec += 1;
                super::cache::note_restart(vm.st);
                self.reset();
                self.cur_len = code.len();
                self.begin(&vm)?;
            } else {
                if mutants::active("dep_edge_at_install") {
                    // mutant: the edges are registered at install (here) instead of when the call is inlined
                    for p in std::mem::take(&mut self.late_dep) {
                        if let Some(h) = self.cfg.deps.clone() {
                            if !(h.register)(vm.st, &p) {
                                return Err(AbortReason::DepFreed);
                            }
                        }
                    }
                }
                return Ok(Flow::Closed(Box::new(self.close())));
            }
        }
        // section 131B.1 (`retf` bit 13): after a pop, the backward edge of a loop of the caller to its untraced head ends the recording with the
        // stitching exit in FRONT of the edge (N3a ended it behind the edge, at the head: tier 1 then never ran the caller's back edge, the head never
        // got hot, and the exit at the head grew a side trace that stood in for the caller loop's root)
        if back_untraced {
            RETF131_N.with(|c| c[0].set(c[0].get() + 1));
            retf_stop = true;
        }
        if let Some(f) = self.step_mid(&vm, idx, depth, si, cont_unroll, retf_stop)? {
            return Ok(f);
        }
        self.step_tail(vm, idx, tp)
    }

    /// Section 136Q (stage 1): a quiet step ([`SI_LOUD`] clear at its pc) in a recorder state where every formation question of
    /// [`Rec::on_step`] has its "nothing" answer: the step after the first one (no `begin`), not the root head, no `FORPREP` / backward-edge link
    /// pending, not in the caller's frame after a pop (whose loop and continuation heads are asked at any pc), not a backward arrival in the root
    /// frame (a nest root's inner-loop / leave-loop abort), the expected frame already bound to its `CallInfo`. It runs the validation, the
    /// collector / dependency checks, the light step and the shared rest ([`Rec::step_mid`], [`Rec::step_tail`]) and nothing else. `None`: not
    /// such a step (nothing was changed): the full path runs. The skipped blocks of the full path are no-ops in this state, so the recording is
    /// the same (rec-oracle).
    fn step_quiet(&mut self, st: &mut State, ci: Ci, pc: *const u32, tp: u64) -> Option<R<Flow>> {
        let pend = self.pend?;
        let depth = pend.depth;
        let f = self.frames.get(depth)?;
        if f.ci != ci.as_ptr() as usize
            || self.phase == Phase::WaitHead
            || self.path.is_empty()
            || (depth == 0 && !self.segs.is_empty())
            || self.prep_link.is_some()
            || self.fused_iowrite.is_some()
            || self.back_link.get().is_some()
            || st.hook_mask() != 0
            || mutants::active("rec_no_validate")
        {
            return None;
        }
        let cl = st.ci_lclosure(ci)?;
        let p = cl.proto();
        let code = p.code();
        let idx = (pc as usize).wrapping_sub(code.as_ptr() as usize) / 4;
        // (the validation of the full path, for a frame bound to its `CallInfo`)
        if !(jit_hooks::thread_ptr(st) as usize == self.thread
            && &*p as *const Proto as usize == f.proto
            && cl.as_ptr() as usize == f.closure
            && ci.r().func.0 == f.func_abs
            && idx < code.len()
            && pend.next == idx)
        {
            return None;
        }
        let si = {
            let l = &self.lows[f.low as usize];
            l.stepinfo
                .get_or_init(|| step_info(l, code, super::cache::head_pcs(st, &p).as_deref()))[idx]
        };
        let at = idx as u32;
        if si & SI_LOUD != 0
            || at == self.head
            || (depth == 0
                && self.path_depth.last() == Some(&0)
                && self.path.last().is_some_and(|&q| at <= q))
        {
            return None;
        }
        // (the questions of the `SI_ASK` instructions: false; `gm_root_ok`: its root rule without them)
        self.prep_link_ok = false;
        self.tprep_ok = false;
        self.tprep_ahead = false;
        self.gm_root_ok = depth == 0 && !self.cfg.fn_root;
        self.back_ok = None;
        if st.heap().watch_hit() {
            return Some(Err(AbortReason::DepFreed));
        }
        if let Some((ix, t)) = self.p1_pend.take() {
            if let Some(n) = self.b.ir.presize.get_mut(ix) {
                n.after = Some((t.flags(), t.hash_image()));
            }
        }
        if let Some(h) = self.cfg.deps.as_ref() {
            if !(h.alive)(st) {
                return Some(Err(AbortReason::DepFreed));
            }
        }
        self.retf_sel_ok = false;
        self.retf_untraced_loop = false;
        self.retf_self_traced = false;
        self.inner_ret_ok = false;
        self.cont_ret_ok = false;
        self.cont_pop_lazy_ok = false;
        let vm = Vm {
            base: ci.r().func.0 + 1,
            root_base: self.root_func + 1,
            k: p.k(),
            code,
            cl,
            st,
        };
        self.root_ptr = vm.st.slot_ptr(StkId(vm.root_base)) as usize;
        self.cur_depth = depth;
        self.next_depth = depth;
        self.cur_len = code.len();
        self.entered_lua |= depth > 0;
        let r_ls = if !self.cfg.lockstep {
            // (`Rec::lockstep` without the model: `pend` is set at a quiet step)
            self.pend = None;
            self.light_step(&vm)
        } else {
            let t_ls = super::phase::now();
            let r_ls = self.lockstep(&vm);
            super::phase::add(super::phase::LOCKSTEP, t_ls);
            r_ls
        };
        if let Err(e) = r_ls {
            return Some(Err(e));
        }
        self.top_in = self.top_rel.take();
        let cont_unroll = self.cont_unroll() && depth == 0;
        Some(
            match self.step_mid(&vm, idx, depth, si, cont_unroll, false) {
                Err(e) => Err(e),
                Ok(Some(f)) => Ok(f),
                Ok(None) => self.step_tail(vm, idx, tp),
            },
        )
    }

    /// Section 136Q: the part of a step from the loop / length limits to the stitching end of a pop (shared by [`Rec::on_step`] and
    /// [`Rec::step_quiet`]); `Some`: the step ends the recording. (Out of line, as [`Rec::step_tail`]: a quiet step's own frame stays small.)
    #[inline(never)]
    fn step_mid(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        depth: usize,
        si: u8,
        cont_unroll: bool,
        retf_stop: bool,
    ) -> R<Option<Flow>> {
        let at = idx as u32;
        if depth == 0
            && at < self.head
            && self.cfg.side.is_none()
            && !cont_unroll
            && self.segs.is_empty()
        {
            return Err(AbortReason::LeaveLoop);
        }
        if self.cfg.snap_cap != 0
            && super::cache::snapwaste_over(
                self.cfg.snap_cap,
                self.cfg.side.is_some(),
                self.b.ir.snaps.len(),
            )
        {
            super::diag::set_limit("snapwaste");
            SNAPWASTE_HIT.with(|c| c.set(true));
            return Err(AbortReason::TooLong);
        }
        if self.path.len() >= MAX_PATH
            || self.b.ir.ins.len() > MAX_INS - 16
            || (self.cfg.side.is_some() && self.b.ir.ins.len() > self.cfg.side_ins)
            || (self.cfg.max_ins != 0
                && self.b.ir.ins.len()
                    + self.b.cse_uv_hits as usize * usize::from(self.cfg.cloreuse)
                    > self.cfg.max_ins
                && !mutants::active("deep_ins_unbounded"))
        {
            // (H8: which limit, for the head table)
            super::diag::set_limit(if self.path.len() >= MAX_PATH {
                "path"
            } else if self.b.ir.ins.len() > MAX_INS - 16 {
                "ins"
            } else if self.cfg.side.is_some() && self.b.ir.ins.len() > self.cfg.side_ins {
                "sideins"
            } else {
                "deepins"
            });
            return Err(AbortReason::TooLong);
        }
        let mm_follower = self.mm_bridge.is_some() || std::mem::take(&mut self.mm_jmp);
        let dead = si & SI_DEAD != 0;
        if dead && !mm_follower {
            return self.diverge(|| format!("stepped on pc {at} that has no tier-1 label"));
        }
        // (MUTANT `stepinfo_cost_zero`: the step table's count is lost)
        let mut cost = if mutants::active("stepinfo_cost_zero") {
            0
        } else {
            u32::from(si >> 1 & 3)
        };
        debug_assert!(
            mutants::any_active()
                || (dead == (self.cur_low().label_kind(at) == LabelKind::Dead)
                    && cost == snap::step_cost(self.cur_low(), vm.code, at)),
            "step table of pc {at}"
        );
        if mm_follower && !mutants::active("mm_follower_free") {
            // N3: the interpreter fetches the `MMBIN*` behind a failed arithmetic instruction; tier 1 never does (no label)
            cost = cost.max(1);
        }
        self.path.push(at);
        self.path_proto.push(ProtoKey(self.frames[depth].proto));
        self.path_depth.push(depth as u8);
        if let Some(av) = self.cfg.avoid.as_deref() {
            // section 59: the old root's path up to (and including) the step where its dominant side trace left it
            if self.cfg.side.is_none()
                && self.path.len() == av.len()
                && av.iter().enumerate().all(|(i, &(pc, pr, dp))| {
                    self.path[i] == pc && self.path_proto[i].0 == pr && self.path_depth[i] == dp
                })
            {
                return Err(AbortReason::Reroot);
            }
        }
        self.cost.push(cost);
        self.cur_pc = at;
        self.cur_code = vm.code.as_ptr() as u64;
        if !mm_follower && self.cfg.mm {
            // N3b: the state a metamethod called by this step would restart from (section 111B-R, `RSTEP`: the journal of the step's changes
            // instead of a copy; debug builds keep the copy as the oracle of `mm_push`)
            self.sm.journal_start();
            if cfg!(debug_assertions) {
                self.st_sm.clone_from(&self.sm);
            }
            self.st_pc = at;
            self.st_step = self.path.len() as u32 - 1;
            self.st_top = self.top_code();
            self.st_low = self.frames[depth].low;
        }
        // P-O: inside an inlined protected call every guard uses the snapshot of the call
        self.cur_snap = self.pcall.as_ref().and_then(|c| c.snap);
        self.elided = None;

        if let Some(s) = self.tinl {
            // Section 111B.6 (`recx` bit 2): the body of the tail-called function runs under the snapshot taken before the `TAILCALL` (an exit
            // re-executes the tail call: nothing the body did is visible). That holds only while the body does nothing but compute: any step
            // outside the alias frame (a metamethod's frame) or on an instruction that is not pure for the operands it has ends the recording
            if depth != 1 || self.pcall.is_some() || !tinl_step_ok(&vm, idx) {
                return Err(AbortReason::TailCall);
            }
            self.cur_snap = Some(s);
        }
        self.insn_ir_start = self.b.ir.ins.len();
        if (!self.segs.is_empty() && (self.cfg.retf & 8 != 0 || retf_stop))
            || (self.segs.is_empty() && retf_stop)
        {
            // N2c (test mode `retf` bit 3): the first instruction of the caller after the pop. The recording ends here with the stitching exit (the caller's
            // body is not recorded yet): the snapshot is the state in the caller's frame, segment 1
            self.end_exit()?;
            return Ok(Some(Flow::Closed(Box::new(self.close()))));
        }
        Ok(None)
    }

    /// Section 136Q: the bytecode's recording and what follows it (shared by [`Rec::on_step`] and [`Rec::step_quiet`]).
    #[inline(never)]
    fn step_tail(&mut self, vm: Vm<'_>, idx: usize, tp: u64) -> R<Flow> {
        let tp = super::phase::p1(36, tp);
        let tpo = super::phase::p0();
        let next = self.record_one(&vm, idx);
        super::phase::p_op(self.cur_op, tpo);
        let tp = super::phase::p1(37, tp);
        let next = next?;
        self.dok = false;
        if self.lzretf_at != 0
            && self.cfg.lzretfmax != 0
            && !self.stitched
            && self.b.ir.ins.len() > self.lzretf_at + self.lzretf_budget as usize
        {
            // Section 89.1 (`lzretfmax`): a long continuation after the lazy pop (the exit records the native return next time)
            return Err(AbortReason::RetfLong);
        }
        if self.stitched {
            return Ok(Flow::Closed(Box::new(self.close())));
        }
        // TR32: the edge of a proto inlined by this instruction is registered now, before the callee runs a step
        if !self.want_dep.is_empty() {
            let protos = std::mem::take(&mut self.want_dep);
            if mutants::active("dep_edge_at_install") {
                self.late_dep.extend(protos);
            } else if let Some(h) = self.cfg.deps.clone() {
                for p in protos {
                    if !(h.register)(vm.st, &p) {
                        return Err(AbortReason::DepFreed);
                    }
                }
            }
        }
        if let Some(c) = self.reroot.take() {
            // N2c: the instruction just recorded was the root `RETURN` that `Rec::retf` turned into a `RETF`: the interpreter performs it
            // next; its caller becomes the root of the VM-side recording
            // SAFETY: `c` is the `previous` of the live root `CallInfo` (checked by `Rec::retf` this very step).
            let caller = unsafe { Ci::from_raw(c as *mut _) };
            if !jit_hooks::rec_reroot(vm.st, caller) {
                return Err(AbortReason::Frame);
            }
        }
        if let Some(c) = self.retail.take() {
            // section 86.1: the instruction just recorded was the root `TAILCALL` that `Rec::tailf` turned into a `TAILF`: the interpreter
            // replaces the root frame's function next
            if !jit_hooks::rec_retail(vm.st, vm.st.ci(), c) {
                return Err(AbortReason::Frame);
            }
        }
        self.pend = Some(Pend {
            next,
            depth: self.next_depth,
        });
        super::phase::p1(38, tp);
        Ok(Flow::Keep)
    }

    /// Start of the recorded iteration at `H`: entry model, `POLL`, `BUDGET` (7.8: `TOP`).
    fn begin(&mut self, vm: &Vm<'_>) -> R<()> {
        if self.nslots > MAX_EXTENT {
            super::diag::set_limit("extent");
            return Err(AbortReason::TooLong);
        }
        let side = self.cfg.side.is_some();
        // S1: the frame the recording starts in (the root unless the exit was inside inlined frames)
        let d0 = self.cur_depth;
        let low0 = self.frames[d0].low as usize;
        if side {
            // the exit pc of a parent trace: any tier-1 label; `rem` is what the label has prepaid (3.7)
            if self.lows[low0].label_kind(self.head) == LabelKind::Dead {
                return Err(AbortReason::Compile("side start has no tier-1 label"));
            }
            let lo = if mutants::active("fside_rem_root") {
                0
            } else {
                low0
            };
            self.start_rem = snap::land_info(&self.lows[lo], self.head).1;
        } else if self.lows[0].label_kind(self.head) != LabelKind::Head {
            return Err(AbortReason::Compile("loop head is not a tier-1 block head"));
        }
        // the model frame (lazily filled tables) and the closures' upvalues; the root closure is handle 1
        self.root_ptr = vm.st.slot_ptr(StkId(vm.root_base)) as usize;
        let root_cl = if d0 == 0 {
            vm.cl
        } else {
            // SAFETY: `root_ci` is the live root frame of the armed recording (validated by the VM at every step).
            vm.st
                .ci_lclosure(unsafe { Ci::from_raw(self.root_ci as *mut _) })
                .ok_or(AbortReason::Frame)?
        };
        let h = self.closure_handle(root_cl);
        debug_assert_eq!(h, 1);
        self.fill_closure(h);
        if !self.light {
            let nroot = if d0 == 0 { self.nslots } else { self.ext };
            let mut slots = std::mem::take(&mut self.model.slots);
            slots.clear();
            slots.reserve(nroot);
            for n in 0..nroot {
                slots.push(self.val_of(&vm.root_slot(n)));
            }
            self.model.slots = slots;
        }
        // S1: the closures of the virtual frames (the callee refs that upvalue accesses and the snapshots' function slots
        // go through): the exit stub stored the function slots with their types, so the loads are unchecked; they come
        // before `BUDGET` because snapshot 0 already carries the frames
        for k in 1..=d0 {
            let slot = self.frames[k].base_off - 1;
            if self.known.get(slot).copied().flatten() != Some(Ty::Lcf) {
                return Err(AbortReason::Frame);
            }
            let (r, _) = self.rd_slot(vm, slot)?;
            self.frames[k].cref = r;
        }
        // R1: the slots the parent's exit hands over in registers are defined first (unchecked, position-less loads): every snapshot, snapshot 0 included,
        // and the writeback name them, as the stack holds nothing for them
        // (section 114C: built in the entry map's own vectors, which it then is)
        let mut sm0 = std::mem::take(&mut self.entry_sm);
        sm0.reinit(if d0 == 0 { self.nslots } else { self.sm.len() });
        // (section 50: a carry link may also enter a side trace whose frames are virtual; its slots are root-relative and reach to the innermost frame)
        if let Some(sd) = self.cfg.side.as_ref().filter(|s| d0 == 0 || s.carry_link) {
            let carry = sd.carry.clone();
            self.b.ir.carry_link = sd.carry_link && !carry.is_empty();
            let lim = if d0 == 0 { self.nslots } else { self.sm.len() };
            for (slot, ty, src, tagok) in carry {
                if usize::from(slot) >= lim {
                    // (a register of a frame the parent popped: it may hold a dead object and nothing reads it: the carry entry stores it)
                    self.b.ir.carry_store.push((slot, ty, src, tagok));
                    continue;
                }
                self.need_ext(usize::from(slot) + 1)?;
                sm0.grow(usize::from(slot) + 1);
                // (the model learns the table / closure the slot holds, as `rd_slot` does before its load)
                let v = vm.root_slot(usize::from(slot));
                self.touch(&v)?;
                let r = self.b.emit_raw(Ins {
                    op: TOp::Sload,
                    t: ty,
                    flags: 0,
                    a: slot,
                    b: 0,
                    prev: NOREF,
                    aux: SLOAD_CARRIED << 16,
                })?;
                self.sm.def(usize::from(slot), r);
                sm0.def(usize::from(slot), r);
                self.b.ir.carry_in.push((slot, src, tagok));
            }
        }
        // Section 52 (`resink`): the tables the parent's exit had sunk are replayed (an allocation and the field stores from the exit area's replay words)
        // and stand for the slots that hold them; the sink pass sinks them again or reverts the replay (`sink::run`)
        if let Some(rp) = self
            .cfg
            .side
            .as_ref()
            .filter(|s| !s.replay.is_empty())
            .map(|s| s.replay.clone())
        {
            self.replay_sunk(vm, &rp, &mut sm0)?;
        }
        let mut frames0 = std::mem::take(&mut self.frbuf);
        frames0.clear();
        if !mutants::active("fside_frames_dropped") {
            self.frame_recs_into(self.cur_depth, &mut frames0);
        }
        // (section 111B.6: the head snapshot of a root recorded for one `top` carries it, [`TraceIr::entry_top`]; 0 otherwise)
        let s0 = snap::take(
            &mut self.b.ir,
            &sm0,
            self.head,
            Land::Pre,
            &frames0,
            self.entry_top,
        );
        self.frbuf = frames0;
        self.entry_sm = if mutants::active("carry_entry_snap_bare") {
            SlotMap::new(0)
        } else {
            sm0
        };
        self.meta.push(SnapMeta {
            step: 0,
            pc: self.head,
            uncharged: true,
            low: low0 as u32,
        });
        if !side {
            self.b
                .emit_flags(TOp::Poll, Ty::I64, 0, NOREF, NOREF, guard_aux(s0, 0))?;
        }
        self.budget_at = self
            .b
            .emit_flags(TOp::Budget, Ty::I64, 0, 0, NOREF, guard_aux(s0, 0))?;
        self.phase = Phase::Rec;
        Ok(())
    }

    /// Section 52 (`resink`): emits the replay of the parent exit's sunk tables `tabs` at the start of a side recording: per table the `XLOAD`s of its
    /// field values (and metatable), `TNEW` with its guard, `NEWREF` + guard + `HSTORE` (+ `TBAR`) per field in insertion order, `setmetatable` with its
    /// guard: the shape the sink pass recognises. Every guard names the start snapshot (taken right after, with the slots defined). The slot (and aliases)
    /// get the `TNEW`; the model keeps the table the handler materialised for the recording (it has exactly these sizes, fields and metatable) as the
    /// `TNEW`'s table. The replay is not evaluated by the lockstep: its values are entered directly.
    fn replay_sunk(
        &mut self,
        vm: &Vm<'_>,
        tabs: &[super::exit::ReplayTab],
        sm0: &mut SlotMap,
    ) -> R<()> {
        // (the instructions before the replay, the loads of the virtual frames' closures and carried slots, are evaluated first: `vals` is indexed by ref)
        if self.cfg.lockstep {
            self.eval_new()?;
        } else {
            self.light_new()?;
        }
        let s0 = self.b.ir.snaps.len() as u32;
        let first = self.b.ir.ins.len();
        let z = self.kint(0);
        let mut rp: Ref = 0;
        let mut lvals: Vec<u64> = Vec::new();
        for t in tabs {
            let v = vm.root_slot(usize::from(t.slot));
            let Some(real) = v.as_table() else {
                return Err(AbortReason::Compile("resink: the slot holds no table"));
            };
            let h = self.val_of(&v).bits;
            let mut vals: Vec<(Ref, Ref, Ty)> = Vec::with_capacity(t.fields.len());
            for &(key, ty) in &t.fields {
                // SAFETY: `Value` is `repr(C)` `{ tag word, payload }`; the key is a live interned short string (a constant of the parent trace).
                let kv = unsafe {
                    std::mem::transmute::<[u64; 2], Value>([u64::from(ctb(LUA_VSHRSTR)), key])
                };
                let Some(ks) = kv.as_strref() else {
                    return Err(AbortReason::Compile("resink: key"));
                };
                let fv = real.get_str(ks);
                let r = self.b.emit_raw(Ins {
                    op: TOp::Xload,
                    t: ty,
                    flags: 0,
                    a: rp,
                    b: 0,
                    prev: NOREF,
                    aux: 0,
                })?;
                lvals.push(self.val_of(&fv).bits);
                rp += 1;
                let k = self.b.ir.konst(KVal::Ptr(key, PtrKind::Raw));
                vals.push((k, r, ty));
            }
            let mt = match t.mt {
                Some(ty) => {
                    let r = self.b.emit_raw(Ins {
                        op: TOp::Xload,
                        t: ty,
                        flags: 0,
                        a: rp,
                        b: 0,
                        prev: NOREF,
                        aux: 0,
                    })?;
                    let mv = real.metatable().map_or(0, |m| self.handle(m));
                    lvals.push(mv);
                    rp += 1;
                    Some(r)
                }
                None => None,
            };
            let tn = self.b.emit_raw(Ins {
                op: TOp::Tnew,
                t: Ty::Tab,
                flags: 0,
                a: t.b as Ref,
                b: NOREF,
                prev: NOREF,
                aux: 0,
            })?;
            lvals.push(h);
            let guard = |b: &mut Self, a: Ref| {
                b.b.emit_raw(Ins {
                    op: TOp::Ne,
                    t: Ty::I64,
                    flags: F_GUARD,
                    a,
                    b: z,
                    prev: NOREF,
                    aux: guard_aux(s0, 0),
                })
            };
            guard(self, tn)?;
            lvals.push(0);
            for &(k, r, ty) in &vals {
                let n = self.b.emit_raw(Ins {
                    op: TOp::Newref,
                    t: Ty::P64,
                    flags: 0,
                    a: tn,
                    b: k,
                    prev: NOREF,
                    aux: 0,
                })?;
                guard(self, n)?;
                self.b.emit_raw(Ins {
                    op: TOp::Hstore,
                    t: Ty::I64,
                    flags: 0,
                    a: n,
                    b: r,
                    prev: NOREF,
                    aux: 0,
                })?;
                lvals.extend([0, 0, 0]);
                if collectable(ty) {
                    self.b.emit_raw(Ins {
                        op: TOp::Tbar,
                        t: Ty::I64,
                        flags: 0,
                        a: tn,
                        b: r,
                        prev: NOREF,
                        aux: 0,
                    })?;
                    lvals.push(0);
                }
            }
            if let Some(m) = mt {
                let l = self.b.emit_raw(Ins {
                    op: TOp::Lib,
                    t: Ty::Int,
                    flags: 0,
                    a: tn,
                    b: m,
                    prev: NOREF,
                    aux: lib::SETMT,
                })?;
                guard(self, l)?;
                lvals.extend([0, 0]);
            }
            for &s in std::iter::once(&t.slot).chain(&t.aliases) {
                let s = usize::from(s);
                self.need_ext(s + 1)?;
                sm0.grow(s + 1);
                self.sm.def(s, tn);
                sm0.def(s, tn);
            }
            self.b.ir.replay.push((tn, t.slot));
            self.ls_tnew.insert(tn, h);
        }
        let end = self.b.ir.ins.len();
        self.b.ir.replay_range = (first as u32, end as u32);
        debug_assert_eq!(lvals.len(), end - first);
        if self.cfg.lockstep {
            for v in lvals {
                self.vals.push(v);
                self.taint.push(false);
            }
        }
        self.evald = end;
        Ok(())
    }

    /// F2b: ends the recording with the linking exit at pc `at` of the inlined frame `depth > 0`, whose prototype `p`
    /// has a root trace at that head: the snapshot is the state before `at` (frames materialised, pre-count label), the
    /// exit is an always-taken guard (`EQ 0, 1`), and the pipeline makes the handler continue at the head's dispatch
    /// cell instead of the tier-1 label.
    fn close_frame_link(&mut self, vm: &Vm<'_>, at: u32, p: &Proto) -> R<Flow> {
        if self.b.ir.snaps.len() >= MAX_SNAPS - 2 {
            super::diag::set_limit("snaps");
            return Err(AbortReason::TooLong);
        }
        if self.cfg.link_dead_nil && self.cur_depth > 0 {
            // section 86.3: the dead temporaries of the linked frame at the head need no value; a table there would be materialised for nothing
            if let Some(pi) = super::cache::prune_cached(p, false, self.cfg.opencall) {
                if let Some(d) = pi.dead.get(at as usize).copied() {
                    let (base, n) = (
                        self.frames[self.cur_depth].base_off,
                        self.frames[self.cur_depth].nslots,
                    );
                    let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
                    for r in 0..n {
                        let s = base + r;
                        if crate::live::has(&d, r as u32)
                            && s < self.sm.len()
                            && self.sm.cur[s] != NOREF
                            && self.b.ir.ty_of(self.sm.cur[s]) == Ty::Tab
                        {
                            self.def_abs(s, nil);
                        }
                    }
                }
            }
        }
        self.dsettle(vm, at)?;
        let low = self.frames[self.cur_depth].low;
        let frames = self.frame_recs();
        self.cur_pc = at;
        let s = snap::take(&mut self.b.ir, &self.sm, at, Land::Pre, &frames, 0);
        self.meta.push(SnapMeta {
            step: self.path.len() as u32,
            pc: at,
            uncharged: false,
            low,
        });
        let (k0, k1) = (self.kint(0), self.kint(1));
        self.b.emit_raw(Ins {
            op: TOp::Eq,
            t: Ty::I64,
            flags: F_GUARD,
            a: k0,
            b: k1,
            prev: NOREF,
            aux: guard_aux(s, 0),
        })?;
        self.link = Some(at);
        self.frame_link = Some((s, ProtoKey(p as *const Proto as usize)));
        Ok(Flow::Closed(Box::new(self.close())))
    }

    /// Closes the iteration (rolled layout, 7.8).
    fn close(&mut self) -> Recorded {
        let tp = super::phase::p0();
        let r = self.close_in();
        super::phase::p1(39, tp);
        r
    }

    fn close_in(&mut self) -> Recorded {
        // (section 114C: the passes behind the recorder rewrite the constants: the memo of `konst` is for the recording only)
        self.b.ir.kmemo_set(false);
        let n: u32 = self.cost.iter().sum();
        let bi = (self.budget_at - REF_BIAS) as usize;
        let mut side = None;
        let end_side = self.stitched && self.cfg.side.is_some() && self.link.is_none();
        if let Some(link_pc) = self.link.or(end_side.then_some(self.cur_pc)) {
            // F2a: the poll before the link exits through the empty map at the head (uncharged: the budget register
            // already holds tier 1's state at the head, see `fixup` below)
            let link_snap = match self.frame_link {
                Some((s, _)) => s,
                None if end_side => self.end_snap.expect("end_exit sets end_snap"),
                None => {
                    let s =
                        snap::take(&mut self.b.ir, &SlotMap::new(0), link_pc, Land::Pre, &[], 0);
                    // (N3a: after a `RETF` the link is in the last segment, whose root is the caller)
                    self.meta.push(SnapMeta {
                        step: 0,
                        pc: link_pc,
                        uncharged: true,
                        low: if self.segs.is_empty() {
                            0
                        } else {
                            self.frames[0].low as u32
                        },
                    });
                    s
                }
            };
            // the label the trace is entered at had prepaid `start_rem` instructions: charge only the rest. The
            // refunds below keep using `n` (the exit state is a function of the virtual budget `b + start_rem - n`).
            let start_rem = if mutants::active("side_budget_no_rem") {
                0
            } else {
                self.start_rem
            };
            self.b.ir.ins[bi].a = (n - start_rem.min(n)) as Ref;
            side = Some(SideInfo {
                start_pc: self.head,
                start_rem: self.start_rem,
                link_pc,
                link_snap,
                link_proto: self.frame_link.map_or(
                    ProtoKey(if self.segs.is_empty() {
                        self.entry_proto
                    } else {
                        self.proto
                    }),
                    |f| f.1,
                ),
                frame_link: self.frame_link.is_some(),
                no_link: end_side,
                start_proto: self.start_proto,
                frameful: self.start_depth > 0,
                entry_tags: {
                    let mut t = [ENTRY_TAG_UNKNOWN; 256];
                    if let Some(sd) = self.cfg.side.as_ref() {
                        for &(slot, ty) in &sd.known {
                            if let Some(c) = t.get_mut(usize::from(slot)) {
                                *c = if ty == Ty::Nil {
                                    ENTRY_TAG_NIL
                                } else {
                                    super::exit::tag_of(ty).unwrap_or(ENTRY_TAG_UNKNOWN)
                                };
                            }
                        }
                    }
                    t
                },
            });
        } else {
            self.b.ir.ins[bi].a = n as Ref;
        }
        snap::fixup(&mut self.b.ir, &self.meta, &self.lows, &self.cost, n);
        if side.is_some() && !mutants::active("side_start_refund") {
            // the uncharged snapshots (the start state, the link poll) are the tier-1 state of their label as it is:
            // nothing is refunded, not even the prepaid rest of the block `fixup` subtracts for a mid-block label
            for (s, m) in self.b.ir.snaps.iter_mut().zip(&self.meta) {
                if m.uncharged {
                    s.refund = 0;
                }
            }
        }
        if mutants::active("snap_prune_dead") {
            snap::prune_dead(&mut self.b.ir, &self.meta, &self.sm.last_read);
        }
        if self.segs.is_empty() {
            self.oframe_prune();
        }
        if self.cfg.snapprune && self.segs.is_empty() {
            // SAFETY: the root frame's prototype is alive for the whole recording (its closure runs in the root frame).
            let p = unsafe { &*(self.frames[0].proto as *const Proto) };
            self.b.ir.prune =
                super::cache::prune_cached(p, self.cfg.snapprune_locals, self.cfg.opencall);
            // (section 111A-L: the loop pass prunes the entries it adds under the same rule: the switch holds until the next recording)
            snap::set_prune_nil(self.cfg.prunenil);
            snap::set_prune_live((self.cfg.snaplive >> 1) & 3);
            snap::prune_snaps_ex(&mut self.b.ir, true, ProtoKey(self.entry_proto));
        }
        self.dsnap_kinds();
        let mut ir = std::mem::take(&mut self.b.ir);
        if let Some(f) = self.b.rfwd.as_deref() {
            ir.rfwd = true;
            opt_mem::RFWD_STATS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            for (k, n) in f.stats.iter().enumerate() {
                opt_mem::RFWD_STATS[k + 1]
                    .fetch_add(u64::from(*n), std::sync::atomic::Ordering::Relaxed);
            }
        }
        ir.counts = vec![n];
        // (N2c: entry-relative extent / spare-CallInfo count over all segments: segment k's coordinates are `shift` slots higher, and the
        // CallInfo node of every popped frame exists already)
        let (ext_k, room_k) = (
            self.ext.saturating_sub(self.shift),
            (self.room as usize).saturating_sub(self.shift),
        );
        ir.extent = self
            .ext_entry
            .max(ext_k)
            .max(self.room_entry as usize)
            .max(room_k) as u16;
        if self.segs.is_empty() {
            ir.extent = self.ext.max(self.room as usize) as u16;
        }
        ir.depth = self
            .ci_entry
            .max(self.max_ci.saturating_sub(self.seg_pops() as u8));
        let has_segs = !self.segs.is_empty();
        ir.deps = Vec::with_capacity(1 + self.deps.len());
        ir.deps.push(ProtoKey(self.entry_proto));
        ir.deps.extend(self.deps.iter().copied());
        ir.head = (ProtoKey(self.entry_proto), self.head);
        if has_segs {
            ir.segs = std::mem::take(&mut self.segs);
            // section 98.1: the refund right behind each `RETURN` (`seg_steps[k]` is the first step after the k-th pop)
            let mut fetched: u32 = 0;
            let mut ci: usize = 0;
            ir.seg_refund = self
                .seg_steps
                .iter()
                .map(|&st| {
                    let end = (st as usize).min(self.cost.len());
                    while ci < end {
                        fetched += self.cost[ci];
                        ci += 1;
                    }
                    n as i32 - fetched as i32
                })
                .collect();
            // snapshots of the steps behind a `RETF` belong to its segment
            let mut seg_i: usize = 0;
            for (s, m) in ir.snaps.iter_mut().zip(&self.meta) {
                while seg_i < self.seg_steps.len() && m.step >= self.seg_steps[seg_i] {
                    seg_i += 1;
                }
                s.seg = seg_i as u8;
            }
            // (the plain link snapshot of the caller's loop head belongs to the last segment)
            if let Some(si) = side.as_ref().filter(|si| !si.frame_link && !end_side) {
                ir.snaps[si.link_snap as usize].seg = (ir.segs.len() - 1) as u8;
            }
        }
        ir.loop_at = None;
        ir.lib_site = self.cfg.lib_site;
        let rc_end = self.rec_call.is_some();
        ir.rec_call = self.rec_call.take();
        ir.rec_ret = self.rec_ret.map(|x| x.0);
        LA_LAST.with(|l| l.borrow_mut().clone_from(&self.la_seen.borrow()));
        ir.fn_root = self.cfg.fn_root && self.cfg.side.is_none() && ir.rec_call.is_none();
        ir.entry_top = self.entry_top;
        ir.idfold = self.idfolded;
        ir.rec_trip = self.rec_trip;
        ir.midfold = self.midfolded;
        Recorded {
            writeback: match self.rec_ret {
                Some((rr, r)) if rr.n == 1 => vec![SnapEntry {
                    slot: FUNC_SLOT,
                    r,
                    flags: 0,
                }],
                Some(_) => Vec::new(),
                None => {
                    let mut wb = self.sm.entries();
                    if let (Some(t), true, true) = (self.oframe_wb, rc_end, !has_segs) {
                        wb.retain(|e| e.flags != 0 || e.slot < t);
                    }
                    if let Some(si) = side.as_ref().filter(|si| !si.no_link && !si.frame_link) {
                        if !rc_end
                            && !has_segs
                            && self.cur_depth == 0
                            && !mutants::active("rolled_no_writeback")
                        {
                            // Section 75 (`oframe`) for side-trace link writebacks: drop returned-callee
                            // slots at or above frame 0's top (`base + maxstacksize`), which neither
                            // bytecode nor GC can ever read.
                            if let Some(t) = self.oframe_top() {
                                wb.retain(|e| e.flags != 0 || e.slot < t);
                            }
                            // F4 (`snapprune`) + `prunenil` for side-trace link writebacks at `link_snap`:
                            // drop dead numeric/bool/nil temporaries and rename dead collectables to `nil`.
                            if self.cfg.snapprune {
                                if let Some(pi) = ir.prune.clone() {
                                    let ls = ir.snaps[si.link_snap as usize];
                                    if ls.nframes == 0 && ls.frame == 0 && ls.top == 0 {
                                        let n = wb.len();
                                        let mut act_s = [1u8; 64]; // 0 = drop, 1 = keep, 2 = nil
                                        let mut act_v;
                                        let act: &mut [u8] = if n <= 64 {
                                            &mut act_s[..n]
                                        } else {
                                            act_v = vec![1u8; n];
                                            &mut act_v[..]
                                        };
                                        for idx in 0..n {
                                            let e = wb[idx];
                                            if e.flags != 0 || e.slot >= SNAP_PSEUDO {
                                                continue;
                                            }
                                            if wb
                                                .get(idx + 1)
                                                .is_some_and(|nx| nx.flags & SNAP_NKIND != 0)
                                            {
                                                continue;
                                            }
                                            let ty = ir.ty_of(e.r);
                                            if pi.drops(&ls, &e, ty) {
                                                act[idx] = 0;
                                            } else if snap::nil_instead(&pi, &ls, &e, ty, None) {
                                                act[idx] = 2;
                                            }
                                        }
                                        if act.iter().any(|&a| a != 1) {
                                            let nil_ref = if act.contains(&2) {
                                                ir.konst(KVal::Pri(Ty::Nil))
                                            } else {
                                                NOREF
                                            };
                                            let mut w = 0usize;
                                            for r in 0..n {
                                                match act[r] {
                                                    0 => {}
                                                    2 => {
                                                        let mut e = wb[r];
                                                        e.r = nil_ref;
                                                        wb[w] = e;
                                                        w += 1;
                                                    }
                                                    _ => {
                                                        wb[w] = wb[r];
                                                        w += 1;
                                                    }
                                                }
                                            }
                                            wb.truncate(w);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if rc_end && !has_segs && !self.chainlive_dead.is_empty() {
                        // Section 79.1 (`chainlive`): only plain entries holding numbers, `nil` or booleans (F4: never a collectable)
                        let ir = &ir;
                        let dead = &self.chainlive_dead;
                        wb.retain(|e| {
                            !(e.flags == 0
                                && dead.contains(&e.slot)
                                && matches!(
                                    ir.ty_of(e.r),
                                    Ty::Int | Ty::Num | Ty::Nil | Ty::False | Ty::True
                                ))
                        });
                    }
                    wb
                }
            },
            snap_step: self.meta.iter().map(|m| m.step).collect(),
            path: std::mem::take(&mut self.path),
            path_proto: std::mem::take(&mut self.path_proto),
            path_depth: std::mem::take(&mut self.path_depth),
            cost: std::mem::take(&mut self.cost),
            room: self.room,
            entry_snap: self.entry_snap,
            ir,
            n,
            rerec: self.rerec,
            side,
            stitched: self.stitched,
            inner_link: self.inner_linked,
            inner_ret: self.inner_ret_used,
            stitch_use: self.stitch_use | u8::from(self.cfg.cont_gen && self.cfg.side.is_none()),
            tailf0_first: self.tailf0_first,
            stitch_feeds: self.stitch_feeds.take(),
            co_end: self.co_end.take(),
        }
    }

    /// Makes room for slots below `n` (root-relative): the map, the model frame and the extent (`TooLong` above 200).
    fn need_ext(&mut self, n: usize) -> R<()> {
        if n > MAX_EXTENT {
            super::diag::set_limit("extent");
            return Err(AbortReason::TooLong);
        }
        self.ext = self.ext.max(n);
        self.sm.grow(n);
        while self.model.slots.len() < n {
            self.model.slots.push(Val::NIL); // never loaded: a callee writes its registers before reading them
        }
        Ok(())
    }

    /// The `Lowered` of a callee (TR5.5), cached per proto; `Compile` if it does not lower.
    fn low_for(&mut self, p: &Proto) -> R<u32> {
        let key = p as *const Proto as usize;
        if let Some(&i) = self.low_of.get(&key) {
            return Ok(i);
        }
        let l = if self.cfg.landcache {
            super::cache::landing_cached(p)
        } else {
            lower_for_landing(p).map(Rc::new)
        }
        .ok_or(AbortReason::Compile("callee does not lower"))?;
        self.lows.push(l);
        let i = (self.lows.len() - 1) as u32;
        self.low_of.insert(key, i);
        Ok(i)
    }

    /// The inlined frames `1..=cur_depth` as snapshots carry them.
    fn frame_recs(&self) -> Vec<snap::FrameRec> {
        let mut v = Vec::new();
        self.frame_recs_into(self.cur_depth, &mut v);
        v
    }

    /// Section 114C: the inlined frames `1..=depth` into `out` (a buffer kept by the recorder: a snapshot allocates nothing for them).
    fn frame_recs_into(&self, depth: usize, out: &mut Vec<snap::FrameRec>) {
        out.clear();
        out.extend(self.frames[1..=depth].iter().map(|f| snap::FrameRec {
            proto: ProtoKey(f.proto),
            func_slot: (f.base_off - 1) as u16,
            call_pc: f.call_pc,
            nresults: f.nresults,
            closure: f.cref,
            tail: f.tail,
            nextra: if f.vdelta != 0 { f.nextra as i32 } else { -1 },
            mm: f.mm.is_some(),
        }));
    }

    // ---- the lockstep model (TR17) ----

    fn handle(&mut self, t: TableRef) -> u64 {
        let key = t.as_ptr() as usize;
        if let Some(&h) = self.reg.get(&key) {
            return h;
        }
        self.model.tables.push(interp::MTable {
            array: Vec::new(),
            metatable: 0,
            // the flag byte as it is now: 5.4 (TR30) `BITRAS` for `ATOUCH`, F1 the metamethod-absence cache bits that
            // the metatable flag guards read (nothing recorded before this encounter can have changed them: a bit is
            // only ever set by the interpreter's own lookups and cleared by insertions, which are not recorded)
            flags: t.flags(),
            lsizenode: t.lsizenode(),
            // 5.4 (TR30): the model starts with the table's array limit (nothing recorded before this
            // encounter can have touched it: a touch is an access, which is an encounter)
            #[cfg(rustynail_lua54)]
            lenhint: t.alimit_hint(),
            #[cfg(not(rustynail_lua54))]
            lenhint: 0,
            nodes: Default::default(),
        });
        self.tabs.push(t);
        self.filled.push(false);
        let h = self.model.tables.len() as u64;
        self.reg.insert(key, h);
        // F1: the metatable word is the metatable's handle (a table may be its own metatable: the table is registered
        // first, so the recursion ends there)
        if let Some(mt) = t.metatable() {
            let mh = self.handle(mt);
            self.model.tables[h as usize - 1].metatable = mh;
        }
        h
    }

    /// The model handle of a closure (handle 1 is the root closure); its upvalues are copied by [`Rec::fill_closure`].
    fn closure_handle(&mut self, c: rn_core::value::Gc<LClosure>) -> u64 {
        let key = c.as_ptr() as usize;
        if let Some(&h) = self.cl_reg.get(&key) {
            return h;
        }
        self.model.closures.push(Vec::new());
        self.model.uv_rel.push(Vec::new());
        self.model.uv_cell.push(Vec::new());
        self.cls.push(c);
        self.cl_filled.push(false);
        let h = self.cls.len() as u64;
        self.cl_reg.insert(key, h);
        h
    }

    /// Copies the upvalues of closure `h` into the model (first encounter; nothing recorded before can have changed
    /// them: a store needs a `UREF` of this closure, which is an encounter).
    fn fill_closure(&mut self, h: u64) {
        let i = h as usize - 1;
        if self.cl_filled[i] {
            return;
        }
        self.cl_filled[i] = true;
        if self.light {
            return;
        }
        let c = self.cls[i];
        let mut ups = Vec::with_capacity(c.nupvalues());
        let mut rel = Vec::with_capacity(c.nupvalues());
        let mut cells = Vec::with_capacity(c.nupvalues());
        for u in 0..c.nupvalues() {
            let uv = c.upval(u);
            let v = self.val_of(&uv.get());
            // one model cell per REAL `UpVal` (P3d): closures that share an upvalue share its cell. The cell is
            // created at the first encounter of the `UpVal` (its value is the VM's then: only recorded stores can
            // have changed it, and each of them goes through an encountered closure, hence through its cell).
            let key = uv.as_ptr() as usize;
            let cell = match self.uv_cells.get(&key) {
                Some(&c) => c,
                None => {
                    self.model.cells.push(v);
                    let c = self.model.cells.len() as u32;
                    self.uv_cells.insert(key, c);
                    c
                }
            };
            cells.push(cell);
            ups.push(v);
            // (relative to the ENTRY base: `Model::shift` moves it to the current root after a `RETF`)
            rel.push(
                (uv.value_ptr() as usize).wrapping_sub(self.root_ptr.wrapping_add(16 * self.shift))
                    as u64,
            );
        }
        self.model.closures[i] = ups;
        self.model.uv_rel[i] = rel;
        self.model.uv_cell[i] = cells;
    }

    /// The model value of a VM value (a table or a Lua closure gets a handle; contents are copied by [`Rec::touch`]).
    fn val_of(&mut self, v: &Value) -> Val {
        match ty_of_value(v) {
            None => Val {
                t: Ty::Udata,
                bits: 0xDEAD,
            },
            Some(Ty::Lcf) => {
                let c = v.as_lclosure().expect("closure tag");
                Val {
                    t: Ty::Lcf,
                    bits: self.closure_handle(c),
                }
            }
            Some(Ty::Tab) => {
                let t = v.as_table().expect("table tag");
                Val {
                    t: Ty::Tab,
                    bits: self.handle(t),
                }
            }
            Some(t) => Val {
                t,
                bits: payload_bits(v, t),
            },
        }
    }

    /// A table or closure value enters the IR (an `SLOAD`, an element or upvalue load): its model array gets the true
    /// size (a zero-initialised allocation, nothing is copied), a closure's upvalues are copied.
    ///
    /// Why elements can be copied lazily, at the IR's first read or store of each one ([`Rec::fill_elem`], done when
    /// the lockstep evaluates that instruction, so the VM has already executed it): between the entry (`H`) and that
    /// instruction the VM can only have changed an element through an instruction the recorder recorded, as an
    /// `ASTORE` of that very element, and that store is the element's first access (it fills the element before it
    /// stores). Every source of a table reference is an encounter that allocates the array first: `SLOAD` (`rd`), an
    /// `ALOAD` / `ULOAD` of a table-valued cell (`array_get`, `Getupval`), the `FUNC_SLOT` closure (`begin`) and the
    /// callee closures (their `SLOAD` / `ULOAD` / `ALOAD`); call results, intrinsics and the registers of callees only
    /// carry refs and numbers that already exist, and nothing the recorder emits resizes an array (`Insert` aborts).
    /// `array_guards` asserts the encounter happened.
    fn touch(&mut self, v: &Value) -> R<()> {
        if let Some(c) = v.as_lclosure() {
            let h = self.closure_handle(c);
            self.fill_closure(h);
            return Ok(());
        }
        let Some(t) = v.as_table() else {
            return Ok(());
        };
        let h = self.handle(t);
        if self.filled[h as usize - 1] {
            return Ok(());
        }
        let asize = t.array_size() as usize;
        if self.elems.saturating_add(asize) > self.cfg.max_model_elems {
            return Err(AbortReason::Charge);
        }
        self.filled[h as usize - 1] = true;
        self.elems += asize;
        if !self.light {
            self.model.tables[h as usize - 1].array = zeroed_vals(asize);
        }
        Ok(())
    }

    /// Copies array element `ix` (0-based) of table `h` into the model (the IR's first access to it).
    fn fill_elem(&mut self, h: u64, ix: usize) {
        if self.light {
            return;
        }
        let key = h << 32 | ix as u64;
        if !self.efilled.insert(key) {
            return;
        }
        let Some(&t) = self.tabs.get((h as usize).wrapping_sub(1)) else {
            return;
        };
        debug_assert!(
            self.filled[h as usize - 1],
            "array of table {h} not allocated"
        );
        if ix >= self.model.tables[h as usize - 1].array.len() {
            return; // the IR interpreter reports it
        }
        let v = match t.peek_int_arr(ix as i64 + 1) {
            Some(e) => self.val_of(&e),
            None => Val::NIL,
        };
        self.model.tables[h as usize - 1].array[ix] = v;
    }

    /// Copies hash node `ix` of table `h` into the model (F1). Unlike array elements this is done **at record time**,
    /// before the VM executes the instruction: an `HSTORE` guards the old value of its node (the node must not hold
    /// nil), and the lazy copy of [`Rec::fill_elem`] would see the value the instruction has already stored. At record
    /// time the model is in step with the VM (the lockstep of the previous instruction has run), so the copy is the
    /// node's current value, and a node copied earlier has been kept current by the IR's own stores.
    fn fill_node(&mut self, h: u64, ix: usize) {
        if self.light || !self.nfilled.insert(h << 32 | ix as u64) {
            return;
        }
        let t = self.tabs[h as usize - 1];
        let (ktt, kbits) = t.node_key(ix);
        let int = ktt == LUA_VNUMINT;
        // T5: an object key (table, function, userdata, thread) is identified by its model word, as a value of that type is (`val_of`: a model handle
        // for a table or a Lua closure, the address otherwise)
        let obj = [LUA_VTABLE, LUA_VLCL, LUA_VCCL, LUA_VUSERDATA, LUA_VTHREAD]
            .iter()
            .any(|&k| ktt == ctb(k));
        let key = if ktt == ctb(LUA_VSHRSTR) || int {
            kbits
        } else if obj {
            // SAFETY: `Value` is `repr(C)` `{ tag word, payload }`; the node holds a live object of this tag (a dead key has the dead tag).
            let kv = unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(ktt), kbits]) };
            self.val_of(&kv).bits
        } else {
            0
        };
        let nv = t.node_value(ix);
        let val = if nv.tag() & 0x0F == LUA_TNIL {
            Val::NIL
        } else {
            self.val_of(&nv)
        };
        self.model.tables[h as usize - 1].nodes.insert(
            ix as u32,
            interp::MNode {
                key,
                val,
                next: t.node_next(ix),
                int,
            },
        );
    }

    /// F3: the model's [`TOp::Tnew`] made table `h`; it is the table the VM left in the instruction's register.
    fn adopt_new_table(&mut self, h: u64, ins: &Ins) -> R<()> {
        let real = self.post_val.take().and_then(|v| v.as_table());
        let Some(real) = real.filter(|_| h as usize == self.tabs.len() + 1) else {
            return self
                .diverge(|| format!("TNEW: no table in the VM's register (model handle {h})"));
        };
        let mlen = self.model.tables[h as usize - 1].array.len();
        if mlen != real.array_size() as usize {
            return self
                .diverge(|| format!("TNEW: model array {mlen} VM array {}", real.array_size()));
        }
        let m = &mut self.model.tables[h as usize - 1];
        m.flags = real.flags();
        m.lsizenode = real.lsizenode();
        #[cfg(rustynail_lua54)]
        {
            m.lenhint = real.alimit_hint();
        }
        self.elems += m.array.len();
        self.tabs.push(real);
        self.filled.push(true);
        self.reg.insert(real.as_ptr() as usize, h);
        let _ = ins;
        Ok(())
    }

    /// BUNDLE-M C1: the lockstep is off for this recording. What the step still does is what the *recorder* depends on and the lockstep only
    /// happened to drive: the VM-observed values (`post_val`) a `TNEW` adopts, the registration of the tables the trace creates (model
    /// handle, `tabs` for the collector watch, `reg`), and the element budget of the tables a `NEWREF` / `TSET` rebuilds
    /// ([`Rec::resync_table`]: `Charge`, the caches of lazily copied parts). Nothing is compared.
    #[inline(always)]
    fn light_step(&mut self, vm: &Vm<'_>) -> R<()> {
        if let Some(abs) = self.post_slot.take() {
            self.post_val = Some(vm.st.get(StkId(abs)));
        }
        self.pend_str.clear();
        self.pend_lit.clear();
        self.light_new()
    }

    /// [`Rec::light_step`]: the IR instructions emitted since the last step that change recorder state.
    #[inline(always)]
    fn light_new(&mut self) -> R<()> {
        // (section 114C: nothing of what the walk below looks at was appended since: the newest instruction of each of its ops lies before the
        // walk's position; section 136Q: this test inline, the walk out of line)
        let done = REF_BIAS as usize + self.evald;
        if [TOp::Tnew, TOp::Newref, TOp::Tset, TOp::Tlen, TOp::Lib]
            .iter()
            .all(|&op| (self.b.latest(op) as usize) < done)
        {
            self.evald = self.b.ir.ins.len();
            return Ok(());
        }
        self.light_walk()
    }

    /// [`Rec::light_new`]: the walk over the new instructions.
    #[inline(never)]
    fn light_walk(&mut self) -> R<()> {
        while self.evald < self.b.ir.ins.len() {
            let i = self.evald;
            let ins = self.b.ir.ins[i];
            self.evald += 1;
            match ins.op {
                TOp::Tnew => {
                    // (what `eval_mini` + `adopt_new_table` do: the same handle numbering, an empty model array: nothing reads it)
                    let h = self.model.tables.len() as u64 + 1;
                    let real = self.post_val.take().and_then(|v| v.as_table());
                    let Some(real) = real.filter(|_| h as usize == self.tabs.len() + 1) else {
                        return self.diverge(|| {
                            format!("TNEW: no table in the VM's register (model handle {h})")
                        });
                    };
                    self.model.tables.push(interp::MTable {
                        array: Vec::new(),
                        metatable: 0,
                        flags: real.flags(),
                        lsizenode: real.lsizenode(),
                        lenhint: 0,
                        nodes: Default::default(),
                    });
                    #[cfg(rustynail_lua54)]
                    {
                        self.model.tables[h as usize - 1].lenhint = real.alimit_hint();
                    }
                    self.elems += ins.aux as usize;
                    if !mutants::active("light_tnew_unregistered") {
                        self.tabs.push(real);
                        self.filled.push(true);
                        self.reg.insert(real.as_ptr() as usize, h);
                    }
                    self.ls_tnew.insert(REF_BIAS + i as Ref, h);
                }
                TOp::Newref | TOp::Tset => {
                    if ins.op == TOp::Newref {
                        self.newref_keys.pop_front();
                        self.newref_exp.pop_front();
                    }
                    let known = self.ls_tabs.pop_front().flatten();
                    let h = match known {
                        Some(t) => self.reg.get(&(t.as_ptr() as usize)).copied(),
                        None => self.ls_tnew.get(&ins.a).copied(),
                    };
                    if let Some(h) = h.filter(|_| !mutants::active("light_charge_skip")) {
                        if let Some(&t) = self.tabs.get(h as usize - 1) {
                            self.resync_table(h, t)?;
                        }
                    }
                }
                TOp::Tlen => {
                    self.post_val.take();
                }
                // section 84.2: the table `ASIZE` grew is one this trace created (the element budget, as `TSET`)
                TOp::Lib if ins.aux & 0xFF == lib::ASIZE => {
                    let known = self.ls_asize.pop_front();
                    let h = match known {
                        Some(t) => self.reg.get(&(t.as_ptr() as usize)).copied(),
                        None => self.ls_tnew.get(&ins.a).copied(),
                    };
                    if let Some(h) = h {
                        if let Some(&t) = self.tabs.get(h as usize - 1) {
                            self.resync_table(h, t)?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// F3: before the model evaluates a [`TOp::Newref`] (the VM has inserted the key): the table's hash and array parts may
    /// have been rebuilt by the rehash (every node index and the array size can differ), so the model of the table is
    /// rebuilt from the VM (the facts about it are killed, TR13.6) and told the node the key went to.
    fn sync_newref(&mut self, ins: &Ins) -> R<()> {
        let h = self.val_bits(ins.a);
        let Some(key) = self.newref_keys.pop_front() else {
            return self.diverge(|| "NEWREF without a recorded key".to_string());
        };
        let Some(&t) = self.tabs.get((h as usize).wrapping_sub(1)) else {
            return self.diverge(|| format!("NEWREF on unknown table handle {h}"));
        };
        let Some(ix) = t.short_str_node(key) else {
            return self.diverge(|| "NEWREF: the VM did not insert the key".to_string());
        };
        self.resync_table(h, t)?;
        self.model.newref_ix = Some(ix as u32);
        // A1: an inline insertion must have left exactly the hash part the plan said (a divergence aborts the recording)
        if let Some(exp) = self.newref_exp.pop_front() {
            match exp {
                Some((tr, img)) => {
                    if t.hash_image() != img {
                        return self.diverge(|| {
                            "NEWREF: the VM's insertion differs from the inline plan".to_string()
                        });
                    }
                    self.nr_img.insert(tr, Some(img));
                }
                None => {
                    if TraceIr::is_ins(ins.a) {
                        self.nr_img.insert(ins.a, None);
                    }
                }
            }
        }
        Ok(())
    }

    /// F3: rebuilds the model of table `h` from the VM after an instruction that may have rehashed it (TR13.6: every
    /// fact about its parts is gone; array elements are copied again lazily, hash nodes at record time).
    fn resync_table(&mut self, h: u64, t: TableRef) -> R<()> {
        let asize = t.array_size() as usize;
        if self.elems.saturating_add(asize) > self.cfg.max_model_elems {
            return Err(AbortReason::Charge);
        }
        self.elems += asize;
        if mutants::active("newref_model_stale") {
            // MUTANT: the model of the table keeps its pre-insertion nodes and array (TR13.6 kill forgotten)
            return Ok(());
        }
        let m = &mut self.model.tables[h as usize - 1];
        m.nodes.clear();
        m.flags = t.flags();
        m.lsizenode = t.lsizenode();
        if !self.light {
            m.array = zeroed_vals(asize);
        }
        #[cfg(rustynail_lua54)]
        {
            m.lenhint = t.alimit_hint();
        }
        self.filled[h as usize - 1] = true;
        self.efilled.retain(|k| k >> 32 != h);
        self.nfilled.retain(|k| k >> 32 != h);
        self.stored.retain(|&(hh, _)| hh != h);
        self.stored_nodes.retain(|&(hh, _)| hh != h);

        self.cell_taint.retain(|c| c.0 == 1 || c.1 != h);
        Ok(())
    }

    /// Evaluates the IR instructions emitted since the last step on the persistent model (TR17): each one runs alone
    /// through `tr::interp::run` on a one-instruction IR whose operands are the values computed before (so the cost of
    /// a step is independent of the trace length and of the table sizes). A guard that fails here is a divergence:
    /// the VM took the recorded path.
    fn eval_new(&mut self) -> R<()> {
        while self.evald < self.b.ir.ins.len() {
            let (v, t) = self.eval_one(self.evald)?;
            self.vals.push(v);
            self.taint.push(t);
            self.evald += 1;
        }
        Ok(())
    }

    fn val_bits(&self, r: Ref) -> u64 {
        if r == NOREF {
            0
        } else if r < REF_BIAS {
            interp::kbits(self.b.ir.kval(r))
        } else {
            self.vals[usize::from(r - REF_BIAS)]
        }
    }

    fn is_tainted(&self, r: Ref) -> bool {
        r != NOREF && r >= REF_BIAS && self.taint[usize::from(r - REF_BIAS)]
    }

    /// An operand of the one-instruction IR: a constant, or a pseudo `SLOAD` of a scratch slot holding the value.
    fn mini_operand(&self, mini: &mut TraceIr, extra: &mut Vec<Val>, base: usize, r: Ref) -> Ref {
        if r == NOREF {
            return NOREF;
        }
        if r < REF_BIAS {
            return mini.konst(self.b.ir.kval(r));
        }
        let t = self.b.ir.ty_of(r);
        extra.push(Val {
            t,
            bits: self.val_bits(r),
        });
        mini.emit(Ins {
            op: TOp::Sload,
            t,
            flags: 0,
            a: (base + extra.len() - 1) as Ref,
            b: 0,
            prev: NOREF,
            aux: 0,
        })
    }

    fn eval_one(&mut self, i: usize) -> R<(u64, bool)> {
        let ins = self.b.ir.ins[i];
        match ins.op {
            TOp::Sload if ins.a == FUNC_SLOT => {
                return Ok((
                    if mutants::active("retf_model_func_stale") {
                        1
                    } else {
                        self.model_func
                    },
                    false,
                ))
            } // the root closure is handle 1 (N3a: the current segment's after a `RETF`)
            TOp::Poll | TOp::Budget | TOp::Lroot => return Ok((0, false)),
            // N2c: the guards of a `RETF` hold by construction (the recorder checked the caller's identity); the model was rebased by `Rec::retf`
            TOp::Retf => {
                // (the model is rebased here, in IR order: the loads emitted before the `RETF` are evaluated against the callee's frame, which
                // happens one step later than their emission)
                let below = self.retf_below.pop_front().ok_or(AbortReason::Diverge)?;
                let mut s = below;
                s.append(&mut self.model.slots);
                self.model.slots = s;
                self.model.shift += ins.b;
                self.model_func = self.retf_funcs.pop_front().ok_or(AbortReason::Diverge)?;
                return Ok((0, false));
            }
            // section 86.1: the frame replacement keeps the base; the function slot holds the callee from here on
            TOp::Tailf => {
                self.model_func = self.retf_funcs.pop_front().ok_or(AbortReason::Diverge)?;
                return Ok((0, false));
            }
            // P-V: the constant string metatable: its model handle (registered by `string_method`)
            TOp::Kptr if ins.t == Ty::Lcf => {
                let p = self.val_bits(ins.a);
                let h = self
                    .cl_reg
                    .get(&(p as usize))
                    .copied()
                    .ok_or(AbortReason::Diverge)?;
                return Ok((h, false));
            }
            TOp::Kptr if ins.t == Ty::Tab => {
                let p = self.val_bits(ins.a);
                let h = self
                    .reg
                    .get(&(p as usize))
                    .copied()
                    .ok_or(AbortReason::Diverge)?;
                return Ok((h, false));
            }
            _ => {}
        }
        let (ra, rb) = ins.op.ref_operands();
        // the callee-identity guard compares the closure's proto with a proto address; the model's closures are
        // handles, and the recorder built the guard from the very closure the VM runs: it holds
        let mut bref = ins.b;
        if ins.op == TOp::Eqref
            && bref != NOREF
            && bref < REF_BIAS
            && matches!(
                self.b.ir.kval(bref),
                KVal::Ptr(_, PtrKind::Proto | PtrKind::LClosure)
            )
        {
            bref = ins.a;
        }
        let mut taint =
            ins.op == TOp::Calln || (ra && self.is_tainted(ins.a)) || (rb && self.is_tainted(bref));
        // memory: the first access to an array element copies it; cells carry the NaN taint
        let cell = match ins.op {
            TOp::Aload | TOp::Astore | TOp::Uload | TOp::Ustore | TOp::Hload | TOp::Hstore => {
                let addr = self.val_bits(ins.a);
                let (h, ix) = (addr >> 32, (addr & 0xFFFF_FFFF) as usize);
                let kind = match ins.op {
                    TOp::Uload | TOp::Ustore => 1,
                    TOp::Hload | TOp::Hstore => 2,
                    _ => 0,
                };
                if kind == 2 {
                    Some((2, h, ix))
                } else if kind == 0 {
                    self.fill_elem(h, ix);
                    Some((kind, h, ix))
                } else {
                    Some(self.ukey(h, ix))
                }
            }
            _ => None,
        };
        if let Some(c) = cell {
            match ins.op {
                TOp::Aload | TOp::Uload | TOp::Hload => taint |= self.cell_taint.contains(&c),
                _ => {
                    if self.is_tainted(ins.b) {
                        self.cell_taint.insert(c);
                    } else {
                        self.cell_taint.remove(&c);
                    }
                    if ins.op == TOp::Astore && !self.stored.contains(&(c.1, c.2)) {
                        self.stored.push((c.1, c.2));
                    }
                    if ins.op == TOp::Hstore && !self.stored_nodes.contains(&(c.1, c.2 as u32)) {
                        self.stored_nodes.push((c.1, c.2 as u32));
                    }
                }
            }
        }
        // F3: the model of a class-A helper learns the VM's choice (its placement, its border) first
        match ins.op {
            TOp::Newref => self.sync_newref(&ins)?,
            TOp::Tset => {
                let h = self.val_bits(ins.a);
                let Some(&t) = self.tabs.get((h as usize).wrapping_sub(1)) else {
                    return self.diverge(|| format!("TSET on unknown table handle {h}"));
                };
                self.resync_table(h, t)?;
            }
            TOp::Strto => {
                self.model.strto_result = self.pending_strto.take();
            }
            TOp::Lib if ins.aux & 0xFF == lib::TONUM_BASE => {
                self.model.strto_result = self.pending_strto.take();
            }
            TOp::Lib if ins.aux & 0xFF == lib::ASIZE => {
                // section 84.2: the array part was reallocated: the model of the table is rebuilt from the VM (as after `TSET`)
                self.model.str_result = self.post_strs.pop_front();
                let h = self.val_bits(ins.a);
                let Some(&t) = self.tabs.get((h as usize).wrapping_sub(1)) else {
                    return self.diverge(|| format!("ASIZE on unknown table handle {h}"));
                };
                self.resync_table(h, t)?;
            }
            TOp::Snew | TOp::Concat | TOp::Lib => {
                self.model.str_result = self.post_strs.pop_front();
                if self.model.str_result.is_none() {
                    return self
                        .diverge(|| format!("{:?} without a recorded result at %{i}", ins.op));
                }
                // section 129B.1: `LIB closure` (127B.2) returns a new Lua closure; the model holds closures by handle (`same` compares
                // `cl_reg[address]` with the model value), so its address becomes a registered handle here. Without this every lockstep
                // recording of a `CLOSURE` diverged: `+verify` panicked (inside `jit_call`, the recording hook: it cannot unwind), the debug
                // builds of the test harness aborted the recording (`Diverge`), so no test ever compiled a `CLOSURE`.
                if ins.op == TOp::Lib && ins.t == Ty::Lcf {
                    if let Some(p) = self.model.str_result {
                        // SAFETY: the address is the closure the interpreter has just stored in the instruction's register (read by the
                        // post-step capture from the live stack slot), alive for the step.
                        let c =
                            unsafe { rn_core::value::Gc::from_raw(p as usize as *mut LClosure) };
                        let h = self.closure_handle(c);
                        // (its upvalues: the VM's are still open (the frame's `RETURN` right behind closes them with these values),
                        // the helper's are closed: the model takes the values and marks them closed)
                        self.fill_closure(h);
                        // (only the upvalues captured from the stack: an inherited one is the enclosing closure's `UpVal`, as in the VM)
                        let cp = c.proto();
                        let descs = cp.upvalue_descs();
                        if let Some(rel) = self.model.uv_rel.get_mut(h as usize - 1) {
                            for (r, d) in rel.iter_mut().zip(descs.iter()) {
                                if d.instack {
                                    *r = interp::UV_REL_CLOSED;
                                }
                            }
                        }
                        self.model.str_result = Some(h);
                    }
                }
                // 5.4: the `#t` of `table.concat` moved the array limit (`luaH_getn`, as `TLEN`): the model follows the VM
                #[cfg(rustynail_lua54)]
                if ins.op == TOp::Lib && ins.aux & 0xFF == lib::CONCAT {
                    let h = self.val_bits(ins.a) as usize;
                    let Some(&real) = self.tabs.get(h.wrapping_sub(1)) else {
                        return self.diverge(|| format!("CONCAT on unknown table handle {h}"));
                    };
                    let m = &mut self.model.tables[h - 1];
                    m.lenhint = real.alimit_hint();
                    m.flags =
                        (m.flags & !interp::MODEL_BITRAS) | (real.flags() & interp::MODEL_BITRAS);
                }
            }
            TOp::Tnext => {
                self.model.next_result = self.pending_next.take();
                if self.model.next_result.is_none() {
                    return self.diverge(|| format!("TNEXT without a recorded result at %{i}"));
                }
            }
            TOp::Tlen => {
                let n = match self.pend_lens.pop_front() {
                    Some(l) => Some(l),
                    None => self.post_val.take().and_then(|v| v.as_int()),
                };
                self.model.len_result = n.map(|n| n as u64);
                if n.is_none() {
                    return self.diverge(|| format!("LEN result is not an integer at %{i}"));
                }
            }
            TOp::Calln if ins.aux == interp::CALLN_CLOCK => {
                if let Some(f) = self.post_val.take().and_then(|v| v.as_float()) {
                    return Ok((f.to_bits(), true));
                }
            }
            _ => {}
        }
        // BUNDLE-C: the common pure / load / store ops are evaluated directly (the same semantics as `interp::run` on the
        // one-instruction IR); a guard that would fail, and every op outside the list, takes the generic path below. Under
        // `+verify` (and in debug builds) the generic path runs as well and must agree.
        if let Some(bits) = self.fast_eval(&ins) {
            if self.cfg.verify || cfg!(debug_assertions) {
                let slow = self.eval_mini(i, ins, ra, rb, bref, taint)?;
                assert_eq!(
                    slow.0, bits,
                    "fast_eval disagrees with interp::run at %{i} {ins:?}"
                );
            }
            return Ok((bits, taint));
        }
        self.eval_mini(i, ins, ra, rb, bref, taint)
    }

    /// BUNDLE-C: direct evaluation of the ops that dominate the lockstep (see the call in `eval_one0`); `None` = not handled here
    /// (or the instruction's own guard would fail: the generic path reports it).
    fn fast_eval(&mut self, ins: &Ins) -> Option<u64> {
        let bits = aux_bits(ins.aux);
        let two = |s: &Self| -> Option<(u64, u64)> {
            (ins.a != NOREF && ins.b != NOREF).then(|| (s.val_bits(ins.a), s.val_bits(ins.b)))
        };
        match ins.op {
            TOp::Sload => {
                let s = self.model.slots.get(usize::from(ins.a))?;
                if bits & 1 != 0 && s.t != ins.t {
                    return None;
                }
                Some(s.bits)
            }
            TOp::Add => two(self).map(|(a, b)| (a as i64).wrapping_add(b as i64) as u64),
            TOp::Sub => two(self).map(|(a, b)| (a as i64).wrapping_sub(b as i64) as u64),
            TOp::Mul => two(self).map(|(a, b)| (a as i64).wrapping_mul(b as i64) as u64),
            TOp::Band => two(self).map(|(a, b)| a & b),
            TOp::Bor => two(self).map(|(a, b)| a | b),
            TOp::Bxor => two(self).map(|(a, b)| a ^ b),
            TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv => {
                two(self).map(|(a, b)| interp::fbin(ins.op, a, b))
            }
            TOp::Eq | TOp::Ne | TOp::Lt | TOp::Le | TOp::Gt | TOp::Ge | TOp::Ult | TOp::Uge => {
                let (a, b) = two(self)?;
                let ok = match ins.op {
                    TOp::Eq => a == b,
                    TOp::Ne => a != b,
                    TOp::Lt => (a as i64) < (b as i64),
                    TOp::Le => (a as i64) <= (b as i64),
                    TOp::Gt => (a as i64) > (b as i64),
                    TOp::Ge => (a as i64) >= (b as i64),
                    TOp::Ult => a < b,
                    _ => a >= b,
                };
                ok.then_some(0)
            }
            TOp::Aref | TOp::Uref => two(self).map(|(a, b)| a << 32 | (b & 0xFFFF_FFFF)),
            TOp::Aload => {
                if ins.a == NOREF {
                    return None;
                }
                let a = self.val_bits(ins.a);
                let (h, ix) = (a >> 32, (a & 0xFFFF_FFFF) as usize);
                let e = *h
                    .checked_sub(1)
                    .and_then(|x| self.model.tables.get(x as usize))?
                    .array
                    .get(ix)?;
                if bits & 1 != 0
                    && e.t != ins.t
                    && !(ins.flags & F_ANYSTR != 0 && matches!(e.t, Ty::ShrStr | Ty::LngStr))
                {
                    return None;
                }
                Some(e.bits)
            }
            TOp::Astore => {
                if ins.a == NOREF || ins.b == NOREF {
                    return None;
                }
                let a = self.val_bits(ins.a);
                let (h, ix) = (a >> 32, (a & 0xFFFF_FFFF) as usize);
                let nv = Val {
                    t: self.b.ir.ty_of(ins.b),
                    bits: self.val_bits(ins.b),
                };
                let e = h
                    .checked_sub(1)
                    .and_then(|x| self.model.tables.get_mut(x as usize))?
                    .array
                    .get_mut(ix)?;
                *e = nv;
                Some(0)
            }
            TOp::Tbar => Some(0),
            TOp::Fload => {
                if ins.a == NOREF {
                    return None;
                }
                let h = self.val_bits(ins.a);
                let t = h
                    .checked_sub(1)
                    .and_then(|x| self.model.tables.get(x as usize))?;
                match ins.b {
                    0 => Some(t.array.len() as u64),
                    1 | 5 => Some(h),
                    2 => Some(t.metatable),
                    3 => Some(u64::from(t.flags)),
                    4 => Some(u64::from(t.lsizenode)),
                    _ => None,
                }
            }
            TOp::Hrefk => {
                let (h, key) = two(self)?;
                let t = h
                    .checked_sub(1)
                    .and_then(|x| self.model.tables.get(x as usize))?;
                let bits = hrefk_idx(bits);
                match t.nodes.get(&bits) {
                    Some(n) if n.key == key && !n.int => Some(h << 32 | u64::from(bits)),
                    _ => None,
                }
            }
            TOp::Hshape => {
                // S4: the model has no layout ids (the recorded id held on the real table when the guard was recorded): it only checks the handle
                let h = self.val_bits(ins.a);
                h.checked_sub(1)
                    .and_then(|x| self.model.tables.get(x as usize))?;
                Some(0)
            }
            TOp::Hmiss => {
                let (h, key) = two(self)?;
                let (ix, delta) = hmiss_unpack(bits);
                let t = h
                    .checked_sub(1)
                    .and_then(|x| self.model.tables.get(x as usize))?;
                match t.nodes.get(&(ix as u32)) {
                    Some(n) if (n.key != key || n.int) && n.next == delta => Some(0),
                    _ => None,
                }
            }
            TOp::Hload => {
                if ins.a == NOREF {
                    return None;
                }
                let a = self.val_bits(ins.a);
                if a == interp::NEXT_CELL {
                    return None;
                }
                let (h, ix) = (a >> 32, (a & 0xFFFF_FFFF) as u32);
                let e = h
                    .checked_sub(1)
                    .and_then(|x| self.model.tables.get(x as usize))?
                    .nodes
                    .get(&ix)?;
                if bits & (HLOAD_WIDEN | HLOAD_KIND) != 0 {
                    // (section 108.1: the generic evaluation has the widened and kind loads)
                    return None;
                }
                if bits & 1 != 0
                    && e.val.t != ins.t
                    && !(ins.flags & F_ANYSTR != 0 && matches!(e.val.t, Ty::ShrStr | Ty::LngStr))
                {
                    return None;
                }
                Some(e.val.bits)
            }
            _ => None,
        }
    }

    /// The generic evaluation of one instruction: `interp::run` on a one-instruction IR whose operands are the values computed before.
    fn eval_mini(
        &mut self,
        i: usize,
        ins: Ins,
        ra: bool,
        rb: bool,
        bref: Ref,
        taint: bool,
    ) -> R<(u64, bool)> {
        let mut mini = std::mem::take(&mut self.scratch.mini);
        mini.reset();
        mini.snapshot(Default::default(), &[]); // snapshot 0: the instruction's own guard failed
        let base = self.model.slots.len();
        let mut extra = std::mem::take(&mut self.scratch.extra);
        extra.clear();
        let a = if ra {
            self.mini_operand(&mut mini, &mut extra, base, ins.a)
        } else {
            ins.a
        };
        let b = if rb {
            self.mini_operand(&mut mini, &mut extra, base, bref)
        } else {
            ins.b
        };
        let aux = if ins.op.always_guard() || ins.flags & F_GUARD != 0 {
            guard_aux(0, aux_bits(ins.aux))
        } else if let Some(v) = ins.third() {
            ins.aux_with_third(self.mini_operand(&mut mini, &mut extra, base, v))
        } else {
            ins.aux
        };
        let rr = mini.emit(Ins {
            op: ins.op,
            t: ins.t,
            flags: ins.flags,
            a,
            b,
            prev: NOREF,
            aux,
        });
        // the probe: report the instruction's value through an always-failing guard
        let s1 = mini.snapshot(
            Default::default(),
            &[SnapEntry {
                slot: 0,
                r: rr,
                flags: 0,
            }],
        );
        let (k0, k1) = (mini.kint(0), mini.kint(1));
        mini.emit(Ins {
            op: TOp::Eq,
            t: Ty::I64,
            flags: F_GUARD,
            a: k0,
            b: k1,
            prev: NOREF,
            aux: guard_aux(s1, 0),
        });
        self.model.slots.extend_from_slice(&extra);
        let mut vbuf = std::mem::take(&mut self.scratch.vbuf);
        let res = interp::run_buf(&mini, &mut self.model, &mut vbuf);
        self.model.slots.truncate(base);
        self.scratch = Scratch { mini, extra, vbuf };
        match res {
            Ok(interp::Outcome::Exit { snap, slots }) if snap == s1 => {
                let bits = slots[0].2.bits;
                if ins.op == TOp::Tnew {
                    self.adopt_new_table(bits, &ins)?;
                }
                #[cfg(rustynail_lua54)]
                if ins.op == TOp::Tlen && ins.aux == 0 {
                    // `luaH_getn` moved the array limit: the model follows the VM
                    let h = self.val_bits(ins.a);
                    let real = self.tabs[h as usize - 1];
                    let m = &mut self.model.tables[h as usize - 1];
                    m.lenhint = real.alimit_hint();
                    // (and `BITRAS`: `luaH_getn` sets it when the limit stops being the array size; `ATOUCH` of the model reads it)
                    m.flags =
                        (m.flags & !interp::MODEL_BITRAS) | (real.flags() & interp::MODEL_BITRAS);
                }
                Ok((bits, taint))
            }
            other => {
                self.diverge(|| format!("the IR interpreter ended with {other:?} at %{i} {ins:?}"))
            }
        }
    }

    /// Does the VM value `real` equal the model value `m`? Exact bits (floats too); `lenient`: a NaN equals any NaN
    /// (the value derives from a `CALLN` helper: the interpreter canonicalises its NaNs, the VM's are libm's).
    fn same(&self, real: &Value, m: Val, lenient: bool) -> bool {
        let Some(t) = ty_of_value(real) else {
            return true; // not modelled
        };
        if t != m.t {
            return false;
        }
        match t {
            Ty::Num => {
                let (r, b) = (real.as_float().unwrap_or(0.0), f64::from_bits(m.bits));
                r.to_bits() == m.bits || (lenient && r.is_nan() && b.is_nan())
            }
            Ty::Tab => real
                .as_table()
                .is_some_and(|t| self.reg.get(&(t.as_ptr() as usize)) == Some(&m.bits)),
            Ty::Lcf => real
                .as_lclosure()
                .is_some_and(|c| self.cl_reg.get(&(c.as_ptr() as usize)) == Some(&m.bits)),
            _ => payload_bits(real, t) == m.bits,
        }
    }

    /// F8: watches the tables registered since the last call. The recorder keeps raw handles to every table it has
    /// encountered (`tabs`, `reg` keys by address); a collector step inside the recording (every allocating instruction is a
    /// safepoint) may free one that the program has dropped (a table replaced by a tail call, a dead `local`), and the
    /// lockstep would then read freed memory, and a new table could reuse the address. The collector sets a flag when it
    /// frees a watched object ([`rn_core::gc::Heap::watch_object`]) and the next step aborts the recording (`DepFreed`, no
    /// penalty); nothing is kept alive, so the run's GC behaviour stays the interpreter's.
    /// Pins the constant string a folded `CONCAT` of this step put into the IR (nothing was allocated or swept since it was found).
    fn pin_kstr(&mut self, st: &mut State) {
        if let Some(b) = self.kstr_pin.take() {
            // MUTANT `concat_fold_no_pin`: nothing keeps the folded string alive
            if !mutants::active("concat_fold_no_pin") {
                st.heap().jit_pin_str(&b);
            }
        }
    }

    fn watch_new(&mut self, st: &mut State) {
        if mutants::active("rec_no_watch") {
            return;
        }
        for t in &self.tabs[self.pinned..] {
            st.heap().watch_object(t.as_ptr().cast());
        }
        self.pinned = self.tabs.len();
        for c in &self.cls[self.cls_pinned..] {
            st.heap().watch_object(c.as_ptr().cast());
        }
        self.cls_pinned = self.cls.len();
        // section 77.3: the closures held by identity (their addresses are constants of the trace)
        for &a in &self.uvk_cl[self.uvk_watched.min(self.uvk_cl.len())..] {
            st.heap().watch_object(a as *mut _);
        }
        self.uvk_watched = self.uvk_cl.len();
    }

    /// TR17: the instruction recorded last, checked against the VM's frame (the successor pc is checked by the validation of
    /// the step): the new IR instructions are evaluated, then every tracked slot, every array element the IR stored to and
    /// (after a `SETUPVAL`) every upvalue of an encountered closure is compared with the VM.
    fn lockstep(&mut self, vm: &Vm<'_>) -> R<()> {
        if self.pend.take().is_none() {
            return Ok(());
        }
        if !self.cfg.lockstep {
            return self.light_step(vm);
        }
        if let Some(t) = self.top_rel {
            // F4: the `thread.top` the producer of a multiple-result sequence left (TR22b relaxed)
            if vm.st.top().0 != vm.root_base + t {
                let real = vm.st.top().0;
                return self.diverge(|| {
                    format!(
                        "top: VM {}, model {}",
                        real as isize - vm.root_base as isize,
                        t
                    )
                });
            }
        }
        if !self.pend_str.is_empty() {
            let slots = std::mem::take(&mut self.pend_str);
            let mut lits = std::mem::take(&mut self.pend_lit).into_iter();
            self.post_strs = slots
                .into_iter()
                .map(|abs| {
                    if abs == usize::MAX {
                        1
                    } else if abs == usize::MAX - 1 {
                        2 // F2: a string comparison that came out true
                    } else if abs & FINDP_LIT != 0 {
                        lits.next().unwrap_or(1)
                    } else if abs & FINDP_PACK != 0 {
                        // T8: `FINDP` of a call with both results: `end << 32 | (start + 1)`
                        let a0 = abs & !FINDP_PACK;
                        match (
                            vm.st.get(StkId(a0)).as_int(),
                            vm.st.get(StkId(a0 + 1)).as_int(),
                        ) {
                            (Some(s), Some(e)) => ((e as u64) << 32) | (s as u64).wrapping_add(1),
                            _ => 1,
                        }
                    } else {
                        let v = vm.st.get(StkId(abs));
                        // P-B: a `Lib` result is a string, a light C function (its address) or `byte + 1`
                        if v.tag() == LUA_VLCF {
                            v.as_native().map_or(1, |f| f as usize as u64)
                        } else if let Some(i) = v.as_int() {
                            (i as u64).wrapping_add(1)
                        } else if let Some(f) = v.as_float() {
                            // BUNDLE-H: `math.random()`: the helper's result is the 53-bit integer of the float plus one
                            ((f * 9007199254740992.0) as u64).wrapping_add(1)
                        } else if let Some(c) = v.as_cclosure() {
                            // (section 78.1: `GMATCH_NEW` returns the iterator closure)
                            c.as_ptr() as u64
                        } else if let Some(c) = v.as_lclosure() {
                            // (section 127B.2: `CLOSURE` returns the new Lua closure)
                            c.as_ptr() as u64
                        } else {
                            // (a collector step right behind the instruction cleared the dead slice above the result: any address)
                            v.as_strref().map_or(1, |s| s.as_ptr() as u64)
                        }
                    }
                })
                .collect();
        }
        if let Some(abs) = self.post_slot.take() {
            self.post_val = Some(vm.st.get(StkId(abs)));
        }
        self.eval_new()?;
        // F6: slots at or above the current frame's top are dead (a popped inlined callee's registers stay in the IR model): the
        // interpreter may use that slice as scratch (`luaH_newkey` / rehash keep the table at `top` while they allocate), so the VM
        // value there means nothing. The results of a multiple-result sequence (`top_rel`) are live beyond the frame.
        let limit = {
            let f = &self.frames[self.cur_depth];
            let l = f.base_off + f.nslots;
            self.top_rel.map_or(l, |t| l.max(t))
        };
        for slot in 0..self.sm.len() {
            let r = self.sm.cur[slot];
            if r == NOREF || self.stale.contains(&slot) || slot >= limit {
                continue;
            }
            let real = vm.root_slot(slot);
            let (tw, pw) = real.raw_words();
            if self.ls_memo.get(slot) == Some(&(r, tw, pw)) {
                continue;
            }
            let mut v = Val {
                t: self.b.ir.ty_of(r),
                bits: self.val_bits(r),
            };
            if let Some(&(k, _)) = self.dk.get(&r) {
                // section 108.1: a dynamic number is the integer of its float when its kind is 1
                if self.val_bits(k) != 0 {
                    v = Val::int(f64::from_bits(v.bits) as i64);
                }
            }
            if !self.same(&real, v, self.is_tainted(r)) {
                return self.diverge(|| format!("slot {slot}: VM {real:?}, IR {v:?}"));
            }
            if self.ls_memo.len() <= slot {
                self.ls_memo.resize(slot + 1, (NOREF, 0, 0));
            }
            self.ls_memo[slot] = (r, tw, pw);
        }
        for &(h, ix) in &self.stored {
            let t = self.tabs[h as usize - 1];
            let real = t.peek_int_arr(ix as i64 + 1).unwrap_or(Value::NIL);
            let e = self.model.tables[h as usize - 1].array[ix];
            if !self.same(&real, e, self.cell_taint.contains(&(0, h, ix))) {
                return self.diverge(|| format!("table {h}[{}]: VM {real:?}, IR {e:?}", ix + 1));
            }
        }
        for &(h, ix) in &self.stored_nodes {
            let t = self.tabs[h as usize - 1];
            let real = t.node_value(ix as usize);
            let Some(e) = self.model.tables[h as usize - 1].nodes.get(&ix).copied() else {
                return self.diverge(|| format!("table {h} node {ix}: not in the model"));
            };
            if !self.same(&real, e.val, self.cell_taint.contains(&(2, h, ix as usize))) {
                return self
                    .diverge(|| format!("table {h} node {ix}: VM {real:?}, IR {:?}", e.val));
            }
        }
        if cfg!(rustynail_lua54) {
            // TR30: the model's array limits are the VM's (`ATOUCH` mirrors `alimit_touch` exactly)
            #[cfg(rustynail_lua54)]
            for (h, t) in self.tabs.iter().enumerate() {
                if self.filled[h] && t.alimit_hint() != self.model.tables[h].lenhint {
                    return self.diverge(|| {
                        format!(
                            "table {}: VM alimit {}, IR {}",
                            h + 1,
                            t.alimit_hint(),
                            self.model.tables[h].lenhint
                        )
                    });
                }
            }
        }
        if self.ups_dirty {
            for (h, c) in self.cls.iter().enumerate() {
                if !self.cl_filled[h] {
                    continue;
                }
                if vm
                    .st
                    .g()
                    .heap
                    .quarantined()
                    .contains(&(c.as_ptr() as usize))
                {
                    return Err(AbortReason::DepFreed);
                }
                for u in 0..c.nupvalues() {
                    if self.in_root_frame(c.upval(u).value_ptr() as usize) {
                        continue; // N1: a root-frame slot, compared with the slot map above
                    }
                    let e = &self.model.upval(h as u64 + 1, u).expect("filled closure");
                    let real = c.upval(u).get();
                    let lenient = self.cell_taint.contains(&self.ukey(h as u64 + 1, u));
                    if !self.same(&real, *e, lenient) {
                        return self.diverge(|| {
                            format!("closure {} upvalue {u}: VM {real:?}, IR {e:?}", h + 1)
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// The taint key of upvalue `ix` of closure `h`: `(1, cell, 0)` (the shared cell of its real `UpVal`).
    fn ukey(&self, h: u64, ix: usize) -> (u8, u64, usize) {
        let c = self.model.uv_cell[h as usize - 1]
            .get(ix)
            .copied()
            .unwrap_or(0);
        (1, u64::from(c), if c == 0 { ix } else { 0 })
    }

    // ---- emission helpers ----

    fn ins(&mut self, op: TOp, t: Ty, a: Ref, b: Ref) -> R<Ref> {
        // 181AP (`convzero`): `CONV(i) + 0.0` is `CONV(i)` (an integer converts to `+0.0` at worst, and `x + 0.0 = x` for every other float `x`
        // that is not `-0.0`). Mutant `convzero_any`: any float operand (wrong for `-0.0`).
        if op == TOp::Fadd && self.cfg.convzero {
            for (x, k) in [(a, b), (b, a)] {
                if self.b.ir.as_num(k).is_some_and(|f| f.to_bits() == 0)
                    && TraceIr::is_ins(x)
                    && (self.b.ir.at(x).op == TOp::ConvNumInt || mutants::active("convzero_any"))
                {
                    return Ok(x);
                }
            }
        }
        Ok(self.b.emit(op, t, a, b, 0)?)
    }

    /// Emits a guard of the current instruction. The snapshot (state before the instruction, TR3a) is created when
    /// the guard is really emitted: a guard that folds away or hits the CSE chain makes none.
    /// N3b: the guard `NE %alloc, 0` behind the class-A allocation at IR position `at`. Inside a metamethod frame whose body has changed
    /// nothing so far (only loads, arithmetic and guards since the call) it carries a snapshot of the state before the instruction that
    /// called the metamethod: an exit (a collector step is due) lets the interpreter run that instruction, instead of rebuilding the
    /// metamethod's frame and finishing it there (mutant `alloc_shallow_impure`: no purity check).
    fn alloc_guard(&mut self, a: Ref, b: Ref, at: usize) -> R<()> {
        let d = self.cur_depth;
        if d > 0 && self.pcall.is_none() {
            if let Some(ctx) = self.frames[d].ectx.clone() {
                let pure = self.b.ir.ins[ctx.ins_at..at]
                    .iter()
                    .all(|i| pcall_pure(i.op))
                    || mutants::active("alloc_shallow_impure");
                if pure && self.b.ir.snaps.len() < MAX_SNAPS - 2 {
                    let (land, _) = snap::land_info(&self.lows[ctx.low as usize], ctx.pc);
                    let s = snap::take(&mut self.b.ir, &ctx.sm, ctx.pc, land, &ctx.frames, ctx.top);
                    self.meta.push(SnapMeta {
                        step: ctx.step,
                        pc: ctx.pc,
                        uncharged: false,
                        low: ctx.low,
                    });
                    self.b
                        .emit_flags(TOp::Ne, Ty::I64, F_GUARD, a, b, guard_aux(s, 0))?;
                    return Ok(());
                }
            }
        }
        self.guard(TOp::Ne, Ty::I64, a, b, 0)?;
        Ok(())
    }

    fn guard(&mut self, op: TOp, t: Ty, a: Ref, b: Ref, bits: u32) -> R<Ref> {
        self.guard_with(op, t, a, b, bits, false)
    }

    /// A guard that may be an *entry guard* (TR6d: callee identity): when every operand is an entry value and no
    /// store precedes it on the path, it carries the entry snapshot (empty map at `H`, charged), which re-executes
    /// the whole iteration; otherwise it is an ordinary guard with its instruction's own snapshot. The mutant
    /// `entry_guard_past_store` ignores the stores.
    fn entry_guard(&mut self, op: TOp, t: Ty, a: Ref, b: Ref, bits: u32) -> R<Ref> {
        self.guard_with(op, t, a, b, bits, !(op == TOp::Eqref && self.cfg.ncallee))
    }

    fn guard_with(&mut self, op: TOp, t: Ty, a: Ref, b: Ref, bits: u32, entry: bool) -> R<Ref> {
        let at_entry = entry && self.entry_ok(a, b);
        let tentative = if at_entry {
            self.entry_snap
        } else {
            self.cur_snap
        }
        .unwrap_or(self.b.ir.snaps.len() as u32);
        let before = self.b.ir.ins.len();
        let rf = rn_core::jit_hooks::recfast_bits();
        let r =
            if rf & 32 != 0 && op == TOp::Hload && !at_entry && b == NOREF && self.b.hload_fresh(a)
            {
                // section 204BM (`recfast` bit 32): a typed `HLOAD` of the `HREFK` just emitted is appended as it is (no forwarding, no CSE hit)
                let ins = Ins {
                    op,
                    t,
                    flags: F_GUARD,
                    a,
                    b,
                    prev: self.b.latest(TOp::Hload),
                    aux: guard_aux(tentative, bits),
                };
                if rf & 16 != 0 {
                    // (check mode: the generic path runs and must have appended exactly this instruction)
                    let r = self.b.emit_flags(op, t, F_GUARD, a, b, ins.aux)?;
                    assert!(
                        self.b.ir.ins.len() == before + 1
                            && r == REF_BIAS + before as Ref
                            && self.b.ir.ins[before] == ins,
                        "recfast: fresh HLOAD of %{} is not the plain append",
                        a.wrapping_sub(REF_BIAS)
                    );
                    r
                } else {
                    self.b.emit_raw(ins)?
                }
            } else {
                self.b
                    .emit_flags(op, t, F_GUARD, a, b, guard_aux(tentative, bits))?
            };
        let emitted = self.b.ir.ins.len() > before && self.b.ir.ins[before].flags & F_GUARD != 0;
        if !emitted {
            // Section 113C: the recorder relies on the first guard of a step taking the step's snapshot before the step changes the slot
            // map (`mm_call` shifts the arguments behind the `__call` lookup, whose `HLOAD` always was a guard). A guard that forwarding
            // replaced leaves the snapshot to the next guard of the step, which takes the state of this moment from the journal of the
            // slot map; where no journal runs, the snapshot is taken here and now.
            if self.b.rfwd.is_some()
                && !at_entry
                && self.cur_snap.is_none()
                && self.elided.is_none()
                && matches!(
                    op,
                    TOp::Aload | TOp::Uload | TOp::Hload | TOp::Ult | TOp::Hstore
                )
                && !mutants::active("rfwd_elided_snap_late")
            {
                match self.sm.journal_len().filter(|_| self.pcall.is_none()) {
                    Some(n) => self.elided = Some((n, self.cur_depth, self.top_code())),
                    None => {
                        self.cur_snapshot()?;
                    }
                }
            }
            return Ok(r);
        }
        if !at_entry {
            self.pcall_guard_check(before)?;
        }
        if at_entry && self.entry_snap.is_none() {
            if self.b.ir.snaps.len() >= MAX_SNAPS - 2 {
                super::diag::set_limit("snaps");
                return Err(AbortReason::TooLong);
            }
            // the slice's `S0R`: the state at H (empty map), after the budget charge (`refund = n`, patched at close)
            // (section 117: a root recorded for one `top` (`recx` bit 4) re-executes its head, the consumer of the multiple-result sequence,
            // with that `top`: the entry snapshot carries it as snapshot 0 does; with 0 the exit left `thread.top = ci.top` and the consumer
            // read the frame's dead registers as values. MUTANT `recx_etop_entry_snap_bare`)
            let top = if mutants::active("recx_etop_entry_snap_bare") {
                0
            } else {
                self.entry_top
            };
            let s = snap::take(
                &mut self.b.ir,
                &self.entry_sm,
                self.head,
                Land::Pre,
                &[],
                top,
            );
            debug_assert_eq!(s, tentative);
            self.meta.push(SnapMeta {
                step: 0,
                pc: self.head,
                uncharged: false,
                low: 0,
            });
            self.entry_snap = Some(s);
        } else if !at_entry && self.cur_snap.is_none() && self.pcall.is_some() {
            // P-O: the snapshot of the inlined call's `CALL` (state before it), shared by every guard of the body
            let c = self.pcall.as_ref().unwrap();
            if self.b.ir.snaps.len() >= MAX_SNAPS - 2 {
                super::diag::set_limit("snaps");
                return Err(AbortReason::TooLong);
            }
            let (land, _) = snap::land_info(&self.lows[c.low as usize], c.pc);
            let s = snap::take(&mut self.b.ir, &c.sm, c.pc, land, &c.frames, c.top);
            debug_assert_eq!(s, tentative);
            self.meta.push(SnapMeta {
                step: c.step,
                pc: c.pc,
                uncharged: false,
                low: c.low,
            });
            self.cur_snap = Some(s);
            self.pcall.as_mut().unwrap().snap = Some(s);
        } else if !at_entry && self.cur_snap.is_none() {
            if self.b.ir.snaps.len() >= MAX_SNAPS - 2 {
                super::diag::set_limit("snaps");
                return Err(AbortReason::TooLong);
            }
            let s = self.step_snap()?;
            debug_assert_eq!(s, tentative);
            // Section 184AS (`snaplive` bit 0): this snapshot leaves out the slots above the innermost frame's top like `cur_snapshot`'s
            if self.cfg.snaplive & 1 != 0
                && !mutants::active("snaplive_step_oframe_off")
                && self.b.ir.snaps[s as usize].top == 0
            {
                if let Some(t) = self.oframe_top() {
                    self.oframe_lims.push((s, t));
                    super::ir::LIVE_DROPS[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            self.cur_snap = Some(s);
        }
        Ok(r)
    }

    /// The snapshot of the instruction being recorded, taken now: from the slot map as it is, or (section 113C, [`Rec::elided`]) as it
    /// was when the first guard of the step was replaced.
    fn step_snap(&mut self) -> R<u32> {
        // (section 120A: probes `rec.snap` (the step's snapshot) and `rec.take` (building the map and the frames))
        let pt = super::phase::p0();
        let r = self.step_snap0();
        super::phase::p1(48, pt);
        r
    }

    fn step_snap0(&mut self) -> R<u32> {
        let (low, s);
        match self.elided.take() {
            Some((n, depth, top)) => {
                // (a frame popped or the slot map replaced since: the state of that moment is gone)
                if depth > self.cur_depth || self.sm.journal_len().is_none_or(|m| m < n) {
                    return Err(AbortReason::Diverge);
                }
                low = self.frames[depth].low;
                let (land, _) = snap::land_info(&self.lows[low as usize], self.cur_pc);
                let mut frames = std::mem::take(&mut self.frbuf);
                self.frame_recs_into(depth, &mut frames);
                self.sm.journal_swap(n, true);
                s = snap::take(&mut self.b.ir, &self.sm, self.cur_pc, land, &frames, top);
                self.sm.journal_swap(n, false);
                self.frbuf = frames;
            }
            None => {
                low = self.frames[self.cur_depth].low;
                let (land, _) = snap::land_info(&self.lows[low as usize], self.cur_pc);
                let mut frames = std::mem::take(&mut self.frbuf);
                self.frame_recs_into(self.cur_depth, &mut frames);
                let top = self.top_code();
                s = snap::take(&mut self.b.ir, &self.sm, self.cur_pc, land, &frames, top);
                self.frbuf = frames;
            }
        }
        self.meta.push(SnapMeta {
            step: self.path.len() as u32 - 1,
            pc: self.cur_pc,
            uncharged: false,
            low,
        });
        Ok(s)
    }

    /// TR6d: may a guard on `a`, `b` use the entry snapshot? Every operand must be an entry value and no `ASTORE` /
    /// `USTORE` (a possible alias of the operands' loads) may precede the guard on the recorded path.
    fn entry_ok(&self, a: Ref, b: Ref) -> bool {
        // (S1: the entry snapshot is the empty map at the head in the root frame; a side recording that starts inside inlined frames has none)
        self.start_depth == 0
            // (N3a: a value read after a `RETF` is in the caller's frame, not an entry value of the trace)
            && (self.segs.is_empty() || mutants::active("retf_entry_hoist"))
            && (self.first_store.is_none() || mutants::active("entry_guard_past_store"))
            && self.entry_value(a, 0)
            && self.entry_value(b, 0)
    }

    /// Is `r` an entry value (TR6d): a constant, an `SLOAD`, or a load of entry values (the no-store condition is the
    /// caller's)? Index arithmetic of an address counts as part of the load.
    fn entry_value(&self, r: Ref, depth: u32) -> bool {
        if r == NOREF || r < REF_BIAS {
            return true;
        }
        if depth > 8 {
            return false;
        }
        let i = self.b.ir.at(r);
        match i.op {
            TOp::Sload | TOp::Kptr => true,
            TOp::Fload | TOp::Uload | TOp::Aload => self.entry_value(i.a, depth + 1),
            TOp::Uref | TOp::Aref | TOp::Add | TOp::Sub => {
                self.entry_value(i.a, depth + 1) && self.entry_value(i.b, depth + 1)
            }
            _ => false,
        }
    }

    /// P-O: a guard is about to keep its snapshot. Inside an inlined protected call the snapshot is the call's, so the
    /// instructions emitted since the `CALL` must not have changed anything an exit could observe: a side-effecting IR
    /// instruction (a store, an allocation, a call, a library helper) before the guard aborts the recording (`CFunc`: the
    /// call stays a C call). The mutant `pcall_impure_ignored` skips the check.
    fn pcall_guard_check(&mut self, upto: usize) -> R<()> {
        let Some(c) = self.pcall.as_mut() else {
            return Ok(());
        };
        for i in c.scan..upto {
            if !pcall_pure(self.b.ir.ins[i].op) {
                c.impure = true;
            }
        }
        c.scan = c.scan.max(upto);
        if c.impure && !mutants::active("pcall_impure_ignored") {
            return Err(AbortReason::CFunc);
        }
        Ok(())
    }

    /// P-O: the `CallInfo` index (root frame 0) of the frame at depth `d`: each inlined protected call adds the native's frame.
    fn ci_depth(&self, d: usize) -> usize {
        d + self.frames[1..=d]
            .iter()
            .filter(|f| f.pc_shift != 0)
            .count()
    }

    fn kint(&mut self, i: i64) -> Ref {
        // (section 136G: the small integers of guards and offsets by a direct-mapped memo, checked against the constant they name)
        let slot = (i as usize) % KINT_MEMO;
        let (v, r) = self.memo_mut().kint[slot];
        // (MUTANT `kint_memo_value_ignored`: the entry of the slot is taken for any integer; the debug check below catches it)
        if TraceIr::is_const(r)
            && ((v == i && self.b.ir.k.get(usize::from(r) - 1) == Some(&KVal::Int(i)))
                || mutants::active("kint_memo_value_ignored"))
        {
            debug_assert_eq!(r, self.b.ir.kint(i), "kint memo");
            return r;
        }
        let r = self.b.ir.kint(i);
        self.memo_mut().kint[slot] = (i, r);
        r
    }

    #[track_caller]
    fn nyi(&self) -> AbortReason {
        // (H8: the source line of the refusal reaches the head table as `record.rs:<line>`)
        super::diag::set_src(std::panic::Location::caller().line());
        AbortReason::Nyi(self.cur_op)
    }

    /// Reads register `slot`: its current ref, or an `SLOAD` with typecheck at the first read.
    fn rd(&mut self, vm: &Vm<'_>, local: usize) -> R<(Ref, Ty)> {
        let f = &self.frames[self.cur_depth];
        if local >= f.nslots || f.base_off + local >= self.sm.len() {
            return Err(AbortReason::Diverge);
        }
        let slot = f.base_off + local;
        self.rd_slot(vm, slot)
    }

    /// Reads root-relative slot `slot` (any frame; P-E: the hidden arguments of a vararg frame lie below its base).
    fn rd_slot(&mut self, vm: &Vm<'_>, slot: usize) -> R<(Ref, Ty)> {
        if slot >= self.sm.len() {
            return Err(AbortReason::Diverge);
        }
        self.sm.read_at(slot, self.path.len() as i32 - 1);
        let c = self.sm.cur[slot];
        if c != NOREF && !self.dok && self.dk.contains_key(&c) {
            // section 108.1: a reader that needs the subtype: the kind is guarded here and the slot holds the typed value from now on
            let v = vm.root_slot(slot);
            let (r, t) = self.dres(c, &v)?;
            self.def_abs(slot, r);
            return Ok((r, t));
        }
        if c != NOREF {
            let t = self.b.ir.ty_of(c);
            if matches!(t, Ty::ShrStr | Ty::LngStr) && TraceIr::is_ins(c) {
                // N5: the variant of this string may steer a recording decision
                self.b.ir.ins[usize::from(c - REF_BIAS)].flags |= F_OBS;
            }
            return Ok((c, t));
        }
        let v = vm.root_slot(slot);
        let ty = ty_of_value(&v).ok_or_else(|| self.nyi())?;
        self.touch(&v)?;
        // Parent exit snapshot constant / KPTR propagation (after BUDGET, plus pre-BUDGET virtual-frame Lcf closures).
        let allow_side_const = self.budget_at != NOREF || ty == Ty::Lcf;
        if allow_side_const {
            if let Some((cty, bits)) = self.side_const.get(slot).copied().flatten() {
                let bits_ok = cty == ty
                    && (matches!(ty, Ty::Nil | Ty::False | Ty::True)
                        || payload_bits(&v, ty) == bits);
                if bits_ok {
                    let r = match ty {
                        Ty::Int => self.kint(bits as i64),
                        Ty::Num => self.b.ir.knum(f64::from_bits(bits)),
                        Ty::Nil | Ty::False | Ty::True => self.b.ir.konst(KVal::Pri(ty)),
                        Ty::Lfn => self.b.ir.konst(KVal::Ptr(bits, PtrKind::Builtin)),
                        Ty::Lcf => {
                            let a = self.b.ir.konst(KVal::Ptr(bits, PtrKind::LClosure));
                            let r = self.b.emit(TOp::Kptr, Ty::Lcf, a, NOREF, 0)?;
                            let ca = bits as usize;
                            self.uvk_known.push((r, ca));
                            if !self.uvk_cl.contains(&ca) {
                                self.uvk_cl.push(ca);
                            }
                            r
                        }
                        Ty::Tab => {
                            let a = self.b.ir.konst(KVal::Ptr(bits, PtrKind::Raw));
                            self.b.emit(TOp::Kptr, Ty::Tab, a, NOREF, 0)?
                        }
                        Ty::ShrStr => {
                            let a = self.b.ir.konst(KVal::Ptr(bits, PtrKind::Raw));
                            self.b.emit(TOp::Kptr, Ty::ShrStr, a, NOREF, 0)?
                        }
                        _ => NOREF,
                    };
                    if r != NOREF {
                        self.sm.loaded(slot, r, ty);
                        return Ok((r, ty));
                    }
                }
            }
        }
        if self.budget_at != NOREF {
            if let Some(gid) = self.side_group.get(slot).copied().flatten() {
                if let Some(r) = self.side_group_ref[usize::from(gid)] {
                    if self.b.ir.ty_of(r) == ty {
                        self.sm.loaded(slot, r, ty);
                        return Ok((r, ty));
                    }
                }
            }
        }
        // F2a: the parent's exit stub stored this slot with exactly this type: no check (an unchecked `SLOAD`, like the
        // closure slot's)
        let known = self.known.get(slot).copied().flatten() == Some(ty)
            || (mutants::active("side_known_all") && self.cfg.side.is_some());
        let r = if known {
            self.b.emit_raw(Ins {
                op: TOp::Sload,
                t: ty,
                flags: 0,
                a: slot as Ref,
                b: 0,
                prev: NOREF,
                aux: 0,
            })?
        } else {
            self.guard(TOp::Sload, ty, slot as Ref, NOREF, 1)?
        };
        if self.budget_at == NOREF && ty == Ty::Lcf {
            if let Some((Ty::Lcf, bits)) = self.side_const.get(slot).copied().flatten() {
                if payload_bits(&v, ty) == bits {
                    let ca = bits as usize;
                    self.uvk_known.push((r, ca));
                    if !self.uvk_cl.contains(&ca) {
                        self.uvk_cl.push(ca);
                    }
                }
            }
        } else if self.budget_at != NOREF {
            if let Some(gid) = self.side_group.get(slot).copied().flatten() {
                if self.side_group_ref[usize::from(gid)].is_none() {
                    self.side_group_ref[usize::from(gid)] = Some(r);
                }
            }
        }
        if ty == Ty::Tab && !self.side_mem.is_empty() {
            if let Ok(sl) = u16::try_from(slot) {
                let st = super::exit::SideTab::Slot(sl);
                if !self.side_tab_map.contains(&(r, st)) {
                    self.side_tab_map.push((r, st));
                }
            }
        }
        self.sm.loaded(slot, r, ty);
        Ok((r, ty))
    }

    fn side_update_hdr(&mut self) {
        if !self.side_hdr_valid && !self.side_hval_valid {
            return;
        }
        let n = self.b.ir.ins.len();
        if self.side_hdr_scan > n {
            self.side_hdr_scan = 0;
            self.side_hdr_valid = !self.side_mem.is_empty();
            self.side_hval_valid =
                !self.side_mem.mt_lcf.is_empty() || self.side_mem.has_field_tab();
        }
        for ins in &self.b.ir.ins[self.side_hdr_scan..n] {
            let tnew_local = matches!(ins.op, TOp::Tnew)
                || ((matches!(ins.op, TOp::Newref | TOp::Tset | TOp::Tlen)
                    || (ins.op == TOp::Lib && ins.aux & 0xFF == super::ir::lib::SETMT))
                    && TraceIr::is_ins(ins.a)
                    && self.b.ir.at(ins.a).op == TOp::Tnew);
            if !tnew_local && !super::opt_mem::header_safe_ins(ins, self.cfg.rfwd_hdrlib) {
                self.side_hdr_valid = false;
                self.side_hval_valid = false;
                break;
            }
            if ins.op == TOp::Hstore {
                self.side_hval_valid = false;
            }
        }
        self.side_hdr_scan = n;
    }

    fn side_update_astores(&mut self) {
        if self.side_mem.astores.is_empty() {
            return;
        }
        let n = self.b.ir.ins.len();
        if self.side_astore_scan > n {
            self.side_astore_scan = 0;
        }
        for ins in &self.b.ir.ins[self.side_astore_scan..n] {
            if !super::opt_mem::header_safe(ins.op) || ins.op == TOp::Astore {
                self.side_mem.astores.clear();
                break;
            }
        }
        self.side_astore_scan = n;
    }

    fn side_kptr_tab(&self, t: Ref) -> Option<u64> {
        if !TraceIr::is_ins(t) {
            return None;
        }
        let ins = self.b.ir.at(t);
        if ins.op == TOp::Kptr && ins.t == Ty::Tab {
            if let KVal::Ptr(addr, PtrKind::Raw) = self.b.ir.kval(ins.a) {
                return Some(addr);
            }
        }
        None
    }

    fn side_field_matches(&self, t: Ref, parent: u16, key_ptr: u64) -> bool {
        if !self.side_hval_valid || !TraceIr::is_ins(t) {
            return false;
        }
        let h = self.b.ir.at(t);
        if h.op != TOp::Hload || h.t != Ty::Tab || !TraceIr::is_ins(h.a) {
            return false;
        }
        let hk = self.b.ir.at(h.a);
        if hk.op != TOp::Hrefk || !TraceIr::is_const(hk.b) || !TraceIr::is_ins(hk.a) {
            return false;
        }
        let KVal::Ptr(kp, PtrKind::Raw) = self.b.ir.kval(hk.b) else {
            return false;
        };
        if kp != key_ptr {
            return false;
        }
        let fl = self.b.ir.at(hk.a);
        if fl.op != TOp::Fload || fl.b != super::ir::Field::Node as Ref {
            return false;
        }
        self.side_tab_map
            .iter()
            .any(|&(r, s)| r == fl.a && s == super::exit::SideTab::Slot(parent))
    }

    fn side_tab_matches(&self, t: Ref, st: super::exit::SideTab) -> bool {
        match st {
            super::exit::SideTab::Kptr(addr) => self.side_kptr_tab(t) == Some(addr),
            super::exit::SideTab::Slot(_) => {
                self.side_tab_map.iter().any(|&(r, s)| r == t && s == st)
            }
            super::exit::SideTab::Field { parent, key_ptr } => {
                self.side_field_matches(t, parent, key_ptr)
            }
        }
    }

    fn side_has_nomt(&mut self, t: Ref) -> bool {
        if self.side_mem.nomt.is_empty() {
            return false;
        }
        self.side_update_hdr();
        self.side_hdr_valid
            && self
                .side_mem
                .nomt
                .iter()
                .any(|&st| self.side_tab_matches(t, st))
    }

    fn side_asize_covers(&mut self, t: Ref, idx0: u32) -> bool {
        if self.side_mem.asize.is_empty() {
            return false;
        }
        self.side_update_hdr();
        self.side_hdr_valid
            && self
                .side_mem
                .asize
                .iter()
                .any(|&(st, max_i)| idx0 <= max_i && self.side_tab_matches(t, st))
    }

    fn side_has_lsizenode(&mut self, t: Ref, ls: u8) -> bool {
        if self.side_mem.lsizenode.is_empty() {
            return false;
        }
        self.side_update_hdr();
        self.side_hdr_valid
            && self
                .side_mem
                .lsizenode
                .iter()
                .any(|&(st, s)| s == ls && self.side_tab_matches(t, st))
    }

    fn side_has_hrefk(&mut self, t: Ref, kptr: u64, nidx: u32) -> bool {
        if self.side_mem.hrefk.is_empty() {
            return false;
        }
        self.side_update_hdr();
        self.side_hdr_valid
            && self
                .side_mem
                .hrefk
                .iter()
                .any(|&(st, kp, ni)| kp == kptr && ni == nidx && self.side_tab_matches(t, st))
    }

    fn side_mt_lcf(&mut self, t: Ref, mt_key_ptr: u64, key_ptr: u64) -> Option<u64> {
        if self.side_mem.mt_lcf.is_empty() {
            return None;
        }
        self.side_update_hdr();
        if !self.side_hval_valid {
            return None;
        }
        self.side_mem
            .mt_lcf
            .iter()
            .find(|&&(st, mk, kp, _)| {
                mk == mt_key_ptr && kp == key_ptr && self.side_tab_matches(t, st)
            })
            .map(|&(_, _, _, lcf)| lcf)
    }

    fn side_astore_const(&mut self, t: Ref, idx0: u32, ev: &Value) -> Option<Ref> {
        if self.side_mem.astores.is_empty() {
            return None;
        }
        self.side_update_astores();
        let tptr = self.side_kptr_tab(t)?;
        let &(_, _, ty, bits) = self
            .side_mem
            .astores
            .iter()
            .find(|&&(p, i, _, _)| p == tptr && i == idx0)?;
        let rty = ty_of_value(ev)?;
        if rty != ty {
            return None;
        }
        if !matches!(ty, Ty::Nil | Ty::False | Ty::True) && payload_bits(ev, ty) != bits {
            return None;
        }
        match ty {
            Ty::Int => Some(self.kint(bits as i64)),
            Ty::Num => Some(self.b.ir.knum(f64::from_bits(bits))),
            Ty::Nil | Ty::False | Ty::True => Some(self.b.ir.konst(KVal::Pri(ty))),
            _ => None,
        }
    }

    /// Section 108.1 (`numwiden`): the typed value of the dynamic number `r` (a no-op for any other ref): its kind is guarded to the subtype of the
    /// recorded value `v` (the guard's snapshot is the state before the current instruction, which restores the dynamic number by its kind),
    /// an integer is the exact conversion of the float.
    fn dres(&mut self, r: Ref, v: &Value) -> R<(Ref, Ty)> {
        let Some(&(k, _)) = self.dk.get(&r) else {
            return Ok((r, self.b.ir.ty_of(r)));
        };
        if ty_of_value(v) == Some(Ty::Int) {
            // (MUTANT `numw_res_kind_skip`: the kind is not guarded)
            if !mutants::active("numw_res_kind_skip") {
                let one = self.kint(1);
                self.guard(TOp::Eq, Ty::I64, k, one, 0)?;
            }
            let i = self.guard(TOp::F2iExact, Ty::Int, r, NOREF, 0)?;
            Ok((i, Ty::Int))
        } else {
            if !mutants::active("numw_res_kind_skip") {
                let z = self.kint(0);
                self.guard(TOp::Eq, Ty::I64, k, z, 0)?;
            }
            Ok((r, Ty::Num))
        }
    }

    /// Section 108.1 (`numwiden`): is the number field `key` of `tbl`, read by the current instruction, loaded widened? Bit 0: always; bit 1: in a
    /// prototype a number-subtype exit marked; bit 2: a field this recording stored a dynamic number into.
    fn dwiden(&self, vm: &Vm<'_>, tbl: TableRef, key: StrRef) -> bool {
        let w = self.cfg.numwiden;
        w & 1 != 0
            || (w & 2 != 0
                && self.cfg.numsites.as_ref().is_some_and(|s| {
                    // (bit 3: the instruction's address, `Proto.code + 4 pc`, instead of the prototype)
                    let key = if w & 8 != 0 {
                        vm.code.as_ptr() as u64 + 4 * u64::from(self.cur_pc)
                    } else {
                        vm.code.as_ptr() as u64
                    };
                    s.borrow().contains(&key)
                }))
            || (w & 4 != 0
                && !self.dfield.is_empty()
                && self
                    .dfield
                    .contains(&(tbl.as_ptr() as usize, key.as_ptr() as u64)))
    }

    /// Section 108.1: the widened load of the node `hr`: a guarded `HLOAD` that accepts an integer (`|i| < 2^24`, converted) or a float, and the kind
    /// load (1 for an integer tag) right behind it.
    fn dload(&mut self, hr: Ref) -> R<Ref> {
        let f = self.guard(TOp::Hload, Ty::Num, hr, NOREF, 1 | HLOAD_WIDEN)?;
        let k = self
            .b
            .emit(TOp::Hload, Ty::Int, hr, NOREF, guard_aux(0, HLOAD_KIND))?;
        NUMW_LOADS.with(|c| c.set(c.get() + 1));
        self.dmark(f, k, NUMW_SEED_LOG)
    }

    /// Section 108.1: the kind ref of operand `r` of an arithmetic over dynamic numbers and the `log2` bound of its magnitude as an integer: a
    /// dynamic number, or an integer constant (kind 1); `None` for anything else.
    fn dkind(&mut self, r: Ref) -> Option<(Ref, u8)> {
        if let Some(&kb) = self.dk.get(&r) {
            return Some(kb);
        }
        if TraceIr::is_const(r) {
            if let KVal::Int(c) = self.b.ir.kval(r) {
                let m = c.unsigned_abs();
                if m < (1u64 << 52) {
                    let one = self.kint(1);
                    return Some((one, (64 - m.leading_zeros()) as u8));
                }
            }
        }
        None
    }

    /// Section 108.1: marks `f` (a float instruction) as a dynamic number of kind `k` and integer bound `2^bound`. Above `2^52` the value gets
    /// the exactness guard `|f| < 2^53` (its snapshot: the state before the current instruction) and the bound becomes 53.
    fn dmark(&mut self, f: Ref, k: Ref, bound: u8) -> R<Ref> {
        if !TraceIr::is_ins(f) {
            return Err(self.nyi());
        }
        let mut bound = bound;
        if bound > 52 {
            {
                let mut a = self.ins(TOp::Fabs, Ty::Num, f, NOREF)?;
                let one = self.kint(1);
                if k != one {
                    // section 108.1: only an integer kind needs the bound: `|f| * kind` (a float kind gives 0, an infinity / NaN gives NaN: exits)
                    let kf = self.ins(TOp::ConvNumInt, Ty::Num, k, NOREF)?;
                    a = self.ins(TOp::Fmul, Ty::Num, a, kf)?;
                }
                let lim = self.b.ir.knum(TWO53 as f64);
                // `(|f| < 2^53) == true` (a NaN fails)
                self.guard(TOp::Fcmp, Ty::Num, a, lim, 2 | 1 << 4)?;
            }
            bound = 53;
        }
        self.b.ir.ins[usize::from(f - REF_BIAS)].flags |= F_DYN;
        self.dk.insert(f, (k, bound));
        Ok(f)
    }

    /// Section 108.1: are `x` and `y` widened loads of the same node with no store between them (the same value: `v.x * v.x` of `V:dot(v, v)`, whose two
    /// `GETFIELD`s load the field twice)?
    fn dsame(&self, x: Ref, y: Ref) -> bool {
        if !TraceIr::is_ins(x) || !TraceIr::is_ins(y) {
            return false;
        }
        let ir = &self.b.ir;
        let (ix, iy) = (ir.at(x), ir.at(y));
        let wide = |i: &Ins| i.op == TOp::Hload && aux_bits(i.aux) & HLOAD_WIDEN != 0;
        if !wide(ix) || !wide(iy) {
            return false;
        }
        let same_node = ix.a == iy.a
            || (TraceIr::is_ins(ix.a)
                && TraceIr::is_ins(iy.a)
                && ir.at(ix.a).op == TOp::Hrefk
                && ir.at(iy.a).op == TOp::Hrefk
                && ir.at(ix.a).a == ir.at(iy.a).a
                && ir.at(ix.a).b == ir.at(iy.a).b);
        let (lo, hi) = (
            usize::from(x.min(y) - REF_BIAS),
            usize::from(x.max(y) - REF_BIAS),
        );
        same_node
            && ir.ins[lo..hi].iter().all(|i| {
                !matches!(
                    i.op,
                    TOp::Hstore
                        | TOp::Astore
                        | TOp::Ustore
                        | TOp::Tset
                        | TOp::Newref
                        | TOp::Calln
                        | TOp::Lib
                        | TOp::Tnew
                )
            })
    }

    /// Section 108.1: `r` with an integer `-0.0` made `+0.0` when it is a dynamic number that may hold one ([`Rec::dnz`]); `r` itself otherwise.
    fn dnz_norm(&mut self, r: Ref) -> R<Ref> {
        if !self.dnz.contains(&r) || mutants::active("numw_nz_kept") {
            return Ok(r);
        }
        let (k, l) = self.dk[&r];
        let f = self.dnorm0(r, k)?;
        let f = self.dmark(f, k, l)?;
        self.dnz.remove(&f);
        Ok(f)
    }

    /// Section 108.1: `f + (k ? +0.0 : -0.0)`: an integer kind never holds `-0.0` (Lua's integer zero converts to `+0.0`), a float keeps its sign.
    fn dnorm0(&mut self, f: Ref, k: Ref) -> R<Ref> {
        if mutants::active("numw_negzero_kept") {
            return Ok(f);
        }
        let kf = self.ins(TOp::ConvNumInt, Ty::Num, k, NOREF)?;
        let one = self.b.ir.knum(1.0);
        let zero = self.b.ir.knum(0.0);
        let m1 = self.ins(TOp::Fsub, Ty::Num, kf, one)?;
        let z = self.ins(TOp::Fmul, Ty::Num, m1, zero)?;
        self.ins(TOp::Fadd, Ty::Num, f, z)
    }

    /// Section 108.1: settles every dynamic number of the slot map (a loop or link end: the stack and the next iteration see typed values): the kind
    /// is guarded to the recorded subtype under a snapshot of the state before `at` (pre-count label), and the slot holds the typed value.
    fn dsettle(&mut self, vm: &Vm<'_>, at: u32) -> R<()> {
        if self.dk.is_empty() {
            return Ok(());
        }
        let mut slots: Vec<usize> = (0..self.sm.len())
            .filter(|&s| self.sm.cur[s] != NOREF && self.dk.contains_key(&self.sm.cur[s]))
            .collect();
        {
            // section 108.1: the slots above the current frame (dead registers of returned callees) and the dead temporaries of the frame at `at`
            // (the F4 liveness: not an active local, nothing reads them before a write) need no value: nil instead of a kind guard (which would
            // exit whenever a dead value's subtype differs)
            let (base, n) = (
                self.frames[self.cur_depth].base_off,
                self.frames[self.cur_depth].nslots,
            );
            let dead = super::cache::prune_cached(&vm.cl.proto(), false, self.cfg.opencall)
                .and_then(|pi| pi.dead.get(at as usize).copied());
            let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
            let mut keep = Vec::with_capacity(slots.len());
            for s in slots {
                let dead_here = s >= base + n
                    || (s >= base
                        && dead
                            .as_ref()
                            .is_some_and(|d| crate::live::has(d, (s - base) as u32)));
                if dead_here {
                    self.def_abs(s, nil);
                    NUMW_DEAD.with(|c| c.set(c.get() + 1));
                } else {
                    keep.push(s);
                }
            }
            slots = keep;
        }
        if slots.is_empty() {
            return Ok(());
        }
        if self.b.ir.snaps.len() >= MAX_SNAPS - 2 {
            super::diag::set_limit("snaps");
            return Err(AbortReason::TooLong);
        }
        let low = self.frames[self.cur_depth].low;
        let frames = self.frame_recs();
        let s = snap::take(&mut self.b.ir, &self.sm, at, Land::Pre, &frames, 0);
        self.meta.push(SnapMeta {
            step: self.path.len() as u32,
            pc: at,
            uncharged: false,
            low,
        });
        let (saved_snap, saved_pc) = (self.cur_snap, self.cur_pc);
        self.cur_snap = Some(s);
        self.cur_pc = at;
        for slot in slots {
            let c = self.sm.cur[slot];
            let v = vm.root_slot(slot);
            let (r, _) = self.dres(c, &v)?;
            self.def_abs(slot, r);
        }
        self.cur_snap = saved_snap;
        self.cur_pc = saved_pc;
        Ok(())
    }

    /// Section 108.1: inserts the kind entry ([`SNAP_NKIND`]) behind every snapshot entry of a dynamic number (the end of the recording, after every
    /// snapshot rule that drops entries).
    fn dsnap_kinds(&mut self) {
        if self.dk.is_empty() || mutants::active("numw_snap_kind_skip") {
            return;
        }
        let ir = &mut self.b.ir;
        let mut new_map: Vec<SnapEntry> = Vec::with_capacity(ir.snapmap.len() + 8);
        for sn in ir.snaps.iter_mut() {
            let (start, len) = sn.map;
            let at = new_map.len() as u32;
            for e in &ir.snapmap[start as usize..start as usize + usize::from(len)] {
                new_map.push(*e);
                if let Some(&(k, _)) = self.dk.get(&e.r) {
                    new_map.push(SnapEntry {
                        slot: SNAP_PSEUDO,
                        r: k,
                        flags: SNAP_NKIND,
                    });
                }
            }
            sn.map = (at, (new_map.len() as u32 - at) as u16);
        }
        ir.snapmap = new_map;
    }

    /// Defines register `local` of the current frame as `r`.
    fn def(&mut self, local: usize, r: Ref) {
        let slot = self.frames[self.cur_depth].base_off + local;
        self.def_abs(slot, r);
    }

    /// Section 167Z (`libnopush`): the value the model keeps in the slot `slot` that a native pushed its result `r` on, above its arguments. With a fixed number of
    /// wanted results and the slot at or above the end of the moved results it is stale stack (nothing reads it before a write; [`Rec::lib_tail`] marks the slice
    /// stale for the lockstep): the entry names the nil constant, so no register, no loop PHI and no spill holds `r` for the exits' sake, and an exit writes a
    /// nil (never a stale pointer a collector step could find: the slot may lie below `ci->top`).
    fn pushed_copy(&mut self, func_rel: usize, slot: usize, wanted: i32, r: Ref) -> Ref {
        if self.cfg.libnopush && wanted >= 0 && slot >= func_rel + wanted as usize {
            self.b.ir.nopush.push(slot as u16);
            self.b.ir.konst(KVal::Pri(Ty::Nil))
        } else {
            r
        }
    }

    /// Defines the root-relative slot `slot` as `r`.
    fn def_abs(&mut self, slot: usize, r: Ref) {
        self.sm.grow(slot + 1);
        self.sm.def(slot, r);
        if !self.modk_slots.is_empty() && self.modk_slots.iter().any(|&(s, l)| s == slot && l != r)
        {
            self.modk_var = true;
        }
        if !self.stale.is_empty() {
            self.stale.remove(&slot);
        }
    }

    /// A constant operand `K[idx]`.
    fn kconst(&mut self, vm: &Vm<'_>, idx: usize) -> R<(Ref, Ty, Value)> {
        let v = *vm.k.get(idx).ok_or(AbortReason::Diverge)?;
        let ty = ty_of_value(&v).ok_or_else(|| self.nyi())?;
        let r = match ty {
            Ty::Int => self.kint(v.as_int().unwrap_or(0)),
            Ty::Num => self.b.ir.knum(v.as_float().unwrap_or(0.0)),
            Ty::Nil | Ty::False | Ty::True => self.b.ir.konst(KVal::Pri(ty)),
            Ty::ShrStr | Ty::LngStr => {
                let key = (self.frames[self.cur_depth].proto, idx);
                if let Some(&r) = self.kstr.get(&key) {
                    r
                } else {
                    let a = self
                        .b
                        .ir
                        .konst(KVal::Ptr(payload_bits(&v, ty), PtrKind::Raw));
                    let r = self.b.emit_raw(Ins {
                        op: TOp::Kptr,
                        t: ty,
                        flags: 0,
                        a,
                        b: NOREF,
                        prev: NOREF,
                        aux: 0,
                    })?;
                    self.kstr.insert(key, r);
                    r
                }
            }
            _ => return Err(self.nyi()),
        };
        Ok((r, ty, v))
    }

    fn imm(&mut self, v: i64) -> (Ref, Ty, Value) {
        (self.kint(v), Ty::Int, Value::int(v))
    }

    fn num_of(&mut self, r: Ref, t: Ty) -> R<Ref> {
        if t == Ty::Num {
            Ok(r)
        } else {
            self.ins(TOp::ConvNumInt, Ty::Num, r, NOREF)
        }
    }

    /// An integer operand of a bitwise operation: integers pass, floats must hold an exact integer (`F2I_EXACT`).
    fn int_of(&mut self, r: Ref, t: Ty, v: &Value) -> R<Ref> {
        if t == Ty::Int {
            return Ok(r);
        }
        let f = v.as_float().ok_or(AbortReason::Metamethod)?;
        if float_to_int(f, F2I::Eq).is_none() {
            return Err(AbortReason::Metamethod); // "number has no integer representation": an error
        }
        self.guard(TOp::F2iExact, Ty::Int, r, NOREF, 0)
    }

    fn non_number(&self, tx: Ty, ty: Ty) -> AbortReason {
        if matches!(tx, Ty::ShrStr | Ty::LngStr) || matches!(ty, Ty::ShrStr | Ty::LngStr) {
            AbortReason::Coerce
        } else {
            AbortReason::Metamethod
        }
    }

    fn arith(&mut self, w: Ar, x: (Ref, Ty), y: (Ref, Ty), vx: &Value, vy: &Value) -> R<(Ref, Ty)> {
        let (a, ta) = x;
        let (b, tb) = y;
        let num = |t: Ty| matches!(t, Ty::Int | Ty::Num);
        if !num(ta) || !num(tb) {
            return Err(self.non_number(ta, tb));
        }
        use Ar::*;
        // section 108.1: an integer operand beyond 2^53 (or an integer constant beyond 2^52) cannot meet a dynamic number in floats: the dynamic
        // operand is settled to its recorded subtype first (Lua's typed arithmetic)
        let big = |t: Ty, r: Ref, v: &Value| {
            t == Ty::Int
                && v.as_int().is_none_or(|i| {
                    i.unsigned_abs()
                        > if TraceIr::is_const(r) {
                            1u64 << 52
                        } else {
                            TWO53 as u64
                        }
                })
        };
        // (and an integer result that leaves the exact range on the recorded values: the exactness guard would fail right here)
        let inexact = || match (vx.as_int(), vy.as_int()) {
            (Some(i), Some(j)) => match w {
                Add => i.checked_add(j),
                Sub => i.checked_sub(j),
                Mul => i.checked_mul(j),
                _ => Some(0),
            }
            .is_none_or(|r| r.unsigned_abs() >= TWO53 as u64),
            _ => false,
        };
        let settle = !self.dk.is_empty()
            && (self.dk.contains_key(&a) || self.dk.contains_key(&b))
            && (big(ta, a, vx) || big(tb, b, vy) || inexact())
            && !mutants::active("numw_big_int_mixed");
        let (x, y) = if settle {
            (self.dres(a, vx)?, self.dres(b, vy)?)
        } else {
            (x, y)
        };
        let ((a, ta), (b, tb)) = (x, y);
        if matches!(w, Add | Sub | Mul)
            && !settle
            && !self.dk.is_empty()
            && (self.dk.contains_key(&a) || self.dk.contains_key(&b))
        {
            if let Some(r) = self.darith(w, x, y)? {
                return Ok((r, Ty::Num));
            }
        }
        // section 108.1: a dynamic number in a float operation (a float operand, `/`, `^`): an integer `-0.0` is `+0.0`
        let (a, b) = if self.dnz.is_empty() {
            (a, b)
        } else {
            (self.dnz_norm(a)?, self.dnz_norm(b)?)
        };
        match w {
            Band | Bor | Bxor | Shl | Shr => {
                let ai = self.int_of(a, ta, vx)?;
                let bi = self.int_of(b, tb, vy)?;
                let op = match w {
                    Band => TOp::Band,
                    Bor => TOp::Bor,
                    Bxor => TOp::Bxor,
                    Shl => TOp::Shl,
                    _ => TOp::Shr,
                };
                Ok((self.ins(op, Ty::Int, ai, bi)?, Ty::Int))
            }
            Add | Sub | Mul if ta == Ty::Int && tb == Ty::Int => {
                let op = match w {
                    Add => TOp::Add,
                    Sub => TOp::Sub,
                    _ => TOp::Mul,
                };
                Ok((self.ins(op, Ty::Int, a, b)?, Ty::Int))
            }
            Idiv | Mod if ta == Ty::Int && tb == Ty::Int => {
                if vy.as_int() == Some(0) {
                    return Err(AbortReason::Metamethod); // "attempt to perform 'n//0'": an error
                }
                let op = if w == Idiv { TOp::Idiv } else { TOp::Mod };
                // Section 171AF (`modk` bit 0): a divisor that is a local (loop invariant in the loops this is for) holding a power of two or a
                // magic-able constant is guarded `== c` (peeled out of the loop) and the operation uses the constant: no `idiv`, no zero / -1 tests
                let mut b = b;
                let site = self.cur_code + 4 * u64::from(self.cur_pc);
                if self.cfg.modk & 1 != 0
                    && self.modk_ok
                    && !MODK_SITES.with(|n| n.borrow().get(&site) == Some(&true))
                    && TraceIr::is_ins(b)
                    && self.b.ir.at(b).op == TOp::Sload
                {
                    if let Some(c) = vy.as_int() {
                        let pow2 = c > 1 && (c as u64).is_power_of_two() && c <= (1 << 31);
                        if pow2 || super::asm::magic_u63(c).is_some() {
                            let kc = self.kint(c);
                            // section 173AH: remember the slot: a write to it by the path (a loop index) makes the guard fail at every iteration
                            if let Some(sl) = self.sm.sload.iter().position(|&r| r == b) {
                                self.modk_slots.push((sl, b));
                            }
                            // (MUTANT `modk_guard_off`: no guard that the divisor still holds the constant)
                            if !mutants::active("modk_guard_off") {
                                self.guard(TOp::Eq, Ty::I64, b, kc, 0)?;
                            }
                            MODK_SITES.with(|n| {
                                n.borrow_mut().entry(site).or_insert(false);
                            });
                            b = kc;
                        }
                    }
                }
                Ok((self.guard(op, Ty::Int, a, b, 0)?, Ty::Int))
            }
            _ => {
                let af = self.num_of(a, ta)?;
                let bf = self.num_of(b, tb)?;
                // F1: `luai_numpow` is `b == 2 ? a * a : pow(a, b)`: a constant exponent 2 gives the product
                let sq = self.cfg.f1pow
                    && TraceIr::is_const(b)
                    && match self.b.ir.kval(b) {
                        KVal::Int(k) => k == 2 || mutants::active("f1_pow_any"),
                        KVal::Num(k) => k == 2.0f64.to_bits() || mutants::active("f1_pow_any"),
                        _ => false,
                    };
                let r = match w {
                    Add => self.ins(TOp::Fadd, Ty::Num, af, bf)?,
                    Sub => self.ins(TOp::Fsub, Ty::Num, af, bf)?,
                    Mul => self.ins(TOp::Fmul, Ty::Num, af, bf)?,
                    Div => self.ins(TOp::Fdiv, Ty::Num, af, bf)?,
                    // F1: `luai_numpow` is `b == 2 ? a * a : pow(a, b)`: a constant exponent 2 is the product
                    Pow if sq => self.ins(TOp::Fmul, Ty::Num, af, af)?,
                    Pow => self
                        .b
                        .emit(TOp::Calln, Ty::Num, af, bf, interp::CALLN_POW)?,
                    Idiv => {
                        let q = self.ins(TOp::Fdiv, Ty::Num, af, bf)?;
                        if self.cfg.f1floor {
                            self.ins(TOp::Ffloor, Ty::Num, q, NOREF)?
                        } else {
                            self.b
                                .emit(TOp::Calln, Ty::Num, q, NOREF, interp::CALLN_FLOOR)?
                        }
                    }
                    Mod => match self.fmod_pow2(af, bf, vx)? {
                        Some(r) => r,
                        None => self
                            .b
                            .emit(TOp::Calln, Ty::Num, af, bf, interp::CALLN_FMOD)?,
                    },
                    _ => unreachable!(),
                };
                Ok((r, Ty::Num))
            }
        }
    }

    /// Section 171AF (`modk` bit 1): the float `a % c` (`fmod_lua`) for a constant `c = 2^k`, `0 <= k <= 30`, without the `fmod` call. With `q = floor(a * 2^-k)`
    /// the floor-mod is `a - q * c`; the pieces are exact (scaling by a power of two, `q * c` and the difference of two doubles whose exact result is representable)
    /// except for a subnormal `a` whose scaled value rounds to zero. The sign of a zero result is the sign of `a` (`fmod`): `r = (a * 0) - (q * c - a)` (the
    /// difference `q * c - a` is `+0` or `-(a mod c)`, so `r` is `a mod c` and for a zero the sign of `a * 0`). The guard `r >= 0` exits on the cases the formula
    /// does not cover (a NaN or infinite `a`, and the subnormal `a < 0` where `q` is wrong: the interpreter computes those).
    fn fmod_pow2(&mut self, a: Ref, c: Ref, xv: &Value) -> R<Option<Ref>> {
        if self.cfg.modk & 2 == 0 || !self.cfg.f1floor || !TraceIr::is_const(c) {
            return Ok(None);
        }
        let KVal::Num(bits) = self.b.ir.kval(c) else {
            return Ok(None);
        };
        let cv = f64::from_bits(bits);
        // (MUTANT `modk_fmod_any_c`: any positive constant)
        let pow2 = (1.0..=1073741824.0).contains(&cv) && cv.to_bits() & ((1u64 << 52) - 1) == 0;
        if !pow2 && !(mutants::active("modk_fmod_any_c") && cv > 0.0) {
            return Ok(None); // not a power of two in [1, 2^30]
        }
        // the recorded value must pass the guard (else the recording would diverge from its own trace): the same operations on the recorded `a`
        let x = match (xv.as_float(), xv.as_int()) {
            (Some(f), _) => f,
            (None, Some(i)) => i as f64,
            _ => return Ok(None),
        };
        let r = 0.0 * x - ((x * (1.0 / cv)).floor() * cv - x);
        if r.is_nan() || r < 0.0 {
            return Ok(None);
        }
        let inv = self.b.ir.knum(1.0 / cv);
        let zero = self.b.ir.knum(0.0);
        let q0 = self.ins(TOp::Fmul, Ty::Num, a, inv)?;
        let q = self.ins(TOp::Ffloor, Ty::Num, q0, NOREF)?;
        let g = self.ins(TOp::Fmul, Ty::Num, q, c)?;
        let n = self.ins(TOp::Fsub, Ty::Num, g, a)?;
        let z = self.ins(TOp::Fmul, Ty::Num, a, zero)?;
        // (MUTANT `modk_fmod_nosign`: the zero result is always `+0`)
        let r = if mutants::active("modk_fmod_nosign") {
            self.ins(TOp::Fsub, Ty::Num, a, g)?
        } else {
            self.ins(TOp::Fsub, Ty::Num, z, n)?
        };
        // `r >= 0` (false for a NaN): Ge = 5, observed true (MUTANT `modk_fmod_noguard`)
        if !mutants::active("modk_fmod_noguard") {
            self.guard(TOp::Fcmp, Ty::I64, r, zero, 5 | 1 << 4)?;
        }
        Ok(Some(r))
    }

    /// Section 108.1: `+`, `-`, `*` with a dynamic-number operand and no float operand: the float operation with the kind `ka & kb` (Lua's integer
    /// operation when both are integers, the float one otherwise; exact while the integer bound stays below `2^53`). An integer operand that is no
    /// small constant is range-guarded (`|i| <= 2^53`). `None`: a float operand makes the result a plain float (the caller's float path).
    fn darith(&mut self, w: Ar, x: (Ref, Ty), y: (Ref, Ty)) -> R<Option<Ref>> {
        let mut kinds = [(NOREF, 0u8); 2];
        for (j, &(r, t)) in [x, y].iter().enumerate() {
            kinds[j] = match self.dkind(r) {
                Some(kb) => kb,
                None if t == Ty::Int && !TraceIr::is_const(r) => {
                    let hi = self.kint(TWO53);
                    let lo = self.kint(-TWO53);
                    // (signed compares: `Int`)
                    self.guard(TOp::Le, Ty::Int, r, hi, 0)?;
                    self.guard(TOp::Ge, Ty::Int, r, lo, 0)?;
                    (self.kint(1), 53)
                }
                None if t == Ty::Int => return Err(self.nyi()), // (a constant beyond 2^52)
                None => return Ok(None),
            };
        }
        let one = self.kint(1);
        let ((ka, la), (kb, lb)) = (kinds[0], kinds[1]);
        // section 108.1: an operand that may be an integer `-0.0` meets a value that may be a float: Lua converts the integer `0` to `+0.0`
        let xa = if kb != one { self.dnz_norm(x.0)? } else { x.0 };
        let yb = if ka != one { self.dnz_norm(y.0)? } else { y.0 };
        let nz_in = self.dnz.contains(&xa) || self.dnz.contains(&yb);
        let af = self.num_of(xa, x.1)?;
        let bf = self.num_of(yb, y.1)?;
        let f = match w {
            Ar::Add => self.ins(TOp::Fadd, Ty::Num, af, bf)?,
            Ar::Sub => self.ins(TOp::Fsub, Ty::Num, af, bf)?,
            _ => self.ins(TOp::Fmul, Ty::Num, af, bf)?,
        };
        let k = if ka == one {
            kb
        } else if kb == one {
            ka
        } else {
            self.ins(TOp::Band, Ty::Int, ka, kb)?
        };
        let bound = match w {
            Ar::Add | Ar::Sub => la.max(lb) + 1,
            _ => la.saturating_add(lb),
        };
        // (a product of two different values may be `-0.0` with an integer kind (`0 * -1`); a square is never negative; a sum or difference is
        // `-0.0` only from a `-0.0` operand)
        let nz = (w == Ar::Mul && xa != yb && !self.dsame(xa, yb)) || (w != Ar::Mul && nz_in);
        NUMW_OPS.with(|c| c.set(c.get() + 1));
        let f = self.dmark(f, k, bound)?;
        if nz {
            self.dnz.insert(f);
        } else {
            self.dnz.remove(&f);
        }
        Ok(Some(f))
    }

    /// A comparison of two values; emits the guard that asserts the observed outcome and returns it.
    fn compare(&mut self, c: Cmp, x: (Ref, Ty), y: (Ref, Ty), vx: &Value, vy: &Value) -> R<bool> {
        let (a, ta) = x;
        let (b, tb) = y;
        let num = |t: Ty| matches!(t, Ty::Int | Ty::Num);
        if !num(ta) || !num(tb) {
            if c != Cmp::Eq {
                if self.cfg.f2cmp
                    && matches!(ta, Ty::ShrStr | Ty::LngStr)
                    && matches!(tb, Ty::ShrStr | Ty::LngStr)
                {
                    return self.str_order(c, x, y, vx, vy);
                }
                return Err(
                    if matches!(ta, Ty::ShrStr | Ty::LngStr)
                        && matches!(tb, Ty::ShrStr | Ty::LngStr)
                    {
                        self.nyi()
                    } else {
                        AbortReason::Metamethod
                    },
                );
            }
            // equality of non-numbers: decided by the types (their checks are guards already)
            if ta != tb {
                return Ok(false);
            }
            return match ta {
                Ty::Nil | Ty::True | Ty::False => Ok(true),
                // P-B: short strings are interned: equal iff the same object (the pointers are the refs' values)
                Ty::ShrStr => {
                    let eq =
                        vx.as_strref().map(|s| s.as_ptr()) == vy.as_strref().map(|s| s.as_ptr());
                    if !mutants::active("streq_guard_skip") {
                        self.guard(if eq { TOp::Eq } else { TOp::Ne }, Ty::I64, a, b, 0)?;
                    }
                    Ok(eq)
                }
                // F2: long strings compare by content, in a helper
                Ty::LngStr if self.cfg.f2cmp => {
                    let (sx, sy) = (
                        vx.as_strref().ok_or(AbortReason::Diverge)?,
                        vy.as_strref().ok_or(AbortReason::Diverge)?,
                    );
                    let eq =
                        sx.as_ptr() == sy.as_ptr() || sx.get().as_bytes() == sy.get().as_bytes();
                    self.str_cmp_op(lib::STREQ, a, b, eq)?;
                    Ok(eq)
                }
                _ => Err(self.nyi()),
            };
        }
        let (nx, ny) = (
            vx.as_number().ok_or(AbortReason::Diverge)?,
            vy.as_number().ok_or(AbortReason::Diverge)?,
        );
        let observed = match c {
            Cmp::Eq => eq_num(nx, ny),
            Cmp::Lt => lt_num(nx, ny),
            Cmp::Le => le_num(nx, ny),
            Cmp::Gt => lt_num(ny, nx),
            Cmp::Ge => le_num(ny, nx),
        };
        if ta == Ty::Int && tb == Ty::Int {
            let op = match (c, observed) {
                (Cmp::Eq, true) => TOp::Eq,
                (Cmp::Eq, false) => TOp::Ne,
                (Cmp::Lt, true) | (Cmp::Ge, false) => TOp::Lt,
                (Cmp::Le, true) | (Cmp::Gt, false) => TOp::Le,
                (Cmp::Gt, true) | (Cmp::Le, false) => TOp::Gt,
                (Cmp::Ge, true) | (Cmp::Lt, false) => TOp::Ge,
            };
            self.guard(op, Ty::I64, a, b, 0)?;
            return Ok(observed);
        }
        // floats, or int against float: an int converts exactly only within +-2^53 (guarded, 8)
        let conv = |s: &mut Rec, r: Ref, t: Ty, v: &Value| -> R<Ref> {
            if t == Ty::Num {
                return Ok(r);
            }
            let i = v.as_int().ok_or(AbortReason::Diverge)?;
            if !(-TWO53..=TWO53).contains(&i) {
                return Err(s.nyi()); // a lossy conversion: no guard can express the exact compare
            }
            let hi = s.kint(TWO53);
            let lo = s.kint(-TWO53);
            s.guard(TOp::Le, Ty::I64, r, hi, 0)?;
            s.guard(TOp::Ge, Ty::I64, r, lo, 0)?;
            s.ins(TOp::ConvNumInt, Ty::Num, r, NOREF)
        };
        let af = conv(self, a, ta, vx)?;
        let bf = conv(self, b, tb, vy)?;
        let cc = match c {
            Cmp::Eq => 0,
            Cmp::Lt => 2,
            Cmp::Le => 3,
            Cmp::Gt => 4,
            Cmp::Ge => 5,
        };
        self.guard(TOp::Fcmp, Ty::I64, af, bf, cc | u32::from(observed) << 4)?;
        Ok(observed)
    }

    /// F2: the helper `kind` (`STREQ` / `STRLT` / `STRLE`) of two strings and the guard that the outcome is the recorded one `observed`.
    fn str_cmp_op(&mut self, kind: u32, a: Ref, b: Ref, observed: bool) -> R<()> {
        // the lockstep gives the model the outcome as the helper encodes it (2 = true, 1 = false)
        let hint = if observed { usize::MAX - 1 } else { usize::MAX };
        let r = self.lib_op(kind, Ty::I64, a, b, None, hint)?;
        if !mutants::active("strcmp_guard_skip") {
            let k = self.kint(1 + i64::from(observed));
            self.guard(TOp::Eq, Ty::I64, r, k, 0)?;
        }
        Ok(())
    }

    /// F2: `<`, `<=`, `>`, `>=` of two strings (bytewise, as `less_than`).
    fn str_order(&mut self, c: Cmp, x: (Ref, Ty), y: (Ref, Ty), vx: &Value, vy: &Value) -> R<bool> {
        let (sx, sy) = (
            vx.as_strref().ok_or(AbortReason::Diverge)?,
            vy.as_strref().ok_or(AbortReason::Diverge)?,
        );
        let (bx, by) = (sx.get().as_bytes(), sy.get().as_bytes());
        let (kind, p, q, observed) = match c {
            Cmp::Lt => (lib::STRLT, x.0, y.0, bx < by),
            Cmp::Le => (lib::STRLE, x.0, y.0, bx <= by),
            Cmp::Gt => (lib::STRLT, y.0, x.0, by < bx),
            Cmp::Ge => (lib::STRLE, y.0, x.0, by <= bx),
            Cmp::Eq => return Err(AbortReason::Diverge),
        };
        self.str_cmp_op(kind, p, q, observed)?;
        Ok(observed)
    }

    /// 5.4: did a table with `BITRAS`-clear array guards get the bit set while recording (by a `luaH_getn` of the recorded path)?
    fn atg_flipped(&self) -> bool {
        #[cfg(not(rustynail_lua54))]
        return false;
        #[cfg(rustynail_lua54)]
        self.atg_tabs
            .iter()
            .any(|&h| self.tabs[h].flags() & rn_core::table::BITRAS != 0)
    }

    /// Is `r` (a guard or clear the recording emitted for the table `t`) still an instruction of the IR (it is not after an in-place restart cut the IR back)?
    fn farr_live(&self, t: Ref, r: Ref) -> bool {
        TraceIr::is_ins(r) && usize::from(r - REF_BIAS) < self.b.ir.ins.len() && {
            let i = self.b.ir.at(r);
            i.op == TOp::Atouch && i.a == t
        }
    }

    /// Section 111A-L (`farr`): `ASTORE aref, val`. A store of anything but a float or nil ends the float-array invariant of the table: the 5.5
    /// `ATOUCH` (no guard) clears the bit first, once per table ref of the recording (the bit is never set again). A nil keeps the invariant: the
    /// assembler stores a NaN payload with it.
    fn astore(&mut self, aref: Ref, val: Ref) -> R<Ref> {
        if rn_core::table::farr_on()
            && !matches!(self.b.ir.ty_of(val), Ty::Num | Ty::Nil)
            && !mutants::active("farr_clear_skip")
        {
            // the table: `AREF (FLOAD t array) index`
            let t = (|| {
                if !TraceIr::is_ins(aref) {
                    return None;
                }
                let ar = self.b.ir.at(aref);
                if ar.op != TOp::Aref || !TraceIr::is_ins(ar.a) {
                    return None;
                }
                let fl = self.b.ir.at(ar.a);
                (fl.op == TOp::Fload && fl.b == Field::Array as Ref).then_some(fl.a)
            })();
            let Some(t) = t else {
                return Err(self.nyi());
            };
            if !TraceIr::is_ins(t) {
                // a constant table: the bit is cleared now (it is never set again), no instruction
                let KVal::Ptr(addr, _) = self.b.ir.kval(t) else {
                    return Err(self.nyi());
                };
                // SAFETY: a table constant of the recording is a live table (the recorder read it from the running program).
                let tbl = unsafe {
                    rn_core::table::TableRef::from_raw(addr as *mut rn_core::table::Table)
                };
                tbl.farr_clear();
                let h = self.handle(tbl);
                if let Some(m) = self.model.tables.get_mut(h as usize - 1) {
                    m.flags &= !rn_core::table::BITFARR;
                }
            } else {
                let nn = self.b.ir.ins.len();
                self.farr_clrs
                    .retain(|&(_, r)| usize::from(r - REF_BIAS) < nn);
                // (section 116.4: a table becomes a float array when its array part grows, which a helper call may do: a clear holds only
                // while every instruction since is one that cannot call one, `ir::farr_safe`)
                let known = self.farr_clrs.iter().any(|&(tt, r)| {
                    tt == t
                        && self.farr_live(t, r)
                        && self.b.ir.ins[usize::from(r - REF_BIAS) + 1..]
                            .iter()
                            .all(|x| super::ir::farr_safe(x) || x.op == TOp::Atouch)
                });
                if !known {
                    let z = self.kint(0);
                    let r = self.ins(TOp::Atouch, Ty::Nil, t, z)?;
                    self.farr_clrs.push((t, r));
                }
            }
        }
        self.ins(TOp::Astore, Ty::I64, aref, val)
    }

    /// Section 111A-L (`farr`): the typed `ALOAD` of an element recorded with the type `ety` from the table `tbl` (ref `t`). A float from a float
    /// array (the real table has the bit, and so does the model's: no clear of this recording reached it) is the unchecked load behind the
    /// float-array guard of the table; everything else the load with its tag check.
    fn aload_typed(&mut self, t: Ref, tbl: rn_core::table::TableRef, ety: Ty, aref: Ref) -> R<Ref> {
        if self.cfg.farr
            && ety == Ty::Num
            && rn_core::table::BITFARR != 0
            && tbl.flags() & rn_core::table::BITFARR != 0
            && !self
                .farr_clrs
                .iter()
                .any(|&(tt, r)| tt == t && self.farr_live(t, r))
        {
            let h = self.handle(tbl);
            let model_ok = self
                .model
                .tables
                .get(h as usize - 1)
                .is_some_and(|m| m.flags & rn_core::table::BITFARR != 0);
            if model_ok {
                self.farr_chk(t)?;
                super::ir::FARR_LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return self.guard(TOp::Aload, ety, aref, NOREF, 1 | super::ir::ALOAD_FARR);
            }
        }
        self.guard(TOp::Aload, ety, aref, NOREF, 1)
    }

    /// Section 111A-L (`farr`): the float-array guard of the table `t` (the 5.5 `ATOUCH` with `F_GUARD`), unless one of this recording still
    /// holds: none of the instructions since can end the invariant ([`super::ir::farr_safe`]). (MUTANT `farr_chk_stale`: a guard holds for the
    /// rest of the recording.)
    fn farr_chk(&mut self, t: Ref) -> R<()> {
        let n = self.b.ir.ins.len();
        if self.farr_scan > n {
            // (the IR was cut back: an in-place restart)
            self.farr_chks.clear();
            self.farr_scan = 0;
        }
        if !mutants::active("farr_chk_stale")
            && self.b.ir.ins[self.farr_scan..n]
                .iter()
                .any(|i| !super::ir::farr_safe(i))
        {
            self.farr_chks.clear();
        }
        self.farr_scan = n;
        if self
            .farr_chks
            .iter()
            .any(|&(tt, r)| tt == t && self.farr_live(t, r))
        {
            return Ok(());
        }
        let z = self.kint(0);
        let r = self.guard(TOp::Atouch, Ty::Nil, t, z, 0)?;
        super::ir::FARR_CHKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.farr_chks.push((t, r));
        Ok(())
    }

    /// `FLOAD t field` with an optional `aux` tag (e.g. `tabsep` table identity on `Field::Array`).
    fn fload_aux(&mut self, t: Ref, f: Field, ty: Ty, aux: u32) -> R<Ref> {
        if aux == 0 {
            return self.fload(t, f, ty);
        }
        if !self.cfg.hdrcse || self.b.rfwd.is_some() {
            return Ok(self.b.emit(TOp::Fload, ty, t, f as Ref, aux)?);
        }
        let n = self.b.ir.ins.len();
        if self.hdr_scan > n {
            self.hdr_cache.clear();
            self.hdr_scan = 0;
        }
        if !mutants::active("hdrcse_no_barrier")
            && self.b.ir.ins[self.hdr_scan..n]
                .iter()
                .any(|i| !super::opt_mem::header_safe_ins(i, 0))
        {
            self.hdr_cache.clear();
        }
        self.hdr_scan = n;
        if let Some(&(_, _, _, r)) = self.hdr_cache.iter().find(|e| {
            e.0 == t && e.1 == f as Ref && e.2 == ty && (e.3 as usize) < REF_BIAS as usize + n
        }) {
            return Ok(r);
        }
        let r = self.b.emit(TOp::Fload, ty, t, f as Ref, aux)?;
        if TraceIr::is_ins(r) {
            self.hdr_cache.push((t, f as Ref, ty, r));
        }
        Ok(r)
    }

    /// `FLOAD t field`.
    fn fload(&mut self, t: Ref, f: Field, ty: Ty) -> R<Ref> {
        // (section 113C: with forwarding while recording the builder merges the header loads itself, with its own barriers)
        if !self.cfg.hdrcse || self.b.rfwd.is_some() {
            return self.ins(TOp::Fload, ty, t, f as Ref);
        }
        // section 76.11 (`hdrcse`): forget every cached load at a header barrier emitted since the last look (rule 4 of `opt_mem`)
        let n = self.b.ir.ins.len();
        if self.hdr_scan > n {
            // (the IR was cut back: an in-place restart)
            self.hdr_cache.clear();
            self.hdr_scan = 0;
        }
        if !mutants::active("hdrcse_no_barrier")
            && self.b.ir.ins[self.hdr_scan..n]
                .iter()
                .any(|i| !super::opt_mem::header_safe_ins(i, 0))
        {
            self.hdr_cache.clear();
        }
        self.hdr_scan = n;
        if let Some(&(_, _, _, r)) = self.hdr_cache.iter().find(|e| {
            e.0 == t && e.1 == f as Ref && e.2 == ty && (e.3 as usize) < REF_BIAS as usize + n
        }) {
            return Ok(r);
        }
        let r = self.ins(TOp::Fload, ty, t, f as Ref)?;
        if TraceIr::is_ins(r) {
            self.hdr_cache.push((t, f as Ref, ty, r));
        }
        Ok(r)
    }

    /// The guards of an array access on a table without metatable (4.3): `metatable == 0`, `0 <= key - 1 < asize`;
    /// returns the `AREF`.
    fn array_guards(&mut self, t: Ref, key: Ref, tbl: TableRef, nonnil_read: bool) -> R<Ref> {
        self.array_guards_raw(t, key, tbl, nonnil_read, false)
    }

    /// [`Rec::array_guards`]; `raw` (F2: `rawget` / `rawset`) never looks at the metatable.
    fn array_guards_raw(
        &mut self,
        t: Ref,
        key: Ref,
        tbl: TableRef,
        nonnil_read: bool,
        raw: bool,
    ) -> R<Ref> {
        debug_assert!(
            self.reg
                .get(&(tbl.as_ptr() as usize))
                .is_some_and(|&h| self.filled[h as usize - 1]),
            "array access on a table whose model array was never allocated (touch)"
        );
        // B2: the read of an element recorded non-nil is a raw hit whatever the metatable (`__index` only answers a nil); the `ALOAD`
        // tag guard exits on a nil. (MUTANT `b2mt_store`: the same for the stores, where `__newindex` applies to a nil slot.)
        let skip_mt = raw || (self.cfg.b2mt && (nonnil_read || mutants::active("b2mt_store")));
        if !skip_mt && !(tbl.metatable().is_none() && self.side_has_nomt(t)) {
            let mt = self.fload(t, Field::Metatable, Ty::P64)?;
            let z = self.kint(0);
            self.guard(TOp::Eq, Ty::I64, mt, z, 0)?;
        }
        let skip_asize = !TraceIr::is_ins(key)
            && self
                .b
                .ir
                .as_int(key)
                .and_then(|v| v.checked_sub(1).and_then(|d| u32::try_from(d).ok()))
                .is_some_and(|i0| self.side_asize_covers(t, i0));
        let idx0 = if skip_asize {
            let one = self.kint(1);
            self.ins(TOp::Sub, Ty::Int, key, one)?
        } else {
            let asize = self.fload(t, Field::Asize, Ty::U32)?;
            let one = self.kint(1);
            let idx0 = self.ins(TOp::Sub, Ty::Int, key, one)?;
            self.guard(TOp::Ult, Ty::I64, idx0, asize, 0)?;
            idx0
        };
        if cfg!(rustynail_lua54) && !mutants::active("atouch_skip") {
            // TR30: every integer-key array access performs `alimit_touch` right after its bounds guard (like the
            // interpreter's `luaH_getint` and `templates_table.rs`). It is an effect of the instruction: no entry
            // guard may move past it (`first_store`), and the optimiser never merges or hoists it.
            #[cfg(rustynail_lua54)]
            if tbl.flags() & rn_core::table::BITRAS == 0
                && self.atg_ok
                && self.b.ir.ins[self.insn_ir_start..]
                    .iter()
                    .all(|i| super::opt_mem::header_safe(i.op))
            {
                // `alimit_touch` does nothing while `BITRAS` is clear: guard that instead (a pure op: the loop optimiser
                // merges and hoists it, the optimiser's header-field forwarding kills it at every `TLEN` / call that may
                // run `luaH_getn`). A set bit at run time exits before the access, in the interpreter's state.
                let h = self.reg[&(tbl.as_ptr() as usize)] as usize - 1;
                if !self.atg_tabs.contains(&h) {
                    self.atg_tabs.push(h);
                }
                if !mutants::active("atouch_guard_skip") {
                    let fl = self.fload(t, Field::Flags, Ty::U32)?;
                    let bit = self.kint(i64::from(rn_core::table::BITRAS));
                    let masked = self.ins(TOp::Band, Ty::I64, fl, bit)?;
                    let z = self.kint(0);
                    self.guard(TOp::Eq, Ty::I64, masked, z, 0)?;
                }
            } else {
                self.first_store.get_or_insert(self.b.ir.ins.len());
                self.ins(TOp::Atouch, Ty::Nil, t, idx0)?;
            }
            #[cfg(not(rustynail_lua54))]
            {
                self.first_store.get_or_insert(self.b.ir.ins.len());
                self.ins(TOp::Atouch, Ty::Nil, t, idx0)?;
            }
        }
        let tid = if self.cfg.uvsep {
            self.reg.get(&(tbl.as_ptr() as usize)).copied().unwrap_or(0) as u32
        } else {
            0
        };
        let arr = self.fload_aux(t, Field::Array, Ty::P64, tid)?;
        self.ins(TOp::Aref, Ty::P64, arr, idx0)
    }

    /// The integer key of an array access: an integer, or a float with an exact integer value (`F2I_EXACT`).
    fn int_key(&mut self, vm: &Vm<'_>, slot: usize) -> R<(Ref, i64)> {
        let (r, t) = self.rd(vm, slot)?;
        let v = vm.slot(slot);
        match t {
            Ty::Int => Ok((r, v.as_int().unwrap_or(0))),
            Ty::Num => {
                let f = v.as_float().unwrap_or(f64::NAN);
                match float_to_int(f, F2I::Eq) {
                    Some(i) => Ok((self.guard(TOp::F2iExact, Ty::Int, r, NOREF, 0)?, i)),
                    None => Err(AbortReason::TableHash),
                }
            }
            _ => Err(AbortReason::TableHash),
        }
    }

    /// The table of an array access and its real element: aborts for a non-table, a metatable, a key outside the
    /// array part.
    fn table_for(&self, tv: &Value, tt: Ty, key: i64) -> R<(TableRef, Option<Value>)> {
        if tt != Ty::Tab {
            return Err(AbortReason::Metamethod);
        }
        let t = tv.as_table().ok_or(AbortReason::Diverge)?;
        // BUNDLE-S S2 (`amt`): a table with a metatable is an array access like any other (the callers guard what the metatable can change)
        if t.metatable().is_some() && !self.cfg.amt {
            return Err(AbortReason::MetaTable);
        }
        if !(1..=i64::from(t.array_size())).contains(&key) {
            if super::cache::verbose_aborts() {
                eprintln!(
                    "[trace] int key {} outside the array part (size {})",
                    key,
                    t.array_size()
                );
            }
            return Err(if self.cfg.rec_any {
                AbortReason::IntMiss
            } else {
                AbortReason::TableHash
            });
        }
        Ok((t, t.get_int_arr(key)))
    }

    /// H1: the table of an integer-key access and the node index of the key when the key lives in the hash part (outside the array
    /// part, present with any value, nil included). Off with `RUSTYNAIL_JIT_HASHINT=0`. (5.4: a key outside the real array part never touches `alimit` in the interpreter either: `luaH_getint` reaches the hash walk only for it.)
    fn int_hash_node(&self, tv: &Value, tt: Ty, k: i64) -> Option<(TableRef, usize)> {
        if tt != Ty::Tab || !super::hashint_enabled() {
            return None;
        }
        let tbl = tv.as_table()?;
        if (1..=i64::from(tbl.array_size())).contains(&k) {
            return None;
        }
        let idx = tbl.int_node(k)?;
        (idx < 1 << 15).then_some((tbl, idx))
    }

    /// H1: the node of the integer key `key` (value `k` at record time) at node index `idx` of `tbl` (reference `t`): the node-vector
    /// size guard, the node vector and the integer `HREFV` (a `hashint` chain walk at run time; exits when the key is not in the chain).
    fn hash_ref_int(&mut self, t: Ref, tbl: TableRef, key: Ref, idx: usize) -> R<Ref> {
        self.hash_ref_int_k(t, tbl, key, idx, false)
    }

    /// [`Rec::hash_ref_int`]; `obj` (T5): the key is an object (a table, function, userdata or thread: `HREF_OBJ`, the pointer hash).
    fn hash_ref_int_k(&mut self, t: Ref, tbl: TableRef, key: Ref, idx: usize, obj: bool) -> R<Ref> {
        let h = self.handle(tbl);
        self.fill_node(h, idx);
        if !mutants::active("hrefi_lsize_skip") && !(obj && mutants::active("hrefo_lsize_skip")) {
            let ls = self.fload(t, Field::Lsizenode, Ty::U32)?;
            let kl = self.kint(i64::from(tbl.lsizenode()));
            self.guard(TOp::Eq, Ty::I64, ls, kl, 0)?;
        }
        let node = self.fload(t, Field::Node, Ty::P64)?;
        self.guard(
            TOp::Hrefv,
            Ty::P64,
            node,
            key,
            u32::from(tbl.lsizenode()) | if obj { HREF_OBJ } else { HREF_INT },
        )
    }

    /// H1: `t[k]` for an integer key held by the hash part of `tbl`. A present non-nil value is a raw hit whatever the metatable (`HREFV` +
    /// typed `HLOAD`); a nil value needs the TR14 guard of `__index` (`None` when a metatable may have one: the caller's other paths apply).
    fn hash_int_get(
        &mut self,
        t: (Ref, Ty),
        tbl: TableRef,
        key: Ref,
        idx: usize,
    ) -> R<Option<Ref>> {
        let nv = tbl.node_value(idx);
        let nil_valued = nv.tag() & 0x0F == LUA_TNIL;
        if nil_valued && !TableRef::no_tm(tbl.metatable(), Tm::Index) {
            return Ok(None);
        }
        let ety = if nil_valued {
            Ty::Nil
        } else {
            ty_of_value(&nv).ok_or_else(|| self.nyi())?
        };
        if nil_valued {
            if !mutants::active("hashint_nil_meta_skip") {
                self.meta_guard(t.0, tbl, Tm::Index)?;
            }
        } else {
            self.touch(&nv)?;
        }
        let hr = self.hash_ref_int(t.0, tbl, key, idx)?;
        Ok(Some(self.guard(TOp::Hload, ety, hr, NOREF, 1)?))
    }

    /// H1: `t[k] = val` for an integer key held by the hash part of `tbl`: `HSTORE` into the node (guarded against a nil old value, which
    /// would be an insertion or a `__newindex`), or -- for a node that holds nil -- the TR14 `__newindex` guard and an unconditional store;
    /// the write barrier for a collectable value.
    fn hash_int_set(
        &mut self,
        t: (Ref, Ty),
        tbl: TableRef,
        key: Ref,
        idx: usize,
        val: (Ref, Ty),
    ) -> R<()> {
        self.hash_int_set_k(t, tbl, key, idx, val, false)
    }

    /// [`Rec::hash_int_set`]; `obj` (T5): an object key.
    fn hash_int_set_k(
        &mut self,
        t: (Ref, Ty),
        tbl: TableRef,
        key: Ref,
        idx: usize,
        val: (Ref, Ty),
        obj: bool,
    ) -> R<()> {
        let nil_old = tbl.node_value(idx).tag() & 0x0F == LUA_TNIL;
        if nil_old && !self.cfg.nil_store {
            return Err(AbortReason::Insert);
        }
        let hr = self.hash_ref_int_k(t.0, tbl, key, idx, obj)?;
        if nil_old {
            if !mutants::active("hashint_newindex_skip") {
                self.meta_guard(t.0, tbl, Tm::NewIndex)?;
            }
            self.first_store.get_or_insert(self.b.ir.ins.len());
            // H1: the interpreter's store into a nil-valued node goes through `luaV_finishset`, which keeps the table at `top` (scratch above the
            // frame, not modelled)
            self.stale_above_frame();
            self.ins(TOp::Hstore, Ty::I64, hr, val.0)?;
        } else if self.hstore_mt_ok(tbl) {
            // F5: see `hash_set`
            self.hstore_mt_guard(t.0, tbl)?;
            self.first_store.get_or_insert(self.b.ir.ins.len());
            self.ins(TOp::Hstore, Ty::I64, hr, val.0)?;
        } else {
            self.first_store.get_or_insert(self.b.ir.ins.len());
            self.guard(TOp::Hstore, Ty::I64, hr, val.0, 1)?;
        }
        if collectable(val.1) && !mutants::active("hstore_tbar_skip") {
            self.ins(TOp::Tbar, Ty::I64, t.0, val.0)?;
        }
        Ok(())
    }

    /// T5: may a register of this type be the key of an object-key access on trace? A table, a Lua or C closure, a full userdata or a thread:
    /// the collectable kinds whose key word is the object's address (a light function or light userdata hash the same way but are not traced).
    fn obj_key_ty(ty: Ty) -> bool {
        matches!(ty, Ty::Tab | Ty::Lcf | Ty::Ccl | Ty::Udata | Ty::Thread)
    }

    /// T5: `t[k]` for an object key `k` (SSA `key`, value `kv` at record time). A key present with a non-nil value is a raw hit whatever the metatable
    /// (`HREFV` object form + typed `HLOAD`); a nil-valued or absent key reads `nil` when the metatable has no `__index` (TR14 guard of the table;
    /// an absent key also the `HREF_OBJ | HREF_ABS` walk, which exits when the chain holds the key), else the access aborts `Metamethod`.
    fn obj_get(&mut self, tv: &Value, t: (Ref, Ty), key: Ref, kv: &Value) -> R<Ref> {
        if t.1 != Ty::Tab {
            return Err(AbortReason::Metamethod);
        }
        let tbl = tv.as_table().ok_or(AbortReason::Diverge)?;
        match tbl.obj_node(kv) {
            Some(idx) => {
                let nv = tbl.node_value(idx);
                let nil_valued = nv.tag() & 0x0F == LUA_TNIL;
                let ety = if nil_valued {
                    Ty::Nil
                } else {
                    ty_of_value(&nv).ok_or_else(|| self.nyi())?
                };
                if nil_valued {
                    if !mutants::active("hrefo_nil_meta_skip") {
                        self.meta_guard(t.0, tbl, Tm::Index)?;
                    }
                } else {
                    self.touch(&nv)?;
                }
                let hr = self.hash_ref_int_k(t.0, tbl, key, idx, true)?;
                self.guard(TOp::Hload, ety, hr, NOREF, 1)
            }
            None => {
                if tbl.lsizenode() > 30 {
                    return Err(AbortReason::TableHash);
                }
                self.handle(tbl);
                if !mutants::active("hrefo_abs_meta_skip") {
                    self.meta_guard(t.0, tbl, Tm::Index)?;
                }
                if !mutants::active("hrefo_abs_lsize_skip") {
                    let ls = self.fload(t.0, Field::Lsizenode, Ty::U32)?;
                    let kl = self.kint(i64::from(tbl.lsizenode()));
                    self.guard(TOp::Eq, Ty::I64, ls, kl, 0)?;
                }
                let node = self.fload(t.0, Field::Node, Ty::P64)?;
                self.guard(
                    TOp::Hrefv,
                    Ty::P64,
                    node,
                    key,
                    u32::from(tbl.lsizenode()) | HREF_OBJ | HREF_ABS,
                )?;
                Ok(self.b.ir.konst(KVal::Pri(Ty::Nil)))
            }
        }
    }

    /// T5: `t[k] = val` for an object key: a present key is an `HSTORE` into its node (`hash_int_set_k`), an absent one the generic insertion (`TSET`
    /// with the key's tag: the table's own `set`, rehash and key barrier included).
    fn obj_set(&mut self, tv: &Value, t: (Ref, Ty), key: Ref, kv: &Value, val: (Ref, Ty)) -> R<()> {
        if t.1 != Ty::Tab {
            return Err(AbortReason::Metamethod);
        }
        let tbl = tv.as_table().ok_or(AbortReason::Diverge)?;
        match tbl.obj_node(kv) {
            Some(idx) => self.hash_int_set_k(t, tbl, key, idx, val, true),
            None => {
                if self.cfg.objkey & 4 == 0 {
                    return Err(AbortReason::Insert);
                }
                self.int_insert(tbl, t, key, val)
            }
        }
    }

    fn array_get(&mut self, vm: &Vm<'_>, t: (Ref, Ty), tslot: usize, key: Ref, k: i64) -> R<Ref> {
        self.array_get_k(vm, t, tslot, key, k, key)
    }

    /// [`Rec::array_get`]; `orig`: the key as the program holds it (a float with an integer value is converted for the access, but `__index` is
    /// called with the float, as `luaV_finishget` does).
    fn array_get_k(
        &mut self,
        vm: &Vm<'_>,
        t: (Ref, Ty),
        tslot: usize,
        key: Ref,
        k: i64,
        orig: Ref,
    ) -> R<Ref> {
        let tv = vm.slot(tslot);
        if let Some((tbl, idx)) = self.int_hash_node(&tv, t.1, k) {
            if let Some(r) = self.hash_int_get(t, tbl, key, idx)? {
                return Ok(r);
            }
        }
        if self.cfg.mm && t.1 == Ty::Tab {
            if let Some(tbl) = tv.as_table() {
                if tbl.metatable().is_some() && !(1..=i64::from(tbl.array_size())).contains(&k) {
                    self.mm_index_int(vm, t.0, tbl, key, orig)?;
                    return Ok(NOREF);
                }
            }
        }
        if let Some(r) = self.int_absent(&tv, t, key, k)? {
            return Ok(r);
        }
        let (tbl, ev) = self.table_for(&tv, t.1, k)?;
        // M1: a nil element of the array part (`{ "if", c, b, e }` with `e == nil`) is an `ALOAD` of type nil (any nil variant)
        let ev = match ev {
            Some(v) => v,
            None if self.cfg.nilload => Value::NIL,
            None => return Err(AbortReason::TableNil),
        };
        let ety = ty_of_value(&ev).ok_or_else(|| self.nyi())?;
        self.touch(&ev)?;
        if !TraceIr::is_ins(key) && k >= 1 && k <= i64::from(u32::MAX) {
            if let Some(cr) = self.side_astore_const(t.0, (k - 1) as u32, &ev) {
                return Ok(cr);
            }
        }
        if tbl.metatable().is_some() {
            // BUNDLE-S S2: the read of an element recorded non-nil is a raw hit whatever the metatable (`__index` only answers a nil; the `ALOAD`
            // type guard exits on a nil); a nil element needs the TR14 guard of `__index` (the metatable exists and its flag cache says "absent")
            if ety == Ty::Nil && !mutants::active("amt_get_nil_skip") {
                self.meta_guard(t.0, tbl, Tm::Index)?;
            }
            let aref = self.array_guards_raw(t.0, key, tbl, false, true)?;
            return self.aload_typed(t.0, tbl, ety, aref);
        }
        let aref = self.array_guards(t.0, key, tbl, ety != Ty::Nil)?;
        self.aload_typed(t.0, tbl, ety, aref)
    }

    /// H1b (CP5): `t[k]` for an integer key that is outside the array part and absent from the hash part of a table WITHOUT a metatable
    /// (the leaf `tree[1]` on `{}`): the result is nil. The proof is the conjunction of: the TR14 guard of the absent metatable (a
    /// metatable added later could have `__index`), `key - 1 >=u asize` (the array part has not grown over the key), the node-count guard
    /// and `HREFV` with `HREF_INT | HREF_ABS` (the `hashint` chain walk exits when it FINDS the key, so a key inserted later is found).
    /// `None`: not this case (the caller's other paths apply, aborts included).
    fn int_absent(&mut self, tv: &Value, t: (Ref, Ty), key: Ref, k: i64) -> R<Option<Ref>> {
        if t.1 != Ty::Tab || !super::hashint_enabled() {
            return Ok(None);
        }
        let Some(tbl) = tv.as_table() else {
            return Ok(None);
        };
        if tbl.metatable().is_some()
            || (1..=i64::from(tbl.array_size())).contains(&k)
            || tbl.int_node(k).is_some()
            || tbl.lsizenode() > 30
        {
            return Ok(None);
        }
        self.handle(tbl);
        if !mutants::active("iabs_meta_skip") {
            self.meta_guard(t.0, tbl, rn_core::meta::Tm::Index)?;
        }
        if !mutants::active("iabs_array_guard_skip") {
            let asize = self.fload(t.0, Field::Asize, Ty::U32)?;
            let one = self.kint(1);
            let idx0 = self.ins(TOp::Sub, Ty::Int, key, one)?;
            self.guard(TOp::Uge, Ty::I64, idx0, asize, 0)?;
        }
        if !mutants::active("iabs_lsize_skip") {
            let ls = self.fload(t.0, Field::Lsizenode, Ty::U32)?;
            let kl = self.kint(i64::from(tbl.lsizenode()));
            self.guard(TOp::Eq, Ty::I64, ls, kl, 0)?;
        }
        let node = self.fload(t.0, Field::Node, Ty::P64)?;
        self.guard(
            TOp::Hrefv,
            Ty::P64,
            node,
            key,
            u32::from(tbl.lsizenode()) | HREF_INT | HREF_ABS,
        )?;
        Ok(Some(self.b.ir.konst(KVal::Pri(Ty::Nil))))
    }

    /// Is `key` the IR value `#t + 1` of the table `t` (the append idiom)?
    fn is_append_key(&self, t: Ref, key: Ref) -> bool {
        if !TraceIr::is_ins(key) {
            return false;
        }
        let k = self.b.ir.at(key);
        k.op == TOp::Add && TraceIr::is_ins(k.a) && {
            let l = self.b.ir.at(k.a);
            l.op == TOp::Tlen && l.a == t
        }
    }

    fn array_set(
        &mut self,
        vm: &Vm<'_>,
        t: (Ref, Ty),
        tslot: usize,
        key: Ref,
        k: i64,
        val: (Ref, Ty),
    ) -> R<()> {
        let tv = vm.slot(tslot);
        // F3: a key outside the array part is a raw set by the table itself (class A: growth, rehash). An empty slot
        // inside the array part is stored inline: `table_for` has refused a metatable (no `__newindex` can apply), and
        // the interpreter's set of an array slot is the plain store.
        if t.1 == Ty::Tab {
            if let Some(tbl) = tv.as_table() {
                if !(1..=i64::from(tbl.array_size())).contains(&k) {
                    if let Some((tbl, idx)) = self.int_hash_node(&tv, t.1, k) {
                        if tbl.node_value(idx).tag() & 0x0F != LUA_TNIL || self.cfg.nil_store {
                            return self.hash_int_set(t, tbl, key, idx, val);
                        }
                    }
                    if self.cfg.mm && self.mm_newindex_int_fn(vm, tbl, t, (key, k), val)? {
                        return Ok(());
                    }
                    return self.int_insert(tbl, t, key, val);
                }
            }
        }
        let (tbl, ev) = self.table_for(&tv, t.1, k)?;
        // (5.4: the interpreter's store into an empty slot goes through `finish_set`, whose `alimit` touches are not
        // those of the inline path -- the lockstep sees alimit 4 against 3 -- so it stays an `Insert` abort there)
        if ev.is_none() && val.1 == Ty::Nil {
            return Err(AbortReason::Insert);
        }
        // 5.4 (C63): `t[#t + 1] = v` on a small array that has room is recorded as the generic insertion (`TSET` handles the empty slot
        // and the growth alike). The inline store guards `key <= asize`, and a table that is built element by element (a fresh `{}`
        // in a loop of short strings) outgrows its array at every other append: the recorded in-array iteration then left the trace at
        // most appends, and which iteration got recorded depended on the seed (random back-off): `programs/json` +-4 %.
        if cfg!(rustynail_lua54)
            && ev.is_none()
            && tbl.array_size() <= APPEND_TSET_ASIZE
            && self.is_append_key(t.0, key)
        {
            return self.int_insert(tbl, t, key, val);
        }
        let has_mt = tbl.metatable().is_some();
        // K5: the slot was proven non-nil earlier on the trace (typed `ALOAD`, or a store of a non-nil value): a plain overwrite, whatever the
        // metatable: no `__newindex` guard (tables without metatable: `FLOAD metatable == 0`) and no old-value guard
        let live = ev.is_some() && {
            let (kb, ko) = opt_mem::canon(&self.b.ir, key);
            self.slot_live(SlotKey::Arr {
                tab: t.0,
                base: kb,
                off: ko.wrapping_sub(1),
            })
        };
        let aref = self.array_guards_raw(t.0, key, tbl, false, has_mt || live)?;
        if has_mt && !live {
            // BUNDLE-S S2: a store over an element that is not nil is raw whatever the metatable (`__newindex` only applies to an absent key: an
            // `ALOAD` type guard of the old value); a store into a nil slot needs the TR14 guard of `__newindex`
            match ev {
                Some(old) => {
                    let ety = ty_of_value(&old).ok_or_else(|| self.nyi())?;
                    // (the lockstep copies an element lazily, after the VM has run the instruction: the old value is copied now, as `lib_tremove` does)
                    let h = self.handle(tbl);
                    self.fill_elem(h, (k - 1) as usize);
                    if !mutants::active("amt_set_old_skip") {
                        self.guard(TOp::Aload, ety, aref, NOREF, 1)?;
                    }
                }
                None => {
                    if !mutants::active("amt_set_nil_skip") {
                        self.meta_guard(t.0, tbl, Tm::NewIndex)?;
                    }
                }
            }
        }
        self.first_store.get_or_insert(self.b.ir.ins.len());
        self.astore(aref, val.0)?;
        if collectable(val.1) {
            self.ins(TOp::Tbar, Ty::I64, t.0, val.0)?;
        }
        Ok(())
    }

    // ---- hash part (F1) ---------------------------------------------------------------------------------------------

    /// The key of a field access: constant `K[idx]` (a short string; a long one is `Nyi`). Returns the constant ref of
    /// the key's address (`KVal::Ptr`, interned: one ref per string) and the string.
    fn field_key(&mut self, vm: &Vm<'_>, idx: usize) -> R<(Ref, StrRef)> {
        let v = *vm.k.get(idx).ok_or(AbortReason::Diverge)?;
        if ty_of_value(&v) != Some(Ty::ShrStr) {
            return Err(self.nyi());
        }
        let key = v.as_strref().ok_or(AbortReason::Diverge)?;
        Ok((self.field_kref(&v), key))
    }

    /// [`Rec::field_key`] after its checks: the constant of the key string `v` (a `ShrStr` value).
    #[inline(always)]
    fn field_kref(&mut self, v: &Value) -> Ref {
        let bits = payload_bits(v, Ty::ShrStr);
        // (section 136G: the constant of this key noted earlier in the recording, if it still names it)
        let slot = ((bits >> 4) as usize ^ (bits >> 10) as usize) % FKEY_MEMO;
        let (mb, mr) = self.memo_mut().fkey[slot];
        // (MUTANT `fkey_memo_bits_ignored`: the entry of the slot is taken for any key; the debug check below catches it)
        if (mb == bits || mutants::active("fkey_memo_bits_ignored"))
            && TraceIr::is_const(mr)
            && (self.b.ir.k.get(usize::from(mr) - 1) == Some(&KVal::Ptr(bits, PtrKind::Raw))
                || mutants::active("fkey_memo_bits_ignored"))
        {
            debug_assert_eq!(
                mr,
                self.b.ir.konst(KVal::Ptr(bits, PtrKind::Raw)),
                "field key memo"
            );
            return mr;
        }
        let k = self.b.ir.konst(KVal::Ptr(bits, PtrKind::Raw));
        self.memo_mut().fkey[slot] = (bits, k);
        k
    }

    /// The key of `t[R[slot]]` when the register holds a short string. A string that comes from a proto constant
    /// (`LOADK` in the recorded path) is its `KPTR` already; any other string value (a loaded register, an upvalue, an
    /// element) is compared with the address seen at record time by an `EQREF` guard. The address is never
    /// dereferenced, and it cannot be taken for another string: a passing `HREFK` means that the node holds a **live**
    /// string at that address (the node references it), and a passing `EQREF` means that the register holds a live
    /// string at that address, so both are the same object even if the string recorded was freed and its address
    /// reused (the ABA of TR7 needs a compare against a *dead* object's identity that nothing else pins).
    fn reg_key(&mut self, vm: &Vm<'_>, slot: usize, r: Ref) -> R<(Ref, StrRef)> {
        let v = vm.slot(slot);
        let key = v.as_strref().ok_or(AbortReason::Diverge)?;
        if TraceIr::is_ins(r) && self.b.ir.at(r).op == TOp::Kptr {
            let k = self.b.ir.at(r).a;
            return Ok((k, key));
        }
        // F3b: a key built by this iteration's `CONCAT` is a different string almost every time: the `EQREF` guard below
        // would fail on nearly every iteration (an exit storm slower than tier 1), so such a loop is not traced
        if TraceIr::is_ins(r)
            && matches!(self.b.ir.at(r).op, TOp::Concat)
            && !mutants::active("concat_key_traced")
        {
            return Err(AbortReason::TableHash);
        }
        let k = self
            .b
            .ir
            .konst(KVal::Ptr(payload_bits(&v, Ty::ShrStr), PtrKind::Raw));
        self.guard(TOp::Eqref, Ty::I64, r, k, 0)?;
        Ok((k, key))
    }

    /// N6: the key of `t[R[slot]]` for a short-string register. When the key is a computed value (not a proto constant, not a
    /// `CONCAT` result) and **present** in the hash part of the table at record time, the key is the SSA value itself: no
    /// `EQREF` against the address seen, no constant node index; the access becomes `HREFV` (a chain walk at run time), so one trace
    /// serves every key of the loop (`t[k] = (t[k] or 0) + 1`). The marker for such a key is that its ref is not a constant. An absent
    /// key, a constant key and everything else keep the specialised path ([`Rec::reg_key`]).
    fn reg_key_any(
        &mut self,
        vm: &Vm<'_>,
        slot: usize,
        r: Ref,
        tv: &Value,
        tty: Ty,
    ) -> R<(Ref, StrRef)> {
        if tty == Ty::Tab && TraceIr::is_ins(r) && self.cfg.hrefv && self.cfg.dynmask {
            // DYNMASK: a computed key is the SSA value whether it is present or absent at record time (loads: a nil-miss `HREFV`; stores: the
            // `HREFV` of a present key, the `NEWREF` helper for an absent one)
            let op = self.b.ir.at(r).op;
            if op != TOp::Kptr
                && (op != TOp::Concat || self.cfg.libcall_mask & 256 != 0)
                && tv.as_table().is_some()
            {
                let key = vm.slot(slot).as_strref().ok_or(AbortReason::Diverge)?;
                return Ok((r, key));
            }
        }
        if tty == Ty::Tab && TraceIr::is_ins(r) && self.cfg.hrefv {
            let op = self.b.ir.at(r).op;
            if op != TOp::Kptr && (op != TOp::Concat || self.cfg.libcall_mask & 256 != 0) {
                let key = vm.slot(slot).as_strref().ok_or(AbortReason::Diverge)?;
                if let Some(tbl) = tv.as_table() {
                    if tbl.short_str_node(key).is_some() {
                        return Ok((r, key));
                    }
                }
            }
        }
        self.reg_key(vm, slot, r)
    }

    /// TR14 for a read that may find `nil`: the table has no metatable (`FLOAD metatable == 0`), or its metatable lacks
    /// `__index` according to the flag cache (`metatable != 0` and `flags & (1 << TM_INDEX) != 0`); either way no
    /// metamethod can run. The cache bits are set by the interpreter's own lookups and cleared by `invalidate_tm_cache`
    /// on every insertion, which happens only outside traces (no `NEWREF` in F1), so they are stable on a trace.
    fn meta_guard(&mut self, t: Ref, tbl: TableRef, ev: rn_core::meta::Tm) -> R<()> {
        let mt = self.fload(t, Field::Metatable, Ty::P64)?;
        let z = self.kint(0);
        match tbl.metatable() {
            None => {
                self.guard(TOp::Eq, Ty::I64, mt, z, 0)?;
            }
            Some(m) => {
                if !TableRef::no_tm(Some(m), ev) {
                    return Err(AbortReason::Metamethod);
                }
                self.guard(TOp::Ne, Ty::I64, mt, z, 0)?;
                if !mutants::active("meta_flag_skip") {
                    let fl = self.fload(mt, Field::Flags, Ty::U32)?;
                    let bit = self.kint(1i64 << ev as u8);
                    let masked = self.ins(TOp::Band, Ty::I64, fl, bit)?;
                    self.guard(TOp::Ne, Ty::I64, masked, z, 0)?;
                }
            }
        }
        Ok(())
    }

    /// The guards that name the node of an existing short-string key: the node-vector size (so the slot index is in
    /// range), the node vector, and `HREFK` (the node at the recorded index holds this key). Returns the `HREFK`.
    /// The table is `tbl`, whose model entry gets the node ([`Rec::fill_node`]).
    fn hash_ref(&mut self, t: Ref, tbl: TableRef, kref: Ref, idx: usize) -> R<Ref> {
        // (the mutant makes every non-load lookup a nil-miss one: a store through it would write the static nil node)
        self.hash_ref_k(t, tbl, kref, idx, mutants::active("dynmask_nil_store"))
    }

    /// DYNMASK: is `kref` a dynamic key whose lookup takes the run-time-mask `HREFV` (`HREF_DYN`)?
    fn dyn_key(&self, kref: Ref) -> bool {
        self.cfg.dynmask && TraceIr::is_ins(kref)
    }

    /// [`Rec::hash_ref`]; `nilmiss`: (a load of a dynamic key under `dynmask`) a key that is not found resolves to the static nil node instead of
    /// exiting, so the typed `HLOAD` behind it decides (the type check fails on a present value of another type, passes for nil).
    fn hash_ref_k(
        &mut self,
        t: Ref,
        tbl: TableRef,
        kref: Ref,
        idx: usize,
        nilmiss: bool,
    ) -> R<Ref> {
        let h = self.handle(tbl);
        self.hash_ref_kh(t, tbl, kref, idx, nilmiss, h)
    }

    /// [`Rec::hash_ref_k`] with the model handle `h` of `tbl` (section 204BM: a caller that has it already).
    fn hash_ref_kh(
        &mut self,
        t: Ref,
        tbl: TableRef,
        kref: Ref,
        idx: usize,
        nilmiss: bool,
        h: u64,
    ) -> R<Ref> {
        if idx != usize::MAX {
            self.fill_node(h, idx);
        }
        if self.dyn_key(kref) {
            // DYNMASK: no node-count guard, no node-vector load: the instruction reads both from the table when it runs
            if nilmiss {
                let aux = guard_aux(0, HREF_DYN | HREF_NIL);
                return Ok(self.b.emit(TOp::Hrefv, Ty::P64, t, kref, aux)?);
            }
            return self.guard(TOp::Hrefv, Ty::P64, t, kref, HREF_DYN);
        }
        // (section 128V: the node of a constant key of this table reference, if the same lookup was made since the forwarding epoch began: the
        // header guards, the shape guard and the `HREFK` below would all be merged by CSE into the instructions of that lookup)
        // (MUTANT `hrefk_memo_epoch_ignored`: an entry outlives its forwarding epoch; the memo is off under every other mutant, whose sites it would skip)
        let memo_ok = !TraceIr::is_ins(kref)
            && self.cfg.cse
            && (!mutants::any_active() || mutants::active("hrefk_memo_epoch_ignored"));
        if memo_ok {
            if let Some(r) = self.hrefk_memo_get(t, kref, tbl.lsizenode()) {
                return Ok(r);
            }
        }
        let node = match self.hdr_memo_get(t, tbl.lsizenode()) {
            Some(n) => {
                if cfg!(debug_assertions) {
                    // (the old path as the oracle: the same refs, nothing appended)
                    let len = self.b.ir.ins.len();
                    let n0 = self.hash_hdr(t, tbl)?;
                    assert!(
                        n0 == n && self.b.ir.ins.len() == len,
                        "header memo of %{} differs: memo %{} old %{} ({} appended)",
                        t.wrapping_sub(REF_BIAS),
                        n.wrapping_sub(REF_BIAS),
                        n0.wrapping_sub(REF_BIAS),
                        self.b.ir.ins.len() - len
                    );
                }
                n
            }
            None => {
                let side_elided = !mutants::active("hrefk_lsize_skip")
                    && self.side_has_lsizenode(t, tbl.lsizenode());
                let n = if side_elided {
                    let tid = if self.cfg.uvsep {
                        self.reg.get(&(tbl.as_ptr() as usize)).copied().unwrap_or(0) as u32
                    } else {
                        0
                    };
                    self.fload_aux(t, Field::Node, Ty::P64, tid)?
                } else {
                    self.hash_hdr(t, tbl)?
                };
                if !side_elided {
                    self.hdr_memo_put(t, tbl.lsizenode(), n);
                }
                n
            }
        };
        if TraceIr::is_ins(kref) {
            // N6: a dynamic key (an instruction's value, never an interned constant): the walk finds the node at run time
            return self.guard(TOp::Hrefv, Ty::P64, node, kref, u32::from(tbl.lsizenode()));
        }
        let mut bits = idx as u32;
        if TraceIr::is_const(kref) {
            if let KVal::Ptr(kptr, PtrKind::Raw) = self.b.ir.kval(kref) {
                if self.side_has_hrefk(t, kptr, idx as u32) {
                    bits |= HREFK_COVERED;
                }
            }
        }
        if bits & HREFK_COVERED == 0 && self.shape_wanted(t, tbl) {
            if self.shape_cover(node, tbl)? {
                bits |= HREFK_COVERED;
            }
        }
        let r = self.guard(TOp::Hrefk, Ty::P64, node, kref, bits)?;
        if memo_ok {
            self.hrefk_memo_put(t, kref, tbl.lsizenode(), r);
        }
        Ok(r)
    }

    /// Section 128V (S1): the `HREFK` of the constant key `kref` in the table reference `t` (node-vector size `ls`) made since the current
    /// forwarding epoch began. Every guard of that lookup (`lsizenode`, the node-vector load, the shape guard, the `HREFK`) would be found again
    /// by CSE: the same operands (the node index and the shape are the table's, which no recorded instruction changed: a key insertion or a
    /// barrier starts a new epoch).
    #[inline]
    fn hrefk_memo_get(&self, t: Ref, kref: Ref, ls: u8) -> Option<Ref> {
        let f = self.b.rfwd.as_deref()?;
        let e = self.hrefk_memo[(usize::from(t) ^ usize::from(kref).wrapping_mul(7)) % HREFK_MEMO];
        (e.0 == t
            && e.1 == kref
            && e.2 == ls
            && (e.3 == f.epoch || mutants::active("hrefk_memo_epoch_ignored"))
            && TraceIr::is_ins(t))
        .then_some(e.4)
    }

    /// Section 128V: notes [`Rec::hrefk_memo_get`]'s answer.
    #[inline]
    fn hrefk_memo_put(&mut self, t: Ref, kref: Ref, ls: u8, r: Ref) {
        if let Some(f) = self.b.rfwd.as_deref() {
            self.hrefk_memo[(usize::from(t) ^ usize::from(kref).wrapping_mul(7)) % HREFK_MEMO] =
                (t, kref, ls, f.epoch, r);
        }
    }

    /// The header guards of an `HREFK` into `tbl` (reference `t`): `lsizenode` loaded and guarded, the node vector loaded (returned).
    fn hash_hdr(&mut self, t: Ref, tbl: TableRef) -> R<Ref> {
        if !mutants::active("hrefk_lsize_skip") {
            let ls = self.fload(t, Field::Lsizenode, Ty::U32)?;
            let kl = self.kint(i64::from(tbl.lsizenode()));
            self.guard(TOp::Eq, Ty::I64, ls, kl, 0)?;
        }
        let tid = if self.cfg.uvsep {
            self.reg.get(&(tbl.as_ptr() as usize)).copied().unwrap_or(0) as u32
        } else {
            0
        };
        self.fload_aux(t, Field::Node, Ty::P64, tid)
    }

    /// Section 136G: [`Rec::memo`] (present from the construction until [`Rec::recycle`]).
    #[inline(always)]
    fn memo_mut(&mut self) -> &mut RecMemo {
        // (`memo` is `Some` for the whole life of a recording; only `recycle` takes it, as the recording ends)
        match self.memo.as_deref_mut() {
            Some(m) => m,
            None => unreachable!("recorder memo taken"),
        }
    }

    /// Section 114C: the memoised node-vector load of [`Rec::hash_hdr`] for `t` with `lsizenode` `ls`, if the builder's forwarding epoch is
    /// still the one it was noted in (`rec2`, forwarding while recording and CSE on).
    #[inline]
    fn hdr_memo_get(&self, t: Ref, ls: u8) -> Option<Ref> {
        let f = self.b.rfwd.as_deref()?;
        let e = self.hdr_memo[usize::from(t) % HDR_MEMO];
        (e.0 == t
            && e.1 == ls
            && (e.2 == f.epoch || mutants::active("recmemo_epoch_ignored"))
            && TraceIr::is_ins(t))
        .then_some(e.3)
    }

    /// Section 114C: notes [`Rec::hash_hdr`]'s result for `t`.
    #[inline]
    fn hdr_memo_put(&mut self, t: Ref, ls: u8, node: Ref) {
        if !self.cfg.cse || mutants::active("hrefk_lsize_skip") {
            return;
        }
        if let Some(f) = self.b.rfwd.as_deref() {
            self.hdr_memo[usize::from(t) % HDR_MEMO] = (t, ls, f.epoch, node);
        }
    }

    /// S4: may the `HREFK`s of `tbl` (the table reference `t`) be covered by a shape guard? The knob is on, the table has an id slot and a bounded size, the
    /// table is not one this trace allocated (its layout is built by the trace, and the sinking analysis owns its node vector), and no insertion into it
    /// was recorded before (the layout is then not what the recorder saw at the start; a trace that inserts into the tables it reads by field keeps the
    /// plain `HREFK`s, and one that does it in a later part of the iteration is demoted by `cache::shape_miss`).
    fn shape_wanted(&mut self, t: Ref, tbl: TableRef) -> bool {
        if !self.cfg.shape || !super::shape::eligible(tbl.lsizenode()) {
            return false;
        }
        if TraceIr::is_ins(t) && self.b.ir.at(t).op == TOp::Tnew {
            return false;
        }
        !self.shape_dirty.contains(&(tbl.as_ptr() as usize))
            || mutants::active("shape_stale_across_rehash")
    }

    /// S4: a key insertion (`NEWREF`, `TSET`) into `tbl` was recorded.
    fn shape_note_insert(&mut self, tbl: TableRef) {
        let k = tbl.as_ptr() as usize;
        if !self.shape_dirty.contains(&k) {
            self.shape_dirty.push(k);
        }
    }

    /// S4: the shape guard of `node` (the `FLOAD node` of the table `t`): `HSHAPE node, #id` with the id of the layout the table has now (computed and stored
    /// when its slot is 0). `false` (no guard, nothing covered) when no id can be made.
    fn shape_cover(&mut self, node: Ref, tbl: TableRef) -> R<bool> {
        let id = super::shape::layout_id(tbl);
        if id == 0 {
            return Ok(false);
        }
        // MUTANT `shape_guard_skipped`: the `HREFK` is marked covered, the guard is not emitted
        if mutants::active("shape_guard_skipped") {
            return Ok(true);
        }
        // MUTANTS `shape_stale_across_rehash` (a guard survives an insertion into the table) and `shape_header_fact_kept_over_alloc` (a guard survives
        // allocations, which may run a collector step that clears dead keys): the second access of a table reference reuses the first guard
        if mutants::active("shape_stale_across_rehash")
            || mutants::active("shape_header_fact_kept_over_alloc")
        {
            let key = tbl.as_ptr() as usize;
            if let Some(&(_, at)) = self.shape_guarded.iter().find(|&&(r, _)| r == key) {
                let ins_since = &self.b.ir.ins[at.min(self.b.ir.ins.len())..];
                let inserted = ins_since
                    .iter()
                    .any(|i| matches!(i.op, TOp::Newref | TOp::Tset));
                if mutants::active("shape_stale_across_rehash") || !inserted {
                    return Ok(true);
                }
            }
            self.shape_guarded.retain(|&(r, _)| r != key);
            self.shape_guarded.push((key, self.b.ir.ins.len()));
        }
        let kid = self.kint(id as i64);
        self.guard(TOp::Hshape, Ty::I64, node, kid, u32::from(tbl.lsizenode()))?;
        Ok(true)
    }

    /// The node of `key` in the table `tv` (a table value; `Metamethod` for anything else: an index operation on a
    /// non-table calls a metamethod), `TableHash` when the key is not in the hash part (absent: only a miss could
    /// prove it, or the slot index does not fit the guard bits).
    fn hash_target(&self, tv: &Value, tt: Ty, key: StrRef, dynk: bool) -> R<(TableRef, usize)> {
        if tt != Ty::Tab {
            return Err(AbortReason::Metamethod);
        }
        let tbl = tv.as_table().ok_or(AbortReason::Diverge)?;
        let idx = tbl.short_str_node(key).ok_or(AbortReason::TableHash)?;
        // (a dynamic key under `dynmask` names no node index: only the model's `fill_node` sees it)
        if idx >= 1 << 15 && !dynk {
            return Err(AbortReason::TableHash);
        }
        Ok((tbl, idx))
    }

    /// Section 204BM (`recfast` bit 8): `GETFIELD A B C` of the common case, straight-line: the table is in a register that holds a table ref already (no
    /// `SLOAD`), the constant key is a short string present in the table with a non-nil value of a plain kind, no `numwiden` load. The decisions are
    /// made first without any side effect (`Ok(None)`: the generic handler runs, nothing was changed); then the same calls the generic path makes, in the
    /// same order, with the handle of the table and the key constant computed once. Check mode (bit 16): every skipped derivation is compared.
    fn getfield_fast(&mut self, vm: &Vm<'_>, i: Instruction, a: usize, b: usize) -> R<Option<()>> {
        if (mutants::any_active() && !mutants::active("recfast_gf_touch_skip"))
            || !self.dk.is_empty()
        {
            return Ok(None);
        }
        let (nslots, base) = {
            let f = &self.frames[self.cur_depth];
            (f.nslots, f.base_off)
        };
        let slot = base + b;
        if b >= nslots || slot >= self.sm.len() {
            return Ok(None);
        }
        let c = self.sm.cur[slot];
        if c == NOREF || self.b.ir.ty_of(c) != Ty::Tab {
            return Ok(None);
        }
        let Some(&kv) = vm.k.get(i.c() as usize) else {
            return Ok(None);
        };
        if ty_of_value(&kv) != Some(Ty::ShrStr) {
            return Ok(None);
        }
        let (Some(key), Some(cur)) = (kv.as_strref(), vm.slot(b).as_table()) else {
            return Ok(None);
        };
        let Some(idx) = cur.short_str_node(key).filter(|&x| x < 1 << 15) else {
            return Ok(None);
        };
        let ev = cur.node_value(idx);
        if ev.tag() & 0x0F == LUA_TNIL {
            return Ok(None);
        }
        let Some(ety) = ty_of_value(&ev) else {
            return Ok(None);
        };
        if matches!(ety, Ty::Int | Ty::Num) {
            let fits = ety == Ty::Num
                || ev
                    .as_int()
                    .is_some_and(|i| i.unsigned_abs() < 1u64 << NUMW_SEED_LOG);
            if fits && self.dwiden(vm, cur, key) {
                return Ok(None);
            }
        }
        // ---- the generic path from here, in its order ----
        self.sm.read_at(slot, self.path.len() as i32 - 1); // (`rd`)
        let kref = self.field_kref(&kv);
        if rn_core::jit_hooks::recfast_bits() & 16 != 0 {
            let o = self.field_key(vm, i.c() as usize)?;
            assert_eq!(o, (kref, key), "recfast: getfield key");
        }
        // (MUTANT `recfast_gf_touch_skip`: the model is not told about the value read: a table in the field has no model array)
        if !mutants::active("recfast_gf_touch_skip") {
            self.touch(&ev)?;
        }
        if rn_core::jit_hooks::recfast_bits() & 16 != 0 {
            if let Some(tv) = ev.as_table() {
                let hv = self.handle(tv);
                assert!(self.filled[hv as usize - 1], "recfast: getfield touch");
            }
        }
        let h = self.handle(cur);
        let hr = self.hash_ref_kh(c, cur, kref, idx, false, h)?;
        let r = self.guard(TOp::Hload, ety, hr, NOREF, 1)?;
        self.def(a, r);
        Ok(Some(()))
    }

    /// `t[key]` for a short-string key (a field, a global, a method): the raw value of the table when the key is present
    /// with a non-nil value (`HREFK` + typed `HLOAD`), else -- P-A -- what the interpreter's `luaV_finishget` finds: `nil`
    /// when no `__index` can run, or the same lookup in the table-valued `__index` of the metatable, up to
    /// [`MAX_INDEX_CHAIN`] levels (a function-valued `__index`, or a non-table indexed value, aborts `Metamethod`).
    ///
    /// The guards of one level that has no value: the key is absent from the node vector (`HMISS` steps along the
    /// recorded chain, after the `lsizenode` guard) or present with a nil value (`HREFK` + `HLOAD` nil typecheck); then the
    /// metatable: `mt != 0` (an instance whose metatable was removed), `HREFK` + `HLOAD` typed `Tab` of its `__index` (an
    /// `__index` replaced by a function, removed or a non-table), and the next level through the loaded table (no table
    /// address is embedded, so nothing can be freed and reused under the trace: every later guard reads the table the
    /// loaded reference names). The end of a chain with no `__index` takes the TR14 flag guard of the last table.
    fn hash_get(&mut self, vm: &Vm<'_>, tv: &Value, t: (Ref, Ty), key: (Ref, StrRef)) -> R<Ref> {
        if t.1 != Ty::Tab {
            return Err(AbortReason::Metamethod);
        }
        let cur = tv.as_table().ok_or(AbortReason::Diverge)?;
        self.hash_get_chain(vm, cur, t.0, key)
    }

    /// P-V: `s:method` on a string receiver: the string metatable is a constant of the trace (`KPTR`; the runtime flushes
    /// every trace when the string metatable is replaced, `jit_hooks::type_mt_changed`), its `__index` field is a guarded
    /// `HREFK` + `HLOAD` (so replacing or rewriting the field exits), and the table it names is walked like any
    /// `__index` chain ([`Rec::hash_get_chain`]): the method is a guarded load, no helper call.
    fn string_method(&mut self, vm: &Vm<'_>, key: (Ref, StrRef)) -> R<Ref> {
        let m = vm
            .st
            .type_metatable(rn_core::value::LuaType::String)
            .ok_or(AbortReason::Metamethod)?;
        let name = vm.st.g().heap.tm_name(rn_core::meta::Tm::Index);
        let ix = m.short_str_node(name).ok_or(AbortReason::Metamethod)?;
        if ix >= 1 << 15 {
            return Err(AbortReason::TableHash);
        }
        let iv = m.node_value(ix);
        let next = iv.as_table().ok_or(AbortReason::Metamethod)?;
        self.touch(&Value::table(m))?;
        self.touch(&iv)?;
        let ka = self.b.ir.konst(KVal::Ptr(m.as_ptr() as u64, PtrKind::Raw));
        let mr = self.b.emit(TOp::Kptr, Ty::Tab, ka, NOREF, 0)?;
        let kname = self.b.ir.konst(KVal::Ptr(
            payload_bits(&Value::string(name), Ty::ShrStr),
            PtrKind::Raw,
        ));
        let hr = self.hash_ref(mr, m, kname, ix)?;
        let bit = u32::from(!mutants::active("index_tab_typecheck_skip"));
        let cref = self.guard(TOp::Hload, Ty::Tab, hr, NOREF, bit)?;
        let r = self.hash_get_chain(vm, next, cref, key)?;
        if r == NOREF {
            self.mm_pending = None;
            return Err(AbortReason::Metamethod); // (a function-valued `__index` behind the string metatable: not an in-place call)
        }
        Ok(r)
    }

    /// The `__index` chain walk of [`Rec::hash_get`], starting at the table `cur` (reference `cref`).
    fn hash_get_chain(
        &mut self,
        vm: &Vm<'_>,
        mut cur: TableRef,
        mut cref: Ref,
        key: (Ref, StrRef),
    ) -> R<Ref> {
        let mut depth = 0usize;
        if !self.dyn_key(key.0) && TraceIr::is_const(key.0) {
            if let KVal::Ptr(kptr, PtrKind::Raw) = self.b.ir.kval(key.0) {
                let tm_name = vm.st.g().heap.tm_name(rn_core::meta::Tm::Index);
                let mk_ptr = payload_bits(&Value::string(tm_name), Ty::ShrStr);
                if let Some(lcf_ptr) = self.side_mt_lcf(cref, mk_ptr, kptr) {
                    if cur.short_str_node(key.1).is_none() {
                        if let Some(m) = cur.metatable() {
                            if let Some(ix) = m.short_str_node(tm_name) {
                                if let Some(next) = m.node_value(ix).as_table() {
                                    if let Some(ni) = next.short_str_node(key.1) {
                                        let ev = next.node_value(ni);
                                        if ev
                                            .as_lclosure()
                                            .is_some_and(|c| c.as_ptr() as u64 == lcf_ptr)
                                        {
                                            self.touch(&ev)?;
                                            let k = self
                                                .b
                                                .ir
                                                .konst(KVal::Ptr(lcf_ptr, PtrKind::LClosure));
                                            let r = self.b.emit(TOp::Kptr, Ty::Lcf, k, NOREF, 0)?;
                                            let ca = lcf_ptr as usize;
                                            self.uvk_known.push((r, ca));
                                            if !self.uvk_cl.contains(&ca) {
                                                self.uvk_cl.push(ca);
                                            }
                                            return Ok(r);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        loop {
            let found = cur.short_str_node(key.1);
            let dynk = self.dyn_key(key.0);
            if let Some(idx) = found {
                if idx >= 1 << 15 && !dynk {
                    return Err(AbortReason::TableHash);
                }
            }
            if dynk {
                // DYNMASK: the lookup of a dynamic key is the run-time-mask `HREFV` that yields the static nil node on a miss, then the typed
                // `HLOAD`: a value of the recorded type (or nil) passes whatever the table's size, a different one exits
                let ev = found.map(|i| cur.node_value(i));
                let nilv = ev.as_ref().map_or(true, |v| v.tag() & 0x0F == LUA_TNIL);
                let mt = cur.metatable();
                if !nilv || TableRef::no_tm(mt, rn_core::meta::Tm::Index) {
                    let ety = if nilv {
                        Ty::Nil
                    } else {
                        ty_of_value(ev.as_ref().unwrap()).ok_or_else(|| self.nyi())?
                    };
                    if nilv {
                        if !mutants::active("dynmask_nil_meta_skip") {
                            self.meta_guard(cref, cur, rn_core::meta::Tm::Index)?;
                        }
                    } else {
                        self.touch(ev.as_ref().unwrap())?;
                    }
                    let hr =
                        self.hash_ref_k(cref, cur, key.0, found.unwrap_or(usize::MAX), true)?;
                    return self.guard(TOp::Hload, ety, hr, NOREF, 1);
                }
            }
            let nil_valued = found.is_some_and(|i| cur.node_value(i).tag() & 0x0F == LUA_TNIL);
            let mt = cur.metatable();
            if let Some(idx) =
                found.filter(|_| !nil_valued || TableRef::no_tm(mt, rn_core::meta::Tm::Index))
            {
                // a present value, or a nil value that no `__index` can replace (F1)
                let ev = cur.node_value(idx);
                let ety = if nil_valued {
                    Ty::Nil
                } else {
                    ty_of_value(&ev).ok_or_else(|| self.nyi())?
                };
                if ety == Ty::Nil {
                    if !mutants::active("hash_nil_meta_skip")
                        && !(TraceIr::is_ins(key.0) && mutants::active("hrefv_meta_skip"))
                    {
                        self.meta_guard(cref, cur, rn_core::meta::Tm::Index)?;
                    }
                } else {
                    self.touch(&ev)?;
                }
                let hr = self.hash_ref(cref, cur, key.0, idx)?;
                // (section 108.1: an integer beyond the widened load's bound is loaded typed: the widened guard would fail right here)
                let fits = ety == Ty::Num
                    || ev
                        .as_int()
                        .is_some_and(|i| i.unsigned_abs() < 1u64 << NUMW_SEED_LOG);
                if matches!(ety, Ty::Int | Ty::Num) && fits && self.dwiden(vm, cur, key.1) {
                    return self.dload(hr);
                }
                return self.guard(TOp::Hload, ety, hr, NOREF, 1);
            }
            // no raw value at this level
            match found {
                Some(idx) => {
                    // present, nil: the typecheck proves it is still nil on the trace
                    let hr = self.hash_ref_k(cref, cur, key.0, idx, true)?;
                    let bit = u32::from(!mutants::active("index_nilnode_skip"));
                    self.guard(TOp::Hload, Ty::Nil, hr, NOREF, bit)?;
                }
                None if dynk => {
                    // DYNMASK: the key is not in the table (as recorded): the nil-miss lookup + a nil type check (a key that appears makes it exit)
                    let hr = self.hash_ref_k(cref, cur, key.0, usize::MAX, true)?;
                    self.guard(TOp::Hload, Ty::Nil, hr, NOREF, 1)?;
                }
                None => self.hash_absent(cref, cur, key)?,
            }
            if TableRef::no_tm(mt, rn_core::meta::Tm::Index) {
                // the end of the chain: `nil`, if no `__index` can appear (flag cache, or no metatable)
                if !mutants::active("chain_end_skip") {
                    self.meta_guard(cref, cur, rn_core::meta::Tm::Index)?;
                }
                return Ok(self.b.ir.konst(KVal::Pri(Ty::Nil)));
            }
            depth += 1;
            if depth > MAX_INDEX_CHAIN {
                return Err(AbortReason::Metamethod);
            }
            let m = mt.ok_or(AbortReason::Diverge)?;
            let name = vm.st.g().heap.tm_name(rn_core::meta::Tm::Index);
            let ix = m.short_str_node(name).ok_or(AbortReason::Metamethod)?;
            if ix >= 1 << 15 {
                return Err(AbortReason::TableHash);
            }
            let iv = m.node_value(ix);
            let Some(next) = iv.as_table() else {
                // a function (or anything else): the interpreter calls it. N3: a Lua closure of the first table's metatable is run in
                // place (`mm_index`; deeper levels go through `finish_get` and `ccall`)
                if self.cfg.mm && (depth == 1 || self.cfg.idxdeep & 1 != 0) {
                    if let Some(cl) = iv.as_lclosure() {
                        let kr = self.mm_str_key(key)?;
                        self.mm_index_fn(vm, cref, m, ix, cl, kr)?;
                        return Ok(NOREF);
                    }
                }
                return Err(AbortReason::Metamethod);
            };
            let mr = self.fload(cref, Field::Metatable, Ty::P64)?;
            let z = self.kint(0);
            if !mutants::active("index_mt_null_skip") {
                self.guard(TOp::Ne, Ty::I64, mr, z, 0)?;
            }
            self.touch(&Value::table(m))?;
            self.touch(&iv)?;
            let kname = self.b.ir.konst(KVal::Ptr(
                payload_bits(&Value::string(name), Ty::ShrStr),
                PtrKind::Raw,
            ));
            let hr = self.hash_ref(mr, m, kname, ix)?;
            let bit = u32::from(!mutants::active("index_tab_typecheck_skip"));
            cref = self.guard(TOp::Hload, Ty::Tab, hr, NOREF, bit)?;
            cur = next;
        }
    }

    /// The proof that the dynamic key `key` (an SSA short string) is absent from the table `t` (`dynmask`): `HREFV` with `HREF_DYN | HREF_ABS`, the walk
    /// of the table as it is when the instruction runs (exits when the key is found: a key inserted by anything between iterations is found).
    fn hash_absent_dyn(&mut self, t: Ref, key: Ref) -> R<()> {
        self.guard(TOp::Hrefv, Ty::P64, t, key, HREF_DYN | HREF_ABS)?;
        Ok(())
    }

    /// The proof that the short-string key is absent from the node vector of `tbl` (`t` its reference): the node-vector
    /// size, the node vector, and one `HMISS` per node of the chain `luaH_getshortstr` walks from the key's main
    /// position (each: not this key, `next` as recorded; the last: `next == 0`). Any insertion that could have put the key
    /// somewhere reachable changes a key or a link on the walk or the size, and exits.
    fn hash_absent(&mut self, t: Ref, tbl: TableRef, key: (Ref, StrRef)) -> R<()> {
        if TraceIr::is_ins(key.0) {
            // N6: the absent-key proof walks the chain of a constant key; a dynamic key takes the run-time walk (`HREFV`
            // with `HREF_ABS`: exits when it finds the key), which needs `dynmask`
            if !self.cfg.dynmask {
                return Err(AbortReason::TableHash);
            }
            return self.hash_absent_dyn(t, key.0);
        }
        let h = self.handle(tbl);
        let mut ix = tbl.short_str_mainpos(key.1);
        // Under `peep & 8`, `HMISS` omits the key-tag compare and compares only the raw payload;
        // a dead key (`LUA_TDEADKEY`) retaining `key.1`'s pointer would exit falsely every trip.
        if self.cfg.hrefv && self.cfg.dynmask && !mutants::active("hmiss_skip") {
            let kptr = key.1.as_ptr() as u64;
            let mut cur_ix = ix;
            for _ in 0..=MAX_MISS_CHAIN {
                if tbl.node_key(cur_ix).1 == kptr {
                    return self.hash_absent_dyn(t, key.0);
                }
                let d = tbl.node_next(cur_ix);
                if d == 0 {
                    break;
                }
                cur_ix = (cur_ix as i64 + i64::from(d)) as usize;
            }
        }
        if !mutants::active("hmiss_lsize_skip") {
            let ls = self.fload(t, Field::Lsizenode, Ty::U32)?;
            let kl = self.kint(i64::from(tbl.lsizenode()));
            self.guard(TOp::Eq, Ty::I64, ls, kl, 0)?;
        }
        let node = self.fload(t, Field::Node, Ty::P64)?;
        if self.small_keys_cover(h, tbl, node, key.1, ix)? {
            return Ok(());
        }
        for _ in 0..=MAX_MISS_CHAIN {
            self.fill_node(h, ix);
            let d = tbl.node_next(ix);
            let bits = hmiss_bits(ix, d).ok_or(AbortReason::TableHash)?;
            if !mutants::active("hmiss_skip") {
                self.guard(TOp::Hmiss, Ty::I64, node, key.0, bits)?;
            }
            if d == 0 {
                return Ok(());
            }
            ix = (ix as i64 + i64::from(d)) as usize;
        }
        Err(AbortReason::TableHash)
    }

    /// Section 93.2 (`smallkeys`): the absent-key proof of `key` in a small node vector whose every node holds a live short string (none of them
    /// `key`): an `HREFK` of each node with the key it holds (the size is guarded by the caller). A node vector of `2^lsizenode` nodes whose every
    /// node holds a known key holds no other key, whatever the chain links are; the guards are the same instructions as the field accesses of those
    /// keys (CSE shares them between all the misses and accesses of the table in the trace). A key at an address that was freed and reused is
    /// another live string, never `key` (a live constant). `false`: not applicable (the `HMISS` chain follows).
    ///
    /// Policy (per site): only when it costs no more guards than the `HMISS` chain of this key (the chain is at least as long as the node
    /// vector) or the node vector is already covered in this recording (the guards are then shared: no new instruction); never for a table
    /// this recording inserted into.
    fn small_keys_cover(
        &mut self,
        h: u64,
        tbl: TableRef,
        node: Ref,
        key: StrRef,
        mainpos: usize,
    ) -> R<bool> {
        let ls = tbl.lsizenode();
        if self.cfg.smallkeys == 0 || ls >= self.cfg.smallkeys {
            return Ok(false);
        }
        if self.shape_dirty.contains(&(tbl.as_ptr() as usize)) {
            return Ok(false);
        }
        let n = 1usize << ls;
        debug_assert!(n <= 64);
        if !self.sk_covered.contains(&node) {
            // cost: the nodes whose key no `HREFK` of this node vector in the recording checks yet; benefit: this key's chain plus the misses of
            // this node vector recorded before (a node vector that misses repeatedly is worth covering)
            // (section 136G: the `HREFK`s and `HMISS`es are found along the CSE chains of their ops, newest first down to the node-vector load
            // they use, instead of a scan of the whole recording)
            let mut have = 0u64;
            let mut c = self.b.latest(TOp::Hrefk);
            while c != NOREF && c > node {
                let i = self.b.ir.at(c);
                if i.a == node {
                    let j = (aux_bits(i.aux) & 0x7FFF) as usize;
                    if j < n && !TraceIr::is_ins(i.b) {
                        if let KVal::Ptr(p, _) = self.b.ir.kval(i.b) {
                            if p == tbl.node_key(j).1 {
                                have |= 1 << j;
                            }
                        }
                    }
                }
                // (MUTANT `skcover_walk_first_only`: the walk ends after the newest `HREFK`; the debug check below catches it)
                c = if mutants::active("skcover_walk_first_only") {
                    NOREF
                } else {
                    i.prev
                };
            }
            if cfg!(debug_assertions) {
                // (the scan of the whole recording that the walk replaces, as the oracle)
                let mut scan = 0u64;
                for i in &self.b.ir.ins {
                    if i.op == TOp::Hrefk && i.a == node {
                        let j = (aux_bits(i.aux) & 0x7FFF) as usize;
                        if j < n && !TraceIr::is_ins(i.b) {
                            if let KVal::Ptr(p, _) = self.b.ir.kval(i.b) {
                                if p == tbl.node_key(j).1 {
                                    scan |= 1 << j;
                                }
                            }
                        }
                    }
                }
                assert_eq!(have, scan, "small-keys walk");
            }
            let cost = n - have.count_ones() as usize;
            let mut prior = 0usize;
            let mut c = self.b.latest(TOp::Hmiss);
            while c != NOREF && c > node {
                let i = self.b.ir.at(c);
                prior += usize::from(i.a == node);
                c = i.prev;
            }
            debug_assert_eq!(
                prior,
                self.b
                    .ir
                    .ins
                    .iter()
                    .filter(|i| i.op == TOp::Hmiss && i.a == node)
                    .count()
            );
            let mut chain = 1usize;
            let mut ix = mainpos;
            for _ in 0..=MAX_MISS_CHAIN {
                let d = tbl.node_next(ix);
                if d == 0 {
                    break;
                }
                chain += 1;
                ix = (ix as i64 + i64::from(d)) as usize;
            }
            // (a method lookup `SELF` on a receiver covers at once: the receiver's other method keys and its fields follow in the same trace)
            let method = self.cur_op == OpCode::SelfOp as u8 && self.cfg.smallkeys_self;
            if !method && cost > chain + prior {
                return Ok(false);
            }
        }
        let sstr = ctb(LUA_VSHRSTR);
        let mut keys = [0u64; 64];
        for (j, k) in keys.iter_mut().enumerate().take(n) {
            let (tt, bits) = tbl.node_key(j);
            if tt != sstr || bits == key.as_ptr() as u64 {
                return Ok(false);
            }
            *k = bits;
        }
        for (j, &bits) in keys.iter().enumerate().take(n) {
            // MUTANT `smallkeys_last_skip`: the last node's key is not checked (a key inserted there is taken for absent)
            if j + 1 == n && n > 1 && mutants::active("smallkeys_last_skip") {
                continue;
            }
            self.fill_node(h, j);
            let k = self.b.ir.konst(KVal::Ptr(bits, PtrKind::Raw));
            self.guard(TOp::Hrefk, Ty::P64, node, k, j as u32)?;
        }
        if !self.sk_covered.contains(&node) {
            self.sk_covered.push(node);
        }
        Ok(true)
    }

    /// `t[key] = val` for an existing short-string key whose value is not nil: `HSTORE` (which exits at run time if the
    /// old value is nil: that would be an insertion or a `__newindex`) and the table write barrier for a collectable
    /// value. An absent or nil-valued key is `Insert`.
    fn hash_set(
        &mut self,
        vm: &Vm<'_>,
        tv: &Value,
        t: (Ref, Ty),
        key: (Ref, StrRef),
        val: (Ref, Ty),
    ) -> R<()> {
        let mut val = val;
        if self.dk.contains_key(&val.0)
            && tv
                .as_table()
                .is_none_or(|tbl| !TableRef::no_tm(tbl.metatable(), rn_core::meta::Tm::NewIndex))
        {
            // section 108.1: a `__newindex` handler (or no table) gets the typed value
            val = self.dres_val(val)?;
        }
        if t.1 == Ty::Tab {
            if let Some(tbl) = tv.as_table() {
                if self.cfg.mm && self.mm_newindex_fn(vm, tbl, t, key, val)? {
                    return Ok(());
                }
                // Wave 19: `t.k = nil` on a table without `__newindex` (non-dunder short-string key) when no `HREFK`
                // for `(t, key)` is already live in the current forwarding epoch (e.g. blind clears like `Node:reset()`),
                // or when the key is absent / on a side trace: use `HREF_DYN | HREF_NIL` + `HSTORE_SKIP_NIL` so present
                // and absent keys share one branchless trace path instead of exploding into per-layout side-trace chains.
                // When `hrefk_memo_get` hits (e.g. `pop` doing `x = top.nxt; top.nxt = nil`), keep `HREFK` so `opt_mem`
                // forwarding/DSE keep its `tid` and reuse the already-computed node pointer.
                if val.1 == Ty::Nil
                    && self.cfg.nil_store
                    && !self.cfg.lockstep
                    && !mutants::any_active()
                    && (tbl.short_str_node(key.1).is_none()
                        || (self.hrefk_memo_get(t.0, key.0, tbl.lsizenode()).is_none()
                            && !self
                                .b
                                .ir
                                .ins
                                .iter()
                                .rev()
                                .take(24)
                                .any(|x| x.op == TOp::Hrefk && x.b == key.0)))
                    && TableRef::no_tm(tbl.metatable(), rn_core::meta::Tm::NewIndex)
                    && !key.1.get().as_bytes().starts_with(b"__")
                {
                    let h = self.handle(tbl);
                    if let Some(idx) = tbl.short_str_node(key.1) {
                        self.fill_node(h, idx);
                    }
                    self.meta_guard(t.0, tbl, rn_core::meta::Tm::NewIndex)?;
                    self.first_store.get_or_insert(self.b.ir.ins.len());
                    self.stale_above_frame();
                    let aux = guard_aux(0, HREF_DYN | HREF_NIL);
                    let hr = self.b.emit(TOp::Hrefv, Ty::P64, t.0, key.0, aux)?;
                    let sval = self.b.emit(
                        TOp::Hstore,
                        Ty::I64,
                        hr,
                        val.0,
                        guard_aux(0, HSTORE_SKIP_NIL),
                    )?;
                    let _ = sval;
                    return Ok(());
                }
                if tbl.short_str_node(key.1).is_none() {
                    return self.hash_insert(tbl, t, key, val);
                }
            }
        }
        let (tbl, idx) = self.hash_target(tv, t.1, key.1, self.dyn_key(key.0))?;
        let nil_old = tbl.node_value(idx).tag() & 0x0F == LUA_TNIL;
        if nil_old && !self.nil_store_ok(tbl, key.1, val.1) {
            return Err(AbortReason::Insert);
        }
        let hr = self.hash_ref(t.0, tbl, key.0, idx)?;
        if nil_old {
            // R2: the node is there (its key is alive: `HREFK` checks the tag and address) and holds nil: the interpreter's `luaV_finishset`
            // finds no `__newindex` (the TR14 guard) and `luaH_finishset` stores into the slot, like the fast path of a non-nil slot.
            // The store is unconditional (whatever the old value is at run time, a node that `HREFK` found takes a plain store as long
            // as there is no `__newindex`, which the guard covers for the nil case)
            if !mutants::active("nilstore_newindex_skip") {
                self.meta_guard(t.0, tbl, rn_core::meta::Tm::NewIndex)?;
            }
            self.first_store.get_or_insert(self.b.ir.ins.len());
            // H1: the interpreter's store into a nil-valued node goes through `luaV_finishset`, which keeps the table at `top` (scratch above the
            // frame, not modelled)
            self.stale_above_frame();
            self.hstore_val(hr, val.0, tbl, key.1)?;
        } else if self.slot_live(SlotKey::Hash(hr)) {
            // K5: the slot was proven non-nil earlier on the trace (a typed `HLOAD`, or a store of a non-nil value): a plain overwrite
            self.first_store.get_or_insert(self.b.ir.ins.len());
            self.hstore_val(hr, val.0, tbl, key.1)?;
        } else if self.hstore_mt_ok(tbl) && self.nil_store_ok(tbl, key.1, val.1) {
            // F5: the old-value check of the store is replaced by the `__newindex` guard of the table: a node that `HREFK` found (live key)
            // takes a plain store whatever its old value, as long as the table has no `__newindex` (the same argument as the R2 nil store;
            // the key is no event name, so the flag cache stays valid)
            self.hstore_mt_guard(t.0, tbl)?;
            self.first_store.get_or_insert(self.b.ir.ins.len());
            self.hstore_val(hr, val.0, tbl, key.1)?;
        } else {
            // (section 108.1: the old-value check is a guard, whose `aux` cannot carry a kind: the typed value is stored)
            let val = self.dres_val(val)?;
            self.first_store.get_or_insert(self.b.ir.ins.len());
            self.guard(TOp::Hstore, Ty::I64, hr, val.0, 1)?;
        }
        if collectable(val.1) && !mutants::active("hstore_tbar_skip") {
            self.ins(TOp::Tbar, Ty::I64, t.0, val.0)?;
        }
        Ok(())
    }

    /// Section 108.1: [`Rec::dres`] of the value of the `SETFIELD` being recorded (no-op for a value that is no dynamic number).
    fn dres_val(&mut self, val: (Ref, Ty)) -> R<(Ref, Ty)> {
        if !self.dk.contains_key(&val.0) {
            return Ok(val);
        }
        let v = self.dsv.ok_or(AbortReason::Diverge)?;
        self.dres(val.0, &v)
    }

    /// Section 108.1: the unguarded store of `val` into the node `hr` (field `key` of `tbl`): a dynamic number is stored with the tag of its kind
    /// (`F_DYN`, the kind as the third operand), and the field is remembered for `numwiden` bit 2.
    fn hstore_val(&mut self, hr: Ref, val: Ref, tbl: TableRef, key: StrRef) -> R<Ref> {
        if let Some(&(k, _)) = self.dk.get(&val) {
            NUMW_STORES.with(|c| c.set(c.get() + 1));
            self.dfield
                .insert((tbl.as_ptr() as usize, key.as_ptr() as u64));
            return Ok(self.b.emit_raw(Ins {
                op: TOp::Hstore,
                t: Ty::I64,
                flags: F_DYN,
                a: hr,
                b: val,
                prev: NOREF,
                aux: u32::from(k),
            })?);
        }
        self.ins(TOp::Hstore, Ty::I64, hr, val)
    }

    /// F5 (`hstoreguard`): may an `HSTORE` into a node of `tbl` (recorded non-nil) use the `__newindex` guard instead of the old-value check?
    /// The table has no metatable, or its flag cache says no `__newindex` (the guard of [`Rec::meta_guard`] can be recorded).
    fn hstore_mt_ok(&self, tbl: TableRef) -> bool {
        self.cfg.hstore_mt
            && self.cfg.nil_store
            && (mutants::active("hstore_nomt_check_skipped")
                || TableRef::no_tm(tbl.metatable(), rn_core::meta::Tm::NewIndex))
    }

    /// F5: the `__newindex` guard of an elided old-value check. The metatable loads are `FLOAD`s of the table header: the header-fact rules
    /// (`opt_mem::header_safe`) keep them alive across the instructions that cannot change a metatable or its flags and drop them at every
    /// call, `SETMT`, insertion and allocation (MUTANT `hstore_mt_stale`: a table guarded once stays guarded for the whole recording).
    fn hstore_mt_guard(&mut self, t: Ref, tbl: TableRef) -> R<()> {
        if mutants::active("hstore_nomt_check_skipped") {
            return Ok(());
        }
        if mutants::active("hstore_mt_stale") {
            if self.hs_guarded.contains(&t) {
                return Ok(());
            }
            self.hs_guarded.push(t);
        }
        self.meta_guard(t, tbl, rn_core::meta::Tm::NewIndex)
    }

    /// K5 (`slotlive`): does the recording so far prove that the slot `slot` holds a non-nil value *now*? Then a store into it is a plain overwrite
    /// of a live value, whatever the table's metatable (`__newindex` only applies to an absent key / a nil old value; the interpreter's fast path
    /// stores the same way), so neither the `__newindex` guard nor an old-value check is needed.
    ///
    /// The nearest earlier access of the *same location* decides: a typed (guard) `HLOAD` / `ALOAD` of a non-nil type, or a store of a value of a
    /// non-nil type. Between it and now only ops that cannot write a nil into the slot may lie: pure ops and guards, loads, `TBAR`, stores of
    /// non-nil values, and stores of nil / unknown values only into a location that provably does not alias (another constant key, another array
    /// index, the other memory class). Anything else (a call, `NEWREF`, `TSET`, `LIB`, an allocation, ...) ends the search with "unknown".
    /// MUTANT `slotlive_nil_between`: a store that may write a nil is ignored.
    fn slot_live(&self, slot: SlotKey) -> bool {
        self.cfg.slot_live && slot_live_ir(&self.b.ir, slot)
    }

    /// R2: may a store into an existing hash node that holds nil be recorded (`nilstore`)? The key must not be a metamethod name
    /// (`luaV_finishset` invalidates the table's metamethod-absence cache, a store behind a trace does not: a key that could be an event
    /// name keeps the abort).
    fn nil_store_ok(&self, tbl: TableRef, key: StrRef, val: Ty) -> bool {
        let _ = tbl;
        if !self.cfg.nil_store {
            return false;
        }
        let _ = val;
        let name = key.get().as_bytes();
        !name.starts_with(b"__") || mutants::active("nilstore_meta_name_ok")
    }

    // ---- F3: class-A helpers (TR1) ------------------------------------------------------------------------------------

    /// `NEWTABLE A B C k` (+ `EXTRAARG`): `TNEW` and the guard `NE %tnew, 0` on the instruction's snapshot (the helper
    /// returns 0 having done nothing when the interpreter's `check_gc` after this allocation would step or the
    /// allocation could fail: the exit re-executes the `NEWTABLE` in tier 1).
    fn newtable(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        #[cfg(not(rustynail_lua54))]
        let (b, mut c, cmul) = (i.vb(), i.vc(), rn_core::instruction::MAXARG_VC + 1);
        #[cfg(rustynail_lua54)]
        let (b, mut c, cmul) = (i.b(), i.c(), rn_core::instruction::MAXARG_C + 1);
        if i.k() != 0 {
            let x = Instruction(*vm.code.get(idx + 1).ok_or(AbortReason::Diverge)?).ax();
            c = c.wrapping_add(x.wrapping_mul(cmul));
        }
        // the model array is a vector of the true size: bounded like every other model table
        if c as usize > MAX_NEW_ASIZE || b > MAX_NEW_HBITS {
            return Err(self.nyi());
        }
        if self.elems.saturating_add(c as usize) > self.cfg.max_model_elems {
            return Err(AbortReason::Charge);
        }
        self.first_store.get_or_insert(self.b.ir.ins.len());
        let tpos = self.b.ir.ins.len();
        let t = self
            .b
            .emit_flags(TOp::Tnew, Ty::Tab, 0, b as Ref, NOREF, c)?;
        let z = self.kint(0);
        if !mutants::active("tnew_ne_guard_skip") {
            self.alloc_guard(t, z, tpos)?;
        }
        self.post_slot = Some(vm.base + i.a() as usize);
        let a_root = self.frames[self.cur_depth].base_off + i.a() as usize;
        self.def(i.a() as usize, t);
        for slot in a_root + 1..self.sm.len() {
            self.stale.insert(slot);
        }
        Ok(idx + 2)
    }

    /// `SETLIST A B C k` with a fixed count (`B != 0`) into an array part that already has the room: one bounds guard
    /// (`last <= asize`: the interpreter would grow the array otherwise), then the stores, highest index first like
    /// `jit_setlist`, each with the table barrier for a collectable value (5.4: and the `alimit` touch).
    fn setlist(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        #[cfg(not(rustynail_lua54))]
        let (n, mut last, cmul) = (
            i.vb() as usize,
            i.vc() as usize,
            rn_core::instruction::MAXARG_VC as usize + 1,
        );
        #[cfg(rustynail_lua54)]
        let (n, mut last, cmul) = (
            i.b() as usize,
            i.c() as usize,
            rn_core::instruction::MAXARG_C as usize + 1,
        );
        let open = n == 0;
        // (section 84.2: an open list of `VARARG` only with `mrset` bit 1: memo_cache's `{ ... }` key of a recursive memoised function, +2.4 %)
        let from_va = open
            && idx > 0
            && Instruction(*vm.code.get(idx - 1).ok_or(AbortReason::Diverge)?).opcode()
                == Some(OpCode::Vararg);
        if open && (!self.cfg.mrset || from_va && !self.cfg.mrset_va) {
            // `{f()}`, `{...}`: up to the `top` a producer left. The constructor's array part is sized for the fixed items
            // only, so the stores would be insertions (`Insert`) whatever the count: not recorded (F4 decision).
            return Err(AbortReason::MultRet);
        }
        let n = if open {
            // section 84.2 (`mrset`): the count is the `top` the producer left (`top_in`, a recorded constant: the producer guarded it)
            let a_rel = self.frames[self.cur_depth].base_off + i.a() as usize;
            let top = self.top_in.ok_or(AbortReason::MultRet)?;
            let c = top.checked_sub(a_rel + 1).ok_or(AbortReason::Diverge)?;
            if vm.st.top().0 != vm.base + i.a() as usize + 1 + c {
                return Err(AbortReason::Diverge);
            }
            c
        } else {
            n
        };
        let mut next = idx + 1;
        if i.k() != 0 {
            last += Instruction(*vm.code.get(idx + 1).ok_or(AbortReason::Diverge)?).ax() as usize
                * cmul;
            next += 1;
        }
        let a = i.a() as usize;
        let (t, tt) = self.rd(vm, a)?;
        let tbl = vm.slot(a).as_table().ok_or(AbortReason::Diverge)?;
        if tt != Ty::Tab {
            return Err(AbortReason::Diverge);
        }
        last += n;
        if n == 0 {
            return Ok(next); // (an open list of no values: the interpreter neither resizes nor stores)
        }
        let grow = last > tbl.array_size() as usize;
        if last > MAX_NEW_ASIZE * 4 || grow && !open {
            return Err(AbortReason::Insert); // the interpreter resizes the array
        }
        if self.elems.saturating_add(last) > self.cfg.max_model_elems {
            return Err(AbortReason::Charge);
        }
        let mut vals = Vec::with_capacity(n);
        let a_rel = self.frames[self.cur_depth].base_off + a;
        for j in 1..=n {
            // (an open list may extend beyond the frame's registers: the producer's results are live up to `top`)
            vals.push(if open {
                self.rd_slot(vm, a_rel + j)?
            } else {
                self.rd(vm, a + j)?
            });
        }
        if grow {
            // section 84.2: `luaH_resizearray(t, last)` of the interpreter's `SETLIST` (raw: no metamethod is involved); the guard `NE %lib, 0`
            // exits before any store when the allocation fails
            let kl = self.kint(last as i64);
            self.lib_op(lib::ASIZE, Ty::Int, t, kl, None, usize::MAX)?;
            self.ls_asize.push_back(tbl);
        }
        // MUTANT `mrset_vals_reversed`: the open list is stored in reverse order
        if open && mutants::active("mrset_vals_reversed") {
            vals.reverse();
        }
        // one guard for all the stores: nothing is stored unless every index is in the array part
        let asize = self.fload(t, Field::Asize, Ty::U32)?;
        let lim = self.kint(last as i64 - 1);
        self.guard(TOp::Ult, Ty::I64, lim, asize, 0)?;
        let tid = if self.cfg.uvsep {
            self.reg.get(&(tbl.as_ptr() as usize)).copied().unwrap_or(0) as u32
        } else {
            0
        };
        let arr = self.fload_aux(t, Field::Array, Ty::P64, tid)?;
        self.first_store.get_or_insert(self.b.ir.ins.len());
        for j in (0..n).rev() {
            let u = self.kint((last - n + j) as i64); // 0-based index of `t[last - n + j + 1]`
            #[cfg(rustynail_lua54)]
            if !mutants::active("atouch_skip") {
                self.ins(TOp::Atouch, Ty::Nil, t, u)?;
            }
            let aref = self.ins(TOp::Aref, Ty::P64, arr, u)?;
            self.astore(aref, vals[j].0)?;
            if collectable(vals[j].1) {
                self.ins(TOp::Tbar, Ty::I64, t, vals[j].0)?;
            }
        }
        Ok(next)
    }

    /// A key insertion (`luaH_newkey` / rehash) keeps the table at `top` of the running frame while it allocates: the
    /// slots above the frame are scratch in the VM and not modelled (the IR may hold the dead registers of an earlier
    /// callee there, which matters to the lockstep once a caller with a larger frame is current again: N1 made such
    /// recordings possible).
    fn stale_above_frame(&mut self) {
        let f = &self.frames[self.cur_depth];
        let l = f.base_off + f.nslots;
        for slot in l..self.sm.len() {
            self.stale.insert(slot);
        }
    }

    /// `t[key] = val` for an integer key that is not in the array part (or whose slot there is empty), F3: no `__newindex`
    /// (flag guard), then `TSET` = the table's own `set_int` (array growth or hash insertion with the interpreter's
    /// rehash and accounting), the guard `NE %tset, 0` on the instruction's snapshot (0: the helper did nothing, the
    /// memory limit), and the barrier for a collectable value. A nil value is `Insert`.
    fn int_insert(&mut self, tbl: TableRef, t: (Ref, Ty), key: Ref, val: (Ref, Ty)) -> R<()> {
        if val.1 == Ty::Nil {
            return Err(AbortReason::Insert);
        }
        if !mutants::active("newref_no_newindex_guard") {
            self.meta_guard(t.0, tbl, rn_core::meta::Tm::NewIndex)?;
        }
        self.first_store.get_or_insert(self.b.ir.ins.len());
        self.stale_above_frame();
        let r = self
            .b
            .emit_flags(TOp::Tset, Ty::I64, 0, t.0, key, u32::from(val.0))?;
        self.shape_note_insert(tbl);
        self.last_tset = self.b.ir.ins.len();
        if !self.cfg.lockstep {
            self.ls_tabs.push_back(Some(tbl));
        }
        let z = self.kint(0);
        if !mutants::active("newref_ne_guard_skip") {
            self.guard(TOp::Ne, Ty::I64, r, z, 0)?;
        }
        if collectable(val.1) && !mutants::active("hstore_tbar_skip") {
            self.ins(TOp::Tbar, Ty::I64, t.0, val.0)?;
        }
        Ok(())
    }

    /// A1: the inline form of the `NEWREF` of `key` into `tbl`, the table `t` (an IR ref): `Some((aux, image))` when `t` is a `TNEW` of this
    /// trace whose hash part is in the state the recorder tracked since the allocation (nothing but inline insertions touched it, no
    /// `TSET` since, so every run of the trace reaches the same node vector), `aux` = the [`nrplan`] of the insertion and `image` the
    /// hash image the VM's insertion must leave (checked in `sync_newref`).
    #[cold]
    #[inline(never)]
    fn nr_plan(&mut self, t: Ref, tbl: TableRef, key: StrRef) -> Option<(u32, NrImage)> {
        if !self.cfg.nrinline
            || !TraceIr::is_ins(t)
            || self.b.ir.at(t).op != TOp::Tnew
            || self.b.ir.replay.iter().any(|&(r, _)| r == t)
        {
            return None;
        }
        let pos = (t - REF_BIAS) as usize;
        if pos < self.last_tset || tbl.lsizenode() > 3 {
            return None; // (more than 8 nodes: the image of a big table is not worth building at every insertion)
        }
        let cur = tbl.hash_image();
        let tracked = match self.nr_img.get(&t) {
            Some(Some(img)) => img == &cur,
            Some(None) => false,
            None => {
                let n = cur.0.len();
                n > 0
                    && cur
                        .0
                        .iter()
                        .all(|&(kt, kp, nx, ve)| kt == LUA_TNIL && kp == 0 && nx == 0 && ve)
                    && cur.1
                        == if cfg!(rustynail_lua54) || n >= 8 {
                            n
                        } else {
                            0
                        }
            }
        };
        if !tracked {
            return None;
        }
        let plan = tbl.plan_shortstr_insert(key)?;
        let aux = nrplan::encode(&plan)?;
        let mut img = cur;
        plan.apply(&mut img, key.as_ptr() as usize as u64);
        Some((aux, img))
    }

    /// P1: may the `NEWREF` into `t` that is being recorded leave out its `__newindex` guard? Yes when the last `NEWREF` (into the same table
    /// of this trace, with a constant key not starting with `__`) took or skipped it and since then the IR holds only that `NEWREF`, its
    /// `NE` guard, the `HSTORE` into its node, a `TBAR` of the table and pure instructions: none of them sets a metatable, runs code, or
    /// writes a key into any table but that one key (which cannot be `__newindex`, so even a table that is its own metatable gets no
    /// metamethod), so the metatable and the absence of its `__newindex` are what the guard saw. The guard-free run between the
    /// insertions is what lets the pass `presize` group them. (MUTANT `p1_memo_any`: whatever lies in between.)
    fn p1_memo_holds(&self, t: Ref) -> bool {
        let Some((mt, at)) = self.p1_memo else {
            return false;
        };
        if mt != t || at > self.b.ir.ins.len() {
            return false;
        }
        if mutants::active("p1_memo_any") {
            return true;
        }
        let ir = &self.b.ir;
        let on_t = |r: Ref| TraceIr::is_ins(r) && ir.at(r).op == TOp::Newref && ir.at(r).a == t;
        // (exactly one `NEWREF`: the one that set the memo)
        ir.ins[at..].iter().filter(|i| i.op == TOp::Newref).count() == 1
            && ir.ins[at..].iter().all(|i| match i.op {
                TOp::Newref => i.a == t,
                TOp::Ne => on_t(i.a) && !TraceIr::is_ins(i.b) && ir.kval(i.b) == KVal::Int(0),
                TOp::Hstore => on_t(i.a) && i.flags & F_GUARD == 0,
                TOp::Tbar => i.a == t,
                op => i.flags & F_GUARD == 0 && super::presize::pure_op(op),
            })
    }

    /// `t[key] = val` for a short-string key that is **absent** from the hash part of `tbl` (F3): the metatable has no
    /// `__newindex` (TR14 flag guard), `NEWREF` inserts the key through the table's own `set` (class A: 0 and no effect
    /// when the key is present after all or the insertion cannot be done without an error), the guard `NE %newref, 0`
    /// takes the instruction's snapshot, and the value is stored with an unguarded `HSTORE` into the new node
    /// (+ `TBAR`). A nil value is `Insert` (nothing would be inserted).
    fn hash_insert(
        &mut self,
        tbl: TableRef,
        t: (Ref, Ty),
        key: (Ref, StrRef),
        val: (Ref, Ty),
    ) -> R<()> {
        if val.1 == Ty::Nil {
            if !self.cfg.nil_store {
                return Err(AbortReason::Insert);
            }
            // R2: `t.k = nil` for an absent key inserts nothing (`luaH_newkey` ignores a nil value): with no `__newindex` (TR14 guard) and
            // the proof that the key is absent, the instruction has no effect the trace has to reproduce
            self.meta_guard(t.0, tbl, rn_core::meta::Tm::NewIndex)?;
            return self.hash_absent(t.0, tbl, key);
        }
        // `__newindex` absent: no metatable, or a cached "absent" bit (the key is absent, so the table has no raw value)
        // P1: unless the previous insertion into this table took the same guard and nothing that can change the answer came since
        let memo = self.p1_memo_holds(t.0);
        if !mutants::active("newref_no_newindex_guard") {
            if memo {
                // (what the guard would check holds now: the recording's own state)
                if !TableRef::no_tm(tbl.metatable(), rn_core::meta::Tm::NewIndex) {
                    return Err(AbortReason::Metamethod);
                }
            } else {
                self.meta_guard(t.0, tbl, rn_core::meta::Tm::NewIndex)?;
            }
        }
        let memo_at = self.b.ir.ins.len();
        self.first_store.get_or_insert(self.b.ir.ins.len());
        self.stale_above_frame();
        // (an inline insertion plan fixes the node the recorded key lands on: not for a dynamic key)
        let plan = if TraceIr::is_ins(key.0) {
            None
        } else {
            self.nr_plan(t.0, tbl, key.1)
        };
        let n = match plan {
            Some((aux, _)) => self.b.emit(TOp::Newref, Ty::P64, t.0, key.0, aux)?,
            None => self.ins(TOp::Newref, Ty::P64, t.0, key.0)?,
        };
        self.shape_note_insert(tbl);
        let fresh = self.cfg.presize
            && TraceIr::is_ins(t.0)
            && self.b.ir.at(t.0).op == TOp::Tnew
            && !self.b.ir.replay.iter().any(|&(r, _)| r == t.0)
            && ((t.0 - REF_BIAS) as usize) >= self.last_tset;
        if fresh && plan.is_none() && !TraceIr::is_ins(key.0) && TraceIr::is_ins(n) {
            let ix = self.b.ir.presize.len();
            if ix <= nrplan::NOTE_MASK as usize {
                self.b.ir.presize.push(PresizeNote {
                    empty_before: tbl.hash_size() == 0 && tbl.array_size() == 0,
                    after: None,
                });
                self.b.ir.ins[(n - REF_BIAS) as usize].aux = nrplan::NOTE | ix as u32;
                self.p1_pend = Some((ix, tbl));
            }
        }
        // P1: a key that could name a metamethod (`__newindex` when the table is its own metatable) ends the guard-free run
        let dunder =
            key.1.get().as_bytes().starts_with(b"__") && !mutants::active("p1_memo_dunder");
        self.p1_memo = (fresh && !TraceIr::is_ins(key.0) && !dunder).then_some((t.0, memo_at));
        let z = self.kint(0);
        if !mutants::active("newref_ne_guard_skip") {
            self.guard(TOp::Ne, Ty::I64, n, z, 0)?;
        }
        self.newref_keys.push_back(key.1);
        if !self.cfg.lockstep {
            self.ls_tabs.push_back(Some(tbl));
        }
        // BUNDLE-M C1: the hash image the inline insertion leaves is known from the plan (the lockstep's `sync_newref` confirms it against
        // the VM's table when it runs); the next `nr_plan` of this table compares it with the table itself either way
        if !self.cfg.lockstep && !mutants::active("nr_img_record_skip") {
            // (section 136G: without the lockstep the queued image is only dropped by `light_new`: the image moves into `nr_img`, no copy)
            match plan {
                Some((_, img)) => {
                    self.nr_img.insert(t.0, Some(img));
                }
                None => {
                    if TraceIr::is_ins(t.0) {
                        self.nr_img.insert(t.0, None);
                    }
                }
            }
            self.newref_exp.push_back(None);
        } else {
            match &plan {
                _ if mutants::active("nr_img_record_skip") => {}
                Some((_, img)) => {
                    self.nr_img.insert(t.0, Some(img.clone()));
                }
                None => {
                    if TraceIr::is_ins(t.0) {
                        self.nr_img.insert(t.0, None);
                    }
                }
            }
            self.newref_exp.push_back(plan.map(|(_, img)| (t.0, img)));
        }
        self.hstore_val(n, val.0, tbl, key.1)?;
        if collectable(val.1) && !mutants::active("hstore_tbar_skip") {
            self.ins(TOp::Tbar, Ty::I64, t.0, val.0)?;
        }
        Ok(())
    }

    /// The table of `GETTABUP` / `SETTABUP`: upvalue `n` (its `ULOAD`, typed by the value) and the value itself.
    fn upval_table(&mut self, vm: &Vm<'_>, n: usize) -> R<((Ref, Ty), Value)> {
        self.uload(vm, n)
    }

    /// The value operand `RK(C)` of a store.
    fn rk_value(&mut self, vm: &Vm<'_>, i: Instruction) -> R<(Ref, Ty)> {
        if i.k() != 0 {
            let (r, ty, _) = self.kconst(vm, i.c() as usize)?;
            Ok((r, ty))
        } else {
            self.rd(vm, i.c() as usize)
        }
    }

    /// The access path of upvalue `n` of the current frame's closure (`UREF` with the TR15 range guard, or N1: the
    /// root-frame slot the open upvalue points at).
    ///
    /// The range guard covers the **root frame** (`16 * nslots` bytes): an open upvalue points into an *active* frame
    /// of the thread, the frames above the root are created by the trace itself (no `CLOSURE` is recorded, so none can
    /// be the target of an upvalue), and anything below the root base is outside by the unsigned compare.
    ///
    /// N1: an open upvalue that points at slot `s` of the **root frame** (a closure called from the loop captures a
    /// local of the loop's own frame) is the same storage as register `s`, which the trace keeps as an SSA value
    /// (`SlotMap`) and writes back only in snapshots. `ULOAD` / `USTORE` of it would read / write the stack memory behind
    /// the trace's back, so the access is recorded **as the register access** (`rd_slot` / `def_abs`) and the identity
    /// of the pair is guarded: `EQ UVREL(uref), 16 * s` (the closure's upvalue `n` is the one at slot `s`). Any other
    /// closure of the proto (an upvalue elsewhere, or at another slot) fails that guard, or the `UGE` range guard of the
    /// ordinary accesses, and leaves the trace through the snapshot of the instruction. An address inside the frames
    /// above the root's `nslots` (a callee's registers) still aborts `UpvalAlias`.
    ///
    /// Aliasing (P3d): two `(closure, index)` pairs may name one real `UpVal` (closures share upvalues). The IR
    /// addresses upvalues only as `(closure, index)` pairs and `ULOAD` / `USTORE` are never forwarded, CSE'd or
    /// reordered by the recorder, so the trace is memory-correct as emitted; the lockstep / `interp` model keeps one
    /// cell per REAL `UpVal` (`Model::uv_cell`), so a store through one pair is seen through the other. Optimisers
    /// must not treat distinct `(cref, idx)` pairs as disjoint (docs/JIT_TRACE_REF.md, P3d decisions).
    fn uref(&mut self, vm: &Vm<'_>, n: usize) -> R<UvAcc> {
        if n >= vm.cl.nupvalues() {
            return Err(AbortReason::Diverge);
        }
        let at = vm.cl.upval(n).value_ptr() as usize;
        let lo = vm.st.slot_ptr(StkId(vm.root_base)) as usize;
        let sz = std::mem::size_of::<Value>();
        let mut slot = None;
        if at >= lo && at < lo + self.ext.max(self.nslots) * sz {
            // the real upvalue points into the frames of the trace (TR15)
            let off = at - lo;
            if off >= self.nslots * sz || off % sz != 0 {
                return Err(AbortReason::UpvalAlias);
            }
            slot = Some(off / sz);
        }
        let cref = if self.cur_depth > 0 {
            self.frames[self.cur_depth].cref
        } else {
            self.func_ref_load()?
        };
        let kn = self.kint(n as i64);
        // P2 bundle 2: the identity of the real `UpVal` (0 = unknown): two `UREF`s of different identities were different upvalues when recorded
        let uvid = if self.cfg.uvsep {
            let key = vm.cl.upval(n).as_ptr() as usize;
            let next = self.uv_ids.len() as u32 + 1;
            *self.uv_ids.entry(key).or_insert(next)
        } else {
            0
        };
        let u = self.b.emit(TOp::Uref, Ty::P64, cref, kn, uvid)?;
        if let Some(s) = slot {
            let rel = self.ins(TOp::Uvrel, Ty::I64, u, NOREF)?;
            let want = s + usize::from(mutants::active("uvslot_off_by_one"));
            let k = self.kint((want * sz) as i64);
            if !mutants::active("uvslot_guard_skip") {
                self.guard(TOp::Eq, Ty::I64, rel, k, 0)?;
            }
            if mutants::active("uvslot_as_cell") {
                // mutant: the access stays a memory access behind the SSA slot values
                return Ok(UvAcc::Cell(u));
            }
            return Ok(UvAcc::Slot(s));
        }
        if !mutants::active("upval_range_skip") {
            // `UVREL` is the value address relative to the root base; the guard asserts it is outside the frame
            let lim = self.kint((self.nslots * std::mem::size_of::<Value>()) as i64);
            if self.cfg.uvge {
                // section 120A (`uvge`): both in one guard
                self.guard(TOp::Uvge, Ty::I64, u, lim, 0)?;
            } else {
                let rel = self.ins(TOp::Uvrel, Ty::I64, u, NOREF)?;
                self.guard(TOp::Uge, Ty::I64, rel, lim, 0)?;
            }
        }
        Ok(UvAcc::Cell(u))
    }

    /// E5: the entry value of the root frame's register 0 (its `SLOAD`; the recorder reads the slot through `rd`, which emits the same load the
    /// first time). A register 0 that the trace overwrote reads as another ref.
    fn slot0_entry(&mut self) -> R<Ref> {
        let base = self.frames[0].base_off;
        let v = self.sm.cur[base];
        if v != NOREF && TraceIr::is_ins(v) {
            let ins = self.b.ir.at(v);
            if ins.op == TOp::Sload && usize::from(ins.a) == base {
                return Ok(v);
            }
        }
        Ok(NOREF)
    }

    /// E5 (`midfold`, section 35.4): may frame `d` push the callee at `a` natively under the method invariant? Only from the root frame of the
    /// recording, with the callee's register 0 (the first argument) being this frame's own register 0, unchanged: every frame of a region then
    /// has the receiver its checked entry verified.
    fn midfold_recv_ok(&mut self, vm: &Vm<'_>, a: usize, d: usize, nargs: usize) -> R<bool> {
        if mutants::active("midfold_recv_any") {
            return Ok(true);
        }
        let _ = vm;
        if d > 0 || nargs == 0 {
            return Ok(false);
        }
        // (the slot map only, no `rd`: reading a slot here would emit loads and mark it read at the `CALL`, which changes the snapshots of a call
        // that is then inlined instead of pushed)
        let base = self.frames[0].base_off;
        let (s0, recv) = match (self.sm.cur.get(base), self.sm.cur.get(base + a + 1)) {
            (Some(&s0), Some(&r)) => (s0, r),
            _ => return Ok(false),
        };
        Ok(s0 != NOREF && recv == s0 && s0 == self.slot0_entry()?)
    }

    /// E5 (`midfold`, docs/JIT_TRACE.md section 35.4): `SELF A 0 K` of the family's method key in the root frame, whose record-time result is the
    /// running closure: records as the closure's ref (no lookup chain), `R[A+1]` = register 0. Sound because the region's checked entries
    /// verified `lookup(R[0], K) == closure` for every frame of a region, register 0 of the prototype is never written nor captured (the
    /// decision), every push passes its own register 0, and the family admits no store that could change a lookup of `K`.
    fn midfold_self(&mut self, vm: &Vm<'_>, a: usize, b: usize, i: Instruction) -> R<bool> {
        let Some(kidx) = self.cfg.midfold else {
            return Ok(false);
        };
        if b != 0 || (cfg!(rustynail_lua54) && i.k() == 0) {
            return Ok(false);
        }
        let d = self.cur_depth;
        let mut recv_guard = false;
        if d != 0 {
            // Section 75.13 (`mfdeep`): an inlined chain frame called with the root closure's ref (so it runs that very closure) on the root's
            // receiver (checked below: register 0 is the root's entry load): every frame of the region shares that pair, so the fact holds for it
            if !self.cfg.mfdeep
                || !self.frames[d].unr
                || self.func_ref == NOREF
                || self.frames[d].cref != self.func_ref
            {
                // Section 79.4 (`mfside`): any other frame of the root prototype (a side trace's seeded chain frames, whose closure ref and
                // register 0 are slot loads) folds under a guard that its register 0 is the root frame's register 0: the root frame's fact
                // `lookup(R0, K) == root closure` then gives the same closure for it (the lookup depends on the receiver only, and nothing in a
                // region changes a lookup of `K`)
                if !self.cfg.mfside || self.frames[d].proto != self.frames[0].proto {
                    return Ok(false);
                }
                recv_guard = true;
            }
        }
        if i.c() as usize != kidx as usize || a + 1 >= self.frames[d].nslots {
            return Ok(false);
        }
        let Some(key) = vm.k.get(kidx as usize).and_then(|v| v.as_strref()) else {
            return Ok(false);
        };
        // (section 79.4: in a frame that `mfdeep` does not cover the folded value is the ROOT frame's closure, so the record-time lookup must give it,
        // whatever closure frame `d` runs)
        let fv = if recv_guard {
            vm.st.get(StkId(vm.root_base - 1))
        } else {
            vm.st.get(StkId(vm.base - 1))
        };
        if (!recv_guard
            && !fv
                .as_lclosure()
                .is_some_and(|c| c.as_ptr() == vm.cl.as_ptr()))
            || fv.as_lclosure().is_none()
            || !method_lookup_is(vm.st, vm.slot(0), key, &fv)
        {
            return Ok(false);
        }
        if recv_guard {
            // (record time: this frame's register 0 is the root frame's; the frame's closure need not be the root's: the folded value is the
            // root closure, which the lookup gives for that receiver)
            let base0 = self.frames[0].base_off;
            let same = match (vm.slot(0).as_table(), vm.root_slot(base0).as_table()) {
                (Some(x), Some(y)) => x.as_ptr() == y.as_ptr(),
                _ => false,
            };
            if !same {
                return Ok(false);
            }
            let t = self.rd(vm, 0)?;
            let r0 = self.rd_slot(vm, base0)?;
            if t.1 != Ty::Tab || r0.1 != Ty::Tab {
                return Ok(false);
            }
            // (a mutant without this guard was not caught by any program built for it: the frames that reach here in those programs share
            // the root's receiver, chain frames by E5's push rule; the guard stays)
            if t.0 != r0.0 {
                self.guard(TOp::Eq, Ty::I64, t.0, r0.0, 0)?;
            }
            let f = self.func_ref_load()?;
            self.def(a + 1, t.0);
            self.def(a, f);
            self.midfolded = true;
            return Ok(true);
        }
        let t = self.rd(vm, 0)?;
        if t.1 != Ty::Tab || t.0 != self.slot0_entry()? {
            return Ok(false);
        }
        let f = self.func_ref_load()?;
        self.def(a + 1, t.0);
        self.def(a, f);
        self.midfolded = true;
        Ok(true)
    }

    /// Section 75.12 (`mfkeys`): `SELF A 0 K` of another method key of the family in the root frame: the region check verified that the chain from
    /// register 0 finds `K` in the table `T` (as a Lua closure) and the family rule keeps it so, so the method is read as `T[K]` from the constant table
    /// (its shape guards and the value's type guard stay), without the receiver's `HMISS`, the metatable and the `__index` links.
    fn mfkey_self(&mut self, vm: &Vm<'_>, a: usize, b: usize, i: Instruction) -> R<bool> {
        let Some(x) = self.cfg.mfkeys.clone() else {
            return Ok(false);
        };
        if self.cfg.midfold.is_none()
            || b != 0
            || self.cur_depth != 0
            || (cfg!(rustynail_lua54) && i.k() == 0)
        {
            return Ok(false);
        }
        let c = i.c();
        let Some(&(_, kp, tab)) = x.iter().find(|e| e.0 == c) else {
            return Ok(false);
        };
        if a + 1 >= self.frames[0].nslots {
            return Ok(false);
        }
        let Some(key) = vm.k.get(c as usize).and_then(|v| v.as_strref()) else {
            return Ok(false);
        };
        if key.as_ptr() as u64 != kp {
            return Ok(false);
        }
        let Some(recv) = vm.slot(0).as_table() else {
            return Ok(false);
        };
        let idx = vm.st.g().heap.tm_name(rn_core::meta::Tm::Index);
        if !super::cache::extra_found_in(recv, key, idx, tab) {
            return Ok(false);
        }
        let t = self.rd(vm, 0)?;
        if t.1 != Ty::Tab || t.0 != self.slot0_entry()? {
            return Ok(false);
        }
        if self.cfg.mfshare {
            // Section 75.14: the family rule keeps `T[K]` itself unchanged in every family trace (no store or insertion of `K`), so the value loaded
            // by the first lookup of this recording is the value of every later one (mutant `mfshare_any_key`: the first lookup of any key)
            let hit = self
                .mfk_seen
                .iter()
                .find(|e| e.0 == c || mutants::active("mfshare_any_key"))
                .map(|e| e.1);
            if let Some(r) = hit {
                self.def(a + 1, t.0);
                self.def(a, r);
                self.midfolded = true;
                return Ok(true);
            }
        }
        // SAFETY: `extra_found_in` just found the method in the table at `tab` (a live table of the receiver's chain).
        let holder = unsafe { rn_core::table::TableRef::from_raw(tab as *mut _) };
        // Section 79.10 (`mfconst`): the region check fixes `T[K]` to the closure seen at the decision: when it is that closure now, it is a constant
        // (held by identity: its collection flushes the trace, section 77.3's registration)
        let fixed = self
            .cfg
            .mfconst
            .as_ref()
            .and_then(|v| v.iter().find(|e| e.0 == c).map(|e| e.1));
        if let Some(want) = fixed {
            let v = holder.get_short_str(key);
            if let Some(cl) = v.as_lclosure().filter(|cl| cl.as_ptr() as u64 == want) {
                let ca = cl.as_ptr() as usize;
                self.touch(&v)?;
                let k = self.b.ir.konst(KVal::Ptr(ca as u64, PtrKind::LClosure));
                let r = self.b.emit(TOp::Kptr, Ty::Lcf, k, NOREF, 0)?;
                self.uvk_known.push((r, ca));
                if !self.uvk_cl.contains(&ca) {
                    self.uvk_cl.push(ca);
                }
                self.uvk_used = true;
                self.mfk_seen.push((c, r));
                self.def(a + 1, t.0);
                self.def(a, r);
                self.midfolded = true;
                return Ok(true);
            }
        }
        let kref = self.field_key(vm, c as usize)?;
        self.touch(&Value::table(holder))?;
        let kt = self.b.ir.konst(KVal::Ptr(tab, PtrKind::Raw));
        let mr = self.b.emit(TOp::Kptr, Ty::Tab, kt, NOREF, 0)?;
        let r = self.hash_get_chain(vm, holder, mr, kref)?;
        if r == NOREF {
            return Err(AbortReason::Diverge);
        }
        self.mfk_seen.push((c, r));
        self.def(a + 1, t.0);
        self.def(a, r);
        self.midfolded = true;
        Ok(true)
    }

    /// The ref of the root frame's closure (`SLOAD` of the function slot, emitted once).
    fn func_ref_load(&mut self) -> R<Ref> {
        if self.func_ref == NOREF {
            self.func_ref = self.b.emit_raw(Ins {
                op: TOp::Sload,
                t: Ty::Lcf,
                flags: 0,
                a: FUNC_SLOT,
                b: 0,
                prev: NOREF,
                aux: 0,
            })?;
        }
        Ok(self.func_ref)
    }

    /// E2 (`idfold`, docs/JIT_TRACE.md section 34.3): `GETUPVAL` of the family's self upvalue `n` in a frame that runs the region's closure (the
    /// root frame, or a frame whose closure ref is the root's: identity-guarded) whose value is that closure: the closure's ref, with no `UREF`,
    /// TR15 range guard or `ULOAD`. Sound because the region's checked entries verified `upvalue n == closure` and nothing inside a region can
    /// change it (no code outside the family's traces runs, and the family admits no upvalue store: section 34.3).
    fn idfold_uload(&mut self, vm: &Vm<'_>, n: usize) -> R<Option<((Ref, Ty), Value)>> {
        let Some(fu) = self.cfg.idfold else {
            return Ok(None);
        };
        if usize::from(fu) != n || n >= vm.cl.nupvalues() {
            return Ok(None);
        }
        let v = vm.cl.upval(n).get();
        if !v
            .as_lclosure()
            .is_some_and(|c| c.as_ptr() == vm.cl.as_ptr())
        {
            return Ok(None);
        }
        // (an address inside the trace's frames never holds the self upvalue: refuse rather than argue)
        let at = vm.cl.upval(n).value_ptr() as usize;
        let lo = vm.st.slot_ptr(StkId(vm.root_base)) as usize;
        if at >= lo && at < lo + self.ext.max(self.nslots) * std::mem::size_of::<Value>() {
            return Ok(None);
        }
        let d = self.cur_depth;
        let r = if d == 0 {
            self.func_ref_load()?
        } else if self.func_ref != NOREF && self.frames[d].cref == self.func_ref {
            self.func_ref
        } else {
            return Ok(None);
        };
        self.idfolded = true;
        Ok(Some(((r, Ty::Lcf), v)))
    }

    /// Section 77.3 (`uvk`, docs/JIT_TRACE.md section 77.3): `GETUPVAL` of an upvalue the compiler marked read-only (`UpvalDesc::ro`) is the value
    /// the closure sees now, as a constant, once the trace holds the frame's closure by identity. Sound because (a) the closure is the recorded
    /// one: its ref is guarded `EQREF closure, KPTR(address)` (once per closure ref; a ref that is itself such a constant needs none), and the
    /// address cannot be reused by another closure while the trace exists (the collection of a closure registered at install flushes its
    /// traces, `cache::uvk_closure_freed`; a collection during the recording aborts it through the watch list); (b) its upvalue `n` is the
    /// recorded cell: only `debug.upvaluejoin` / `lua_upvaluejoin` replaces a cell, and that flushes (`jit_hooks::upval_changed`); (c) the cell's
    /// value is the recorded one: the variable is never assigned after its initialisation (the compiler's mark) and every write outside the
    /// language (`debug.setupvalue`, `debug.setlocal`, the C API) flushes; a closure always captures the variable after its initialisation.
    /// Collectable constants (closures, tables, strings) are reachable from the guarded closure's cells, so they live as long as the trace.
    fn uvk_uload(&mut self, vm: &Vm<'_>, n: usize) -> R<Option<((Ref, Ty), Value)>> {
        if self.cfg.uvk & 1 == 0
            || n >= vm.cl.nupvalues()
            || (self.cfg.uvk & 2 != 0 && self.cur_depth == 0)
            || (self.cfg.uvk & 4 != 0 && self.cfg.side.is_some())
        {
            return Ok(None);
        }
        let p = vm.cl.proto();
        if !p.upvalue_descs().get(n).is_some_and(|u| u.ro) && !mutants::active("uvk_any_upvalue") {
            return Ok(None);
        }
        let v = vm.cl.upval(n).get();
        let Some(ty) = ty_of_value(&v) else {
            return Ok(None);
        };
        if !matches!(
            ty,
            Ty::Int
                | Ty::Num
                | Ty::Nil
                | Ty::False
                | Ty::True
                | Ty::Lfn
                | Ty::Lcf
                | Ty::Tab
                | Ty::ShrStr
        ) {
            return Ok(None);
        }
        let d = self.cur_depth;
        if let Some(c) = v.as_lclosure() {
            // (a closure of a prototype on the frame stack: a recursion, whose shape rules (E1 / E2) want the upvalue load)
            let pk = &*c.proto() as *const Proto as usize;
            if self.frames[..=d].iter().any(|f| f.proto == pk) {
                return Ok(None);
            }
        }
        let cref = if d > 0 {
            self.frames[d].cref
        } else {
            self.func_ref_load()?
        };
        if cref == NOREF {
            return Ok(None);
        }
        let addr = vm.cl.as_ptr() as usize;
        match self.uvk_known.iter().find(|e| e.0 == cref) {
            Some(e) if e.1 == addr => {}
            Some(_) => return Ok(None),
            None => {
                // (a new identity guard only for a prototype instantiated once so far: closures of a prototype made again and again, or
                // made anew after a collection, would fail the guard or flush the trace at their collection; a performance rule only)
                if p.jitinst.get() > 1 || (self.cfg.uvk & 8 != 0 && !vm.cl.mainmade()) {
                    return Ok(None);
                }
                let k = self.b.ir.konst(KVal::Ptr(addr as u64, PtrKind::LClosure));
                if !mutants::active("uvk_ident_skip") {
                    self.entry_guard(TOp::Eqref, Ty::I64, cref, k, 0)?;
                }
                self.uvk_known.push((cref, addr));
                self.uvk_cl.push(addr);
            }
        }
        self.touch(&v)?;
        let kptr = |s: &mut Self, bits: u64, kind: PtrKind, t: Ty| -> R<Ref> {
            let a = s.b.ir.konst(KVal::Ptr(bits, kind));
            Ok(s.b.emit(TOp::Kptr, t, a, NOREF, 0)?)
        };
        let r = match ty {
            Ty::Int => self.kint(v.as_int().unwrap_or(0)),
            Ty::Num => self.b.ir.knum(v.as_float().unwrap_or(0.0)),
            Ty::Nil | Ty::False | Ty::True => self.b.ir.konst(KVal::Pri(ty)),
            Ty::Lfn => self
                .b
                .ir
                .konst(KVal::Ptr(payload_bits(&v, ty), PtrKind::Builtin)),
            Ty::Lcf => {
                let c = v.as_lclosure().expect("closure tag");
                let ca = c.as_ptr() as usize;
                let r = kptr(self, ca as u64, PtrKind::LClosure, Ty::Lcf)?;
                self.uvk_known.push((r, ca));
                r
            }
            Ty::Tab => kptr(self, payload_bits(&v, ty), PtrKind::Raw, Ty::Tab)?,
            _ => kptr(self, payload_bits(&v, ty), PtrKind::Raw, Ty::ShrStr)?,
        };
        self.uvk_used = true;
        Ok(Some(((r, ty), v)))
    }

    /// Section 77.3: does the trace hold `r` by identity as the closure at `addr`?
    fn uvk_holds(&self, r: Ref, addr: usize) -> bool {
        r != NOREF && self.uvk_known.iter().any(|e| e.0 == r && e.1 == addr)
    }

    /// Whether upvalue `n` of the current closure is an open upvalue at a slot of the root frame (N1; no emission).
    fn uv_is_slot(&self, vm: &Vm<'_>, n: usize) -> bool {
        n < vm.cl.nupvalues() && self.in_root_frame(vm.cl.upval(n).value_ptr() as usize)
    }

    /// Whether `at` is the address of a slot of the root frame (`0 .. nslots`).
    fn in_root_frame(&self, at: usize) -> bool {
        at >= self.root_ptr && at < self.root_ptr + self.nslots * std::mem::size_of::<Value>()
    }

    /// `GETUPVAL`-style read of upvalue `n`: the value ref and type (typed by the VM's current value for a cell; a slot
    /// alias reads the register).
    fn uload(&mut self, vm: &Vm<'_>, n: usize) -> R<((Ref, Ty), Value)> {
        if let Some(r) = self.idfold_uload(vm, n)? {
            return Ok(r);
        }
        if let Some(r) = self.uvk_uload(vm, n)? {
            return Ok(r);
        }
        let acc = self.uref(vm, n)?;
        let v = vm.cl.upval(n).get();
        match acc {
            UvAcc::Slot(s) => Ok((self.rd_slot(vm, s)?, v)),
            UvAcc::Cell(u) => {
                let ty = ty_of_value(&v).ok_or_else(|| self.nyi())?;
                self.touch(&v)?;
                let r = self.guard(TOp::Uload, ty, u, NOREF, 1)?;
                Ok(((r, ty), v))
            }
        }
    }

    /// K3: a side recording that reached the loop head of a callee frame with a root trace after fewer than `sidemin` bytecodes does not link (a
    /// side that ends at once behind a hop is dearer than tier 1) and does not abort `SideShort` either: it goes on through the loop like at a
    /// head without a trace (the callee's loop is unrolled per recording, `loopunroll`). The exit it hangs off would otherwise stay in tier 1 for
    /// the rest of the loop.
    fn frame_link_short(&self) -> bool {
        if mutants::active("frame_short_aborts") {
            return false;
        }
        let n: u32 = self.cost.iter().sum();
        let min = self.cfg.side.as_ref().map_or(0, |s| s.min_len);
        n < min
            && self.cfg.loop_unroll != 0
            && self.inl_back.get() < self.cfg.loop_unroll
            && !mutants::active("side_short_ignored")
    }

    /// R2: a side recording of a function-entry family with native recursion (`recany`) crosses the back edge of a `for` loop of the root
    /// frame to an untraced head (up to `loop_unroll` per recording) instead of aborting `SideUntraced`.
    fn side_unroll(&self) -> bool {
        self.cfg.side.is_some() && self.cfg.rec_any && self.cfg.rec_conts && self.cfg.fn_root
    }

    /// Section 131B.1 (`retf` bit 13): the recording popped its root frame (`RETF`) and runs in the caller's frame (depth 0 of the last segment).
    /// R2's unrolling (`side_unroll`) is meant for the loops of the side trace's own recursive function; a loop of the caller crossed after a pop
    /// took over the caller's iterations instead (nbody: `advance`'s side trace ran the main chunk's `for` and the next `advance` call up to its
    /// inner loop's root, ending in a frame-linking exit at every call, so the main chunk's loop never got its root: +58 % instructions). With the
    /// bit the caller's untraced loop head ends the recording with the stitching exit (N3a) and the head gets its own root.
    fn caller_loop_after_pop(&self, depth: usize) -> bool {
        self.cfg.retf & 8192 != 0
            && !self.segs.is_empty()
            && depth == 0
            && !mutants::active("retf_caller_unroll")
    }

    /// R2: the recording is a continuation root of the root frame (depth 0) that may cross the back edge of a `for` loop of that frame.
    fn cont_unroll(&self) -> bool {
        // (section 78.1: a generic continuation root links at the traced loop heads of its frame instead)
        self.cfg.rec_cont && self.cfg.rec_any && self.cfg.side.is_none() && !self.cfg.cont_gen
    }

    /// May the callee loop at head `t` of the current frame be unrolled (false: its site is blocked, see [`la_block`])? Notes the site for the
    /// trace this recording becomes (`last_la_sites`).
    fn loop_any_charge(&self, t: usize) -> bool {
        let site = (self.frames[self.cur_depth].proto as usize, t);
        if self.la_seen.borrow().contains(&site) {
            return true;
        }
        if LOOP_ANY.with(|m| m.borrow().contains(&site)) {
            return false;
        }
        self.la_seen.borrow_mut().push(site);
        true
    }

    /// Classifies a taken branch to `target` from `idx`: backward edges close the loop only at `H` of the root frame;
    /// inside an inlined frame every backward edge is an inner loop.
    fn target(&self, idx: usize, target: isize) -> R<usize> {
        if target < 0 || target as usize >= self.cur_len {
            return Err(AbortReason::Diverge);
        }
        let t = target as usize;
        if t <= idx {
            if self.cur_depth > 0 && self.back_ok == Some(t as u32) {
                // section 86.3: the next step, at the traced head, links
                self.back_link.set(Some((self.cur_depth, t as u32)));
                return Ok(t);
            }
            if self.cur_depth > 0 {
                // P-E: a loop of an inlined callee is unrolled (each iteration recorded) up to `loop_unroll` backward edges
                // per recording; beyond that it is the inner loop the prototype always aborted on
                // (only a counted `for` whose `FORPREP` was recorded with constant bounds: see `forprep`)
                let gfor_only = self.cfg.gfor_inl
                    && (self.cur_op == OpCode::Tforcall as u8
                        || self.cur_op == OpCode::Tforprep as u8);
                // M1: any other backward edge (a `while` / `repeat` of the callee: its exit is a guarded branch), within the per-site budget
                let any_edge = self.cur_op != OpCode::Forloop as u8 && !gfor_only;
                let gfor_back =
                    gfor_only || (self.cfg.loop_any && (!any_edge || self.loop_any_charge(t)));
                if self.cfg.loop_unroll == 0
                    || (self.cur_op != OpCode::Forloop as u8 && !gfor_back)
                    || self.inl_back.get() >= self.cfg.loop_unroll
                {
                    return Err(AbortReason::InnerLoop);
                }
                self.inl_back.set(self.inl_back.get() + 1);
                return Ok(t);
            }
            if self.cont_unroll() {
                // R2: a continuation root crosses the back edge of a loop of the root frame (`for` loops: the next iteration is
                // recorded) up to `loop_unroll` per recording, like the loop of an inlined callee
                if self.cur_op != OpCode::Forloop as u8
                    || self.inl_back.get() >= self.cfg.loop_unroll
                {
                    return Err(AbortReason::InnerLoop);
                }
                self.inl_back.set(self.inl_back.get() + 1);
                return Ok(t);
            }
            if self.side_unroll()
                && self.cur_op == OpCode::Forloop as u8
                && !self.caller_loop_after_pop(self.cur_depth)
            {
                if self.inl_back.get() >= self.cfg.loop_unroll {
                    return Err(AbortReason::InnerLoop);
                }
                self.inl_back.set(self.inl_back.get() + 1);
                return Ok(t);
            }
            if self.cfg.side.is_some() || (self.cfg.nest.is_some() && t as u32 != self.head) {
                // F2a: the next step decides (a head with a trace links, anything else aborts)
                return Ok(t);
            }
            if t as u32 != self.head {
                return Err(if t as u32 > self.head {
                    AbortReason::InnerLoop
                } else {
                    AbortReason::LeaveLoop
                });
            }
        }
        Ok(t)
    }

    /// The conditional-jump follower: where control goes after a compare / test with outcome `cond` and flag `k`.
    fn cond_next(&self, vm: &Vm<'_>, idx: usize, i: Instruction, cond: bool) -> R<usize> {
        if (u32::from(cond)) != i.k() {
            return Ok(idx + 2);
        }
        let ni = Instruction(*vm.code.get(idx + 1).ok_or(AbortReason::Diverge)?);
        if ni.opcode_raw() != OpCode::Jmp as u8 {
            return Err(AbortReason::Diverge);
        }
        self.target(idx, idx as isize + 2 + ni.sj() as isize)
    }
}

/// How an upvalue is accessed (see [`Rec::uref`]).
#[derive(Clone, Copy)]
enum UvAcc {
    /// The `UREF` of the `(closure, index)` pair: `ULOAD` / `USTORE`.
    Cell(Ref),
    /// N1: the root-frame slot the open upvalue points at.
    Slot(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ar {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Idiv,
    Mod,
    Band,
    Bor,
    Bxor,
    Shl,
    Shr,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cmp {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Rec {
    /// Records the instruction at `idx` (the VM has not executed it yet) and returns the index of its successor.
    fn record_one(&mut self, vm: &Vm<'_>, idx: usize) -> R<usize> {
        let i = Instruction(vm.code[idx]);
        self.cur_op = i.opcode_raw();
        let op = i.opcode().ok_or(AbortReason::Nyi(i.opcode_raw()))?;
        let a = i.a() as usize;
        let b = i.b() as usize;
        let next = idx + 1;
        use OpCode as O;
        // section 108.1: the instructions that take dynamic numbers as they are (every other reader guards their kind, `rd_slot`)
        self.dok = !self.dk.is_empty()
            && match op {
                O::Move
                | O::Add
                | O::Sub
                | O::Mul
                | O::Div
                | O::Pow
                | O::Addk
                | O::Subk
                | O::Mulk
                | O::Divk
                | O::Powk
                | O::Addi
                | O::Unm
                | O::Eq
                | O::Lt
                | O::Le
                | O::Eqk
                | O::Eqi
                | O::Lti
                | O::Lei
                | O::Gti
                | O::Gei
                | O::Setfield
                | O::Return
                | O::Return0
                | O::Return1 => true,
                O::Call | O::Tailcall => vm.slot(a).as_lclosure().is_some(),
                _ => false,
            };
        // N3: an arithmetic instruction with a table operand is followed (when it fails) by the `MMBIN*` that calls the metamethod
        if self.cfg.mm
            && matches!(
                op,
                O::Add
                    | O::Sub
                    | O::Mul
                    | O::Mod
                    | O::Idiv
                    | O::Div
                    | O::Pow
                    | O::Band
                    | O::Bor
                    | O::Bxor
                    | O::Shl
                    | O::Shr
                    | O::Addk
                    | O::Subk
                    | O::Mulk
                    | O::Modk
                    | O::Idivk
                    | O::Divk
                    | O::Powk
                    | O::Bandk
                    | O::Bork
                    | O::Bxork
                    | O::Addi
                    | O::Shli
                    | O::Shri
            )
            && Self::mm_pair_has_table(vm, idx)
        {
            return self.mm_arith(vm, idx);
        }
        match op {
            O::Mmbin | O::Mmbini | O::Mmbink => {
                let c = self.mm_bridge.take().ok_or(AbortReason::Diverge)?;
                let func_local = self.frames[self.cur_depth].nslots;
                self.mm_push(vm, idx, func_local, c, 1)
            }
            O::Move => {
                let (r, _) = self.rd(vm, b)?;
                self.def(a, r);
                Ok(next)
            }
            O::Loadi => {
                let r = self.kint(i64::from(i.sbx()));
                self.def(a, r);
                Ok(next)
            }
            O::Loadf => {
                let r = self.b.ir.knum(f64::from(i.sbx()));
                self.def(a, r);
                Ok(next)
            }
            O::Loadk => {
                let (r, _, _) = self.kconst(vm, i.bx() as usize)?;
                self.def(a, r);
                Ok(next)
            }
            O::Loadfalse | O::Lfalseskip | O::Loadtrue => {
                let t = if op == O::Loadtrue {
                    Ty::True
                } else {
                    Ty::False
                };
                let r = self.b.ir.konst(KVal::Pri(t));
                self.def(a, r);
                Ok(if op == O::Lfalseskip { idx + 2 } else { next })
            }
            O::Loadnil => {
                let r = self.b.ir.konst(KVal::Pri(Ty::Nil));
                for n in 0..=b {
                    if a + n >= self.frames[self.cur_depth].nslots {
                        return Err(AbortReason::Diverge);
                    }
                    self.def(a + n, r);
                }
                Ok(next)
            }
            O::Getupval => {
                let (r, _) = self.uload(vm, b)?;
                self.def(a, r.0);
                Ok(next)
            }
            O::Setupval => {
                let (v, t) = self.rd(vm, a)?;
                // BUNDLE-V V2 (`upbar`): the upvalue barrier of a collectable value stored into a real upvalue cell is `TBAR(uref, v)` with `aux` 1 (below)
                if collectable(t) && !self.uv_is_slot(vm, b) && self.cfg.upbar == 0 {
                    return Err(self.nyi()); // needs the upvalue barrier (TR10)
                }
                let acc = self.uref(vm, b)?;
                match acc {
                    UvAcc::Slot(s) => {
                        // N1: the register itself (no upvalue barrier: a stack slot)
                        if !mutants::active("uvslot_store_skip") {
                            self.def_abs(s, v);
                        }
                    }
                    UvAcc::Cell(u) => {
                        // N3a (R4): an open upvalue below the root frame is a slot of a caller
                        if self.cfg.retf & 1 != 0
                            && vm.cl.upval(b).is_open()
                            && (vm.cl.upval(b).value_ptr() as usize) < self.root_ptr
                        {
                            let at = vm.cl.upval(b).value_ptr() as usize;
                            // (an open upvalue of another coroutine's stack lies elsewhere: its index is out of range of every caller)
                            if let Some(d) = at.checked_sub(vm.st.slot_ptr(StkId(0)) as usize) {
                                let idx = d / std::mem::size_of::<Value>();
                                if !self.uv_below_stores.contains(&idx) {
                                    self.uv_below_stores.push(idx);
                                }
                            }
                        }
                        self.first_store.get_or_insert(self.b.ir.ins.len());
                        self.ins(TOp::Ustore, Ty::I64, u, v)?;
                        if collectable(t) && self.cfg.upbar != 0 && !mutants::active("upbar_skip") {
                            // (`luaC_barrier(uv, v)`: forward barrier on the UpVal object when it is black and the value white; `aux` 1 = upvalue)
                            self.b.emit(TOp::Tbar, Ty::I64, u, v, 1)?;
                        }
                        self.ups_dirty = true;
                    }
                }
                Ok(next)
            }
            O::Geti => {
                let t = self.rd(vm, b)?;
                let key = i64::from(i.c());
                let kr = self.kint(key);
                let r = self.array_get(vm, t, b, kr, key)?;
                if r == NOREF {
                    return self.mm_push_pending(vm, idx, a, true);
                }
                self.def(a, r);
                Ok(next)
            }
            O::Gettable => {
                let t = self.rd(vm, b)?;
                let c = i.c() as usize;
                let (kref, kty) = self.rd(vm, c)?;
                let r = if kty == Ty::ShrStr {
                    let key = self.reg_key_any(vm, c, kref, &vm.slot(b), t.1)?;
                    self.hash_get(vm, &vm.slot(b), t, key)?
                } else if self.cfg.objkey & 1 != 0 && Self::obj_key_ty(kty) {
                    self.obj_get(&vm.slot(b), t, kref, &vm.slot(c))?
                } else {
                    let (kr, key) = self.int_key(vm, c)?;
                    self.array_get_k(vm, t, b, kr, key, kref)?
                };
                if r == NOREF {
                    return self.mm_push_pending(vm, idx, a, true);
                }
                self.def(a, r);
                Ok(next)
            }
            O::Seti | O::Settable => {
                let t = self.rd(vm, a)?;
                if op == O::Settable && self.rd(vm, b)?.1 == Ty::ShrStr {
                    let (kref, _) = self.rd(vm, b)?;
                    let key = self.reg_key_any(vm, b, kref, &vm.slot(a), t.1)?;
                    let val = self.rk_value(vm, i)?;
                    self.hash_set(vm, &vm.slot(a), t, key, val)?;
                    if self.mm_pending.is_some() {
                        return self.mm_push_pending(vm, idx, a, false);
                    }
                    return Ok(next);
                }
                if op == O::Settable && self.cfg.objkey & 2 != 0 {
                    let (kref, kty) = self.rd(vm, b)?;
                    if Self::obj_key_ty(kty) {
                        let val = self.rk_value(vm, i)?;
                        self.obj_set(&vm.slot(a), t, kref, &vm.slot(b), val)?;
                        return Ok(next);
                    }
                }
                let (kr, key) = if op == O::Seti {
                    (self.kint(i64::from(i.b())), i64::from(i.b()))
                } else {
                    self.int_key(vm, b)?
                };
                let val = self.rk_value(vm, i)?;
                self.array_set(vm, t, a, kr, key, val)?;
                if self.mm_pending.is_some() {
                    return self.mm_push_pending(vm, idx, a, false);
                }
                Ok(next)
            }
            O::Getfield => {
                if rn_core::jit_hooks::recfast_bits() & 8 != 0 {
                    if let Some(()) = self.getfield_fast(vm, i, a, b)? {
                        return Ok(next);
                    }
                }
                let t = self.rd(vm, b)?;
                let key = self.field_key(vm, i.c() as usize)?;
                let r = self.hash_get(vm, &vm.slot(b), t, key)?;
                if r == NOREF {
                    return self.mm_push_pending(vm, idx, a, true);
                }
                self.def(a, r);
                Ok(next)
            }
            O::Gettabup => {
                let (t, tv) = self.upval_table(vm, b)?;
                let key = self.field_key(vm, i.c() as usize)?;
                let r = self.hash_get(vm, &tv, t, key)?;
                if r == NOREF {
                    return self.mm_push_pending(vm, idx, a, true);
                }
                self.def(a, r);
                Ok(next)
            }
            O::SelfOp => {
                if self.midfold_self(vm, a, b, i)? {
                    return Ok(next);
                }
                if self.mfkey_self(vm, a, b, i)? {
                    return Ok(next);
                }
                let t = self.rd(vm, b)?;
                let c = i.c() as usize;
                // 5.5: the key is `K[C]`; 5.4: `RK(C)`, a register when `k` is clear
                let key = if !cfg!(rustynail_lua54) || i.k() != 0 {
                    self.field_key(vm, c)?
                } else {
                    let (kref, kty) = self.rd(vm, c)?;
                    if kty != Ty::ShrStr {
                        return Err(AbortReason::Metamethod);
                    }
                    self.reg_key(vm, c, kref)?
                };
                if a + 1 >= self.frames[self.cur_depth].nslots {
                    return Err(AbortReason::Diverge);
                }
                if matches!(t.1, Ty::ShrStr | Ty::LngStr) {
                    // P-V: `s:method`: a guarded constant resolution through the string metatable (no helper call)
                    let r = self.string_method(vm, key)?;
                    self.def(a + 1, t.0);
                    self.def(a, r);
                    return Ok(next);
                }
                let r = self.hash_get(vm, &vm.slot(b), t, key)?;
                self.def(a + 1, t.0);
                if r == NOREF {
                    return self.mm_push_pending(vm, idx, a, true);
                }
                self.def(a, r);
                Ok(next)
            }
            O::Setfield => {
                let t = self.rd(vm, a)?;
                let key = self.field_key(vm, b)?;
                let val = self.rk_value(vm, i)?;
                // (section 108.1: the recorded value, for a store that must guard the kind of a dynamic number)
                self.dsv = (i.k() == 0).then(|| vm.slot(i.c() as usize));
                self.hash_set(vm, &vm.slot(a), t, key, val)?;
                if self.mm_pending.is_some() {
                    return self.mm_push_pending(vm, idx, a, false);
                }
                Ok(next)
            }
            O::Settabup => {
                let (t, tv) = self.upval_table(vm, a)?;
                let key = self.field_key(vm, b)?;
                let val = self.rk_value(vm, i)?;
                self.hash_set(vm, &tv, t, key, val)?;
                if self.mm_pending.is_some() {
                    return self.mm_push_pending(vm, idx, a, false);
                }
                Ok(next)
            }
            // ---- arithmetic ----
            O::Add
            | O::Sub
            | O::Mul
            | O::Mod
            | O::Idiv
            | O::Div
            | O::Pow
            | O::Band
            | O::Bor
            | O::Bxor
            | O::Shl
            | O::Shr => {
                let w = match op {
                    O::Add => Ar::Add,
                    O::Sub => Ar::Sub,
                    O::Mul => Ar::Mul,
                    O::Mod => Ar::Mod,
                    O::Idiv => Ar::Idiv,
                    O::Div => Ar::Div,
                    O::Pow => Ar::Pow,
                    O::Band => Ar::Band,
                    O::Bor => Ar::Bor,
                    O::Bxor => Ar::Bxor,
                    O::Shl => Ar::Shl,
                    _ => Ar::Shr,
                };
                // Polymorphic no-op `a = a + 0` / `a = a - 0`: when `a` has not been loaded into SSA yet and the RHS is
                // statically integer `0`, guard that `a` is an integer or a float != -0.0 instead of pinning `a` to `Int`
                // (avoids entry-guard failures and unpeeled preludes when an accumulator like `local g = 0` turns float).
                if matches!(w, Ar::Add | Ar::Sub)
                    && a == b
                    && self.cur_depth == 0
                    && self.segs.is_empty()
                {
                    let c = i.c() as usize;
                    let f = &self.frames[0];
                    let (sa, sc) = (f.base_off + a, f.base_off + c);
                    if a < f.nslots
                        && c < f.nslots
                        && sa < self.sm.len()
                        && sc < self.sm.len()
                        && sa < u16::MAX as usize
                        && self.sm.cur[sa] == NOREF
                        && self.sm.cur[sc] != NOREF
                        && self.b.ir.as_int(self.sm.cur[sc]) == Some(0)
                    {
                        let vx = vm.slot(b);
                        let ok = vx.tag() == LUA_VNUMINT
                            || (vx.tag() == LUA_VNUMFLT
                                && vx
                                    .as_float()
                                    .is_some_and(|v| v.to_bits() != 0x8000_0000_0000_0000));
                        if ok {
                            self.guard(
                                TOp::Sload,
                                Ty::Nil,
                                sa as Ref,
                                NOREF,
                                1 | SLOAD_LAZY | SLOAD_ANYNUM,
                            )?;
                            return Ok(idx + 2);
                        }
                    }
                }
                let x = self.rd(vm, b)?;
                let y = self.rd(vm, i.c() as usize)?;
                let (vx, vy) = (vm.slot(b), vm.slot(i.c() as usize));
                let (r, _) = self.arith(w, x, y, &vx, &vy)?;
                self.def(a, r);
                Ok(idx + 2)
            }
            O::Addk
            | O::Subk
            | O::Mulk
            | O::Modk
            | O::Idivk
            | O::Divk
            | O::Powk
            | O::Bandk
            | O::Bork
            | O::Bxork => {
                let w = match op {
                    O::Addk => Ar::Add,
                    O::Subk => Ar::Sub,
                    O::Mulk => Ar::Mul,
                    O::Modk => Ar::Mod,
                    O::Idivk => Ar::Idiv,
                    O::Divk => Ar::Div,
                    O::Powk => Ar::Pow,
                    O::Bandk => Ar::Band,
                    O::Bork => Ar::Bor,
                    _ => Ar::Bxor,
                };
                let x = self.rd(vm, b)?;
                let vx = vm.slot(b);
                let (kr, kt, vy) = self.kconst(vm, i.c() as usize)?;
                let (r, _) = self.arith(w, x, (kr, kt), &vx, &vy)?;
                self.def(a, r);
                Ok(idx + 2)
            }
            O::Addi => {
                let x = self.rd(vm, b)?;
                let vx = vm.slot(b);
                let (kr, kt, vy) = self.imm(i64::from(i.sc()));
                let (r, _) = self.arith(Ar::Add, x, (kr, kt), &vx, &vy)?;
                self.def(a, r);
                Ok(idx + 2)
            }
            O::Shli => {
                // R[A] := sC << R[B]
                let (kr, kt, vx) = self.imm(i64::from(i.sc()));
                let y = self.rd(vm, b)?;
                let vy = vm.slot(b);
                let (r, _) = self.arith(Ar::Shl, (kr, kt), y, &vx, &vy)?;
                self.def(a, r);
                Ok(idx + 2)
            }
            O::Shri => {
                // R[A] := R[B] >> sC
                let x = self.rd(vm, b)?;
                let vx = vm.slot(b);
                let (kr, kt, vy) = self.imm(i64::from(i.sc()));
                let (r, _) = self.arith(Ar::Shr, x, (kr, kt), &vx, &vy)?;
                self.def(a, r);
                Ok(idx + 2)
            }
            O::Unm => {
                let (x, t) = self.rd(vm, b)?;
                if self.cfg.mm && t == Ty::Tab {
                    return self.mm_unary(vm, idx, Tm::Unm, x, a, b);
                }
                let r = match t {
                    Ty::Int => self.ins(TOp::Neg, Ty::Int, x, NOREF)?,
                    Ty::Num if self.dk.contains_key(&x) => {
                        // section 108.1: the negation of a dynamic number keeps its kind (`-0` of an integer is `+0.0`)
                        // (section 108.1: `-0` of an integer may be `-0.0`: marked, normalised where it matters)
                        let (k, l) = self.dk[&x];
                        let f = self.ins(TOp::Fneg, Ty::Num, x, NOREF)?;
                        let f = self.dmark(f, k, l)?;
                        self.dnz.insert(f);
                        f
                    }
                    Ty::Num => self.ins(TOp::Fneg, Ty::Num, x, NOREF)?,
                    _ => return Err(self.non_number(t, Ty::Int)),
                };
                self.def(a, r);
                Ok(next)
            }
            O::Bnot => {
                let (x, t) = self.rd(vm, b)?;
                if self.cfg.mm && t == Ty::Tab {
                    return self.mm_unary(vm, idx, Tm::BNot, x, a, b);
                }
                if !matches!(t, Ty::Int | Ty::Num) {
                    return Err(self.non_number(t, Ty::Int));
                }
                let xi = self.int_of(x, t, &vm.slot(b))?;
                let r = self.ins(TOp::Bnot, Ty::Int, xi, NOREF)?;
                self.def(a, r);
                Ok(next)
            }
            O::Not => {
                let (_, t) = self.rd(vm, b)?;
                let r = self
                    .b
                    .ir
                    .konst(KVal::Pri(if falsy(t) { Ty::True } else { Ty::False }));
                self.def(a, r);
                Ok(next)
            }
            // ---- control ----
            O::Jmp => self.target(idx, idx as isize + 1 + i.sj() as isize),
            O::Eq | O::Lt | O::Le => {
                let x = self.rd(vm, a)?;
                let y = self.rd(vm, b)?;
                if self.cfg.mm {
                    if op == O::Eq && x.1 == Ty::Tab && y.1 == Ty::Tab {
                        return self.mm_eq(vm, idx, i, x, y);
                    }
                    if op != O::Eq && (x.1 == Ty::Tab || y.1 == Ty::Tab) {
                        let ev = if op == O::Lt { Tm::Lt } else { Tm::Le };
                        let (o1, o2) = (
                            MmOpd {
                                r: x.0,
                                t: x.1,
                                v: vm.slot(a),
                            },
                            MmOpd {
                                r: y.0,
                                t: y.1,
                                v: vm.slot(b),
                            },
                        );
                        return self.mm_order(vm, idx, i, ev, o1, o2);
                    }
                }
                let c = match op {
                    O::Eq => Cmp::Eq,
                    O::Lt => Cmp::Lt,
                    _ => Cmp::Le,
                };
                let cond = self.compare(c, x, y, &vm.slot(a), &vm.slot(b))?;
                self.cond_next(vm, idx, i, cond)
            }
            O::Eqk => {
                let x = self.rd(vm, a)?;
                let (kr, kt, vk) = self.kconst(vm, b)?;
                let cond = self.compare(Cmp::Eq, x, (kr, kt), &vm.slot(a), &vk)?;
                self.cond_next(vm, idx, i, cond)
            }
            O::Eqi | O::Lti | O::Lei | O::Gti | O::Gei => {
                let x = self.rd(vm, a)?;
                let vx = vm.slot(a);
                let im = i64::from(i.sb());
                if self.cfg.mm && op != O::Eqi && x.1 == Ty::Tab {
                    // `order_i!`: the immediate is an integer, a float when `C` is set; `>` / `>=` swap the operands
                    let (ir, it, iv) = if i.c() != 0 {
                        (self.b.ir.knum(im as f64), Ty::Num, Value::float(im as f64))
                    } else {
                        self.imm(im)
                    };
                    let (ev, inv) = match op {
                        O::Lti => (Tm::Lt, false),
                        O::Lei => (Tm::Le, false),
                        O::Gti => (Tm::Lt, true),
                        _ => (Tm::Le, true),
                    };
                    let (o, k) = (
                        MmOpd {
                            r: x.0,
                            t: x.1,
                            v: vx,
                        },
                        MmOpd {
                            r: ir,
                            t: it,
                            v: iv,
                        },
                    );
                    let (o1, o2) = if inv { (k, o) } else { (o, k) };
                    return self.mm_order(vm, idx, i, ev, o1, o2);
                }
                let c = match op {
                    O::Eqi => Cmp::Eq,
                    O::Lti => Cmp::Lt,
                    O::Lei => Cmp::Le,
                    O::Gti => Cmp::Gt,
                    _ => Cmp::Ge,
                };
                // the immediate has the type of the register's number (float compares use `im as f64`)
                let (yr, yt, vy) = match x.1 {
                    Ty::Num => (self.b.ir.knum(im as f64), Ty::Num, Value::float(im as f64)),
                    _ => self.imm(im),
                };
                let cond = self.compare(c, x, (yr, yt), &vx, &vy)?;
                self.cond_next(vm, idx, i, cond)
            }
            O::Test => {
                let (_, t) = self.rd(vm, a)?;
                self.cond_next(vm, idx, i, !falsy(t))
            }
            O::Testset => {
                let (r, t) = self.rd(vm, b)?;
                if falsy(t) == (i.k() != 0) {
                    Ok(idx + 2)
                } else {
                    self.def(a, r);
                    let ni = Instruction(*vm.code.get(idx + 1).ok_or(AbortReason::Diverge)?);
                    if ni.opcode_raw() != O::Jmp as u8 {
                        return Err(AbortReason::Diverge);
                    }
                    self.target(idx, idx as isize + 2 + ni.sj() as isize)
                }
            }
            // ---- F3: class-A helpers (TR1) ----
            O::Newtable => self.newtable(vm, idx, i),
            O::Setlist => self.setlist(vm, idx, i),
            O::Len => {
                let (r, t) = self.rd(vm, b)?;
                let v = vm.slot(b);
                let res = match t {
                    Ty::Tab => {
                        let tbl = v.as_table().ok_or(AbortReason::Diverge)?;
                        if self.cfg.mm
                            && !TableRef::no_tm(tbl.metatable(), Tm::Len)
                            && tbl.metatable().is_some()
                        {
                            return self.mm_unary(vm, idx, Tm::Len, r, a, b);
                        }
                        if !mutants::active("tlen_meta_skip") {
                            self.meta_guard(r, tbl, rn_core::meta::Tm::Len)?;
                        }
                        self.first_store.get_or_insert(self.b.ir.ins.len());
                        self.b.emit_flags(TOp::Tlen, Ty::Int, 0, r, NOREF, 0)?
                    }
                    Ty::ShrStr | Ty::LngStr => self.b.emit_flags(
                        TOp::Tlen,
                        Ty::Int,
                        0,
                        r,
                        NOREF,
                        if t == Ty::ShrStr { 1 } else { 2 },
                    )?,
                    _ => return Err(AbortReason::Metamethod), // `__len` of another type, or an error
                };
                self.post_slot = Some(vm.base + a);
                self.def(a, res);
                Ok(next)
            }
            O::Forloop => self.forloop(vm, idx, i),
            // N7: the `CLOSE` right behind the `TFORLOOP` of a generic `for` (the compiler marks the loop's block as having
            // upvalues because of the closing value): everything at or above its register is the loop state (hidden variables,
            // which no closure can capture) and the loop variables, whose captures the body's own `CLOSE` ended with every
            // iteration; recorded as a no-op when the interpreter has nothing to close either (not guardable: no IR for it)
            O::Close
                if self.cfg.gfor
                    && idx > 0
                    && Instruction(vm.code[idx - 1]).opcode_raw() == OpCode::Tforloop as u8
                    && Instruction(vm.code[idx - 1]).a() == i.a()
                    && vm.st.jit_close_is_noop(StkId(vm.base + i.a() as usize)) =>
            {
                Ok(idx + 1)
            }
            O::Tforcall => self.tforcall(vm, idx, i, false),
            O::Tforloop if self.cfg.gfor_lua => self.tforloop(vm, idx, i),
            O::Tforprep
                if self.cfg.gfor
                    && self.cur_depth == 0
                    && (self.cfg.side.is_some() || self.cfg.nest.is_some()) =>
            {
                self.tforprep(vm, idx, i)
            }
            // M1: the `ipairs` / `pairs` loop of an inlined callee is unrolled like its numeric loops (`loop_unroll` backward edges
            // per recording; the end of the traversal is a guarded fall-through)
            O::Tforprep if self.cfg.gfor && self.cfg.gfor_inl && self.unrolling() => {
                self.tforprep(vm, idx, i)
            }
            O::Concat => self.concat(vm, idx, i),
            O::Closure if self.cfg.closrec => self.closure_op(vm, idx, i),
            O::Forprep
                if (self.cur_depth == 0
                    && (self.cfg.side.is_some() || self.cfg.nest.is_some()))
                    || self.unrolling() =>
            {
                self.forprep(vm, idx, i)
            }
            O::Call => self.call(vm, idx, i),
            O::Return | O::Return0 | O::Return1 => self.ret(vm, i, op),
            O::Tailcall => self.tailcall(vm, idx, i),
            #[cfg(not(rustynail_lua54))]
            O::Getvarg => Err(AbortReason::Vararg),
            O::Varargprep => self.varargprep(vm, idx),
            O::Vararg => self.vararg_op(vm, idx, i),
            _ => Err(AbortReason::Nyi(i.opcode_raw())),
        }
    }

    /// `CALL` (4.3, 4.4): a Lua closure is inlined, one of the `math` intrinsics is recorded as typed IR, everything
    /// else aborts (`CFunc`, `Metamethod` for a non-function, `MultRet` for `B == 0` / `C == 0`).
    fn call(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        let (a, b, c) = (i.a() as usize, i.b() as usize, i.c() as usize);
        // F4: `B == 0` reads the `top` an earlier producer left (`top_in`), `C == 0` leaves one (`wanted == -1`)
        let nargs = if b == 0 {
            self.values_to_top(a + 1)?
        } else {
            b - 1
        };
        let wanted = c as i32 - 1;
        let fv = vm.slot(a);
        if let Some(cl) = fv.as_lclosure() {
            return self.call_lua(vm, idx, a, nargs, wanted, cl, false);
        }
        // section 118 (`coent` bits 1 / 2): a `coroutine.yield` / a `coroutine.wrap` function ends the recording with the stitching exit before
        // the `CALL` (tier 1 runs the switch; the resumed side continues in compiled code behind it)
        // section 121D (`coent` bits 10 / 11): the same end at a yield with fixed arguments and one or no result / a wrap call with fixed
        // arguments and 0..=3 results, the switch performed by the exit's stub (`Recorded::co_end`)
        if self.cfg.coent & 3078 != 0 && self.cfg.side.is_none() {
            let kind = if fv.tag() == LUA_VLCF {
                let addr = fv.as_native().map_or(0, |f| f as usize);
                if (self.cfg.coent & 2 != 0
                    || (self.cfg.coent & 1024 != 0 && b != 0 && (1..=2).contains(&c)))
                    && addr == rn_std::lib_coroutine::jit_yield_addr()
                {
                    1u8
                } else if self.cfg.coent & 1024 != 0
                    && (b == 2 || b == 3)
                    && (1..=3).contains(&c)
                    && addr == rn_std::lib_coroutine::jit_resume_addr()
                {
                    3u8
                } else {
                    0u8
                }
            } else if (self.cfg.coent & 4 != 0
                || (self.cfg.coent & 2048 != 0 && b != 0 && (1..=4).contains(&c)))
                && fv
                    .as_cclosure()
                    .is_some_and(|c| c.f as usize == rn_std::lib_coroutine::jit_wrap_addr())
            {
                2u8
            } else {
                0u8
            };
            if kind != 0 && self.cur_depth == 0 && !self.path.is_empty() {
                if (kind == 3 || self.cfg.coent & (512 << kind) != 0) && b != 0 {
                    self.co_end = Some((kind, i.0, self.cur_pc));
                }
                return self.end_exit();
            }
        }
        if fv.tag() == LUA_VLCF {
            let addr = fv.as_native().map_or(0, |f| f as usize);
            return match jit_hooks::intrinsic_of(addr) {
                Some(k) if k <= jit_hooks::intr::MAX || self.cfg.f1math => {
                    self.intrinsic(vm, idx, a, nargs, wanted, k, addr)
                }
                None if addr == rn_std::lib_base::jit_select_addr() => {
                    self.select_call(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.pcall && addr == rn_std::lib_base::jit_pcall_addr() => {
                    self.pcall_call(vm, idx, a, nargs, wanted, addr, false)
                }
                None if self.cfg.pcall && addr == rn_std::lib_base::jit_xpcall_addr() => {
                    self.pcall_call(vm, idx, a, nargs, wanted, addr, true)
                }
                None if self.cfg.gfor && addr == rn_std::lib_base::jit_gfor_addrs().0 => {
                    self.gfor_call(vm, idx, a, nargs, wanted, addr, false)
                }
                None if self.cfg.gfor && addr == rn_std::lib_base::jit_gfor_addrs().1 => {
                    self.gfor_call(vm, idx, a, nargs, wanted, addr, true)
                }
                None if addr == rn_std::lib_table::jit_pack_addr() && self.cfg.pack => {
                    self.pack_call(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.setmt && addr == rn_std::lib_base::jit_setmt_addr() => {
                    self.setmt_call(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.libnext && addr != 0 && addr == jit_hooks::builtin_next() => {
                    self.next_call(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.libcall
                    && rn_std::lib_string::jit_str_fns()
                        .iter()
                        .take(if self.cfg.libcall_rep { 4 } else { 3 })
                        .any(|&x| x == addr) =>
                {
                    self.lib_strfn(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.libfind && addr == rn_std::lib_string::jit_find_addr() => {
                    self.lib_find(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.libfind
                    && self.cfg.libcall_mask & 2048 != 0
                    && addr == rn_std::lib_string::jit_match_addr() =>
                {
                    self.lib_match(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.libfind
                    && self.cfg.libcall_mask & LC_GSUB != 0
                    && addr == rn_std::lib_string::jit_gsub_addr() =>
                {
                    self.lib_gsub(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.f1strlen && addr == jit_hooks::strlen_addr() => {
                    self.lib_str_len(vm, idx, a, nargs, wanted, addr)
                }
                None if addr == jit_hooks::osclock_addr() => {
                    self.lib_os_clock(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.g1fmt
                    && addr == jit_hooks::strformat_addr()
                    && self.fmt_s_shape(vm, a, nargs) =>
                {
                    self.lib_fmt_s(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.tfmt
                    && addr == jit_hooks::strformat_addr()
                    && self.fmt_gen_ok(vm, a, nargs) =>
                {
                    self.lib_fmt(vm, idx, a, nargs, wanted, addr)
                }
                // (only in the root frame: its loop follows in the same frame and links; inside an inlined frame the loop would be unrolled)
                None if self.cfg.fmt0
                    && addr == rn_std::lib_string::jit_gmatch_new_addr()
                    && (self.gm_root_ok || self.tprep_ahead)
                    && nargs == 2
                    && matches!(ty_of_value(&vm.slot(a + 1)), Some(Ty::ShrStr | Ty::LngStr))
                    && matches!(ty_of_value(&vm.slot(a + 2)), Some(Ty::ShrStr | Ty::LngStr)) =>
                {
                    self.lib_gmatch_new(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.fmt0
                    && addr == jit_hooks::strformat_addr()
                    && nargs == 1
                    && ty_of_value(&vm.slot(a + 1)) == Some(Ty::ShrStr)
                    && vm
                        .slot(a + 1)
                        .as_strref()
                        .is_some_and(|s| !s.get().as_bytes().contains(&b'%')) =>
                {
                    self.lib_fmt0(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.f2mt && addr == rn_std::lib_base::jit_getmt_addr() => {
                    self.getmt_call(vm, idx, a, nargs, wanted, addr)
                }
                None if self.cfg.f2asrt && addr == rn_std::lib_base::jit_assert_addr() => {
                    self.assert_call(vm, idx, a, nargs, wanted, addr)
                }
                None if addr == rn_std::lib_io::jit_iowrite_addr()
                    && wanted == 0
                    && nargs == 1
                    && matches!(ty_of_value(&vm.slot(a + 1)), Some(Ty::ShrStr | Ty::LngStr)) =>
                {
                    self.lib_iowrite(vm, idx, a, nargs, wanted, addr)
                }
                None if addr == rn_std::lib_coroutine::jit_coro_status_addr()
                    && nargs == 1
                    && ty_of_value(&vm.slot(a + 1)) == Some(Ty::Thread) =>
                {
                    self.lib_coro_status(vm, idx, a, nargs, wanted, addr)
                }
                None => match self.libfn_enabled(addr) {
                    Some(f) => self.lib_call(vm, idx, a, nargs, wanted, f, addr),
                    _ => self.stitch(idx, AbortReason::CFunc),
                },
                _ => self.stitch(idx, AbortReason::CFunc),
            };
        }
        if let Some(c) = fv.as_cclosure() {
            let tf = jit_hooks::type_fn_addr();
            if tf != 0 && c.f as usize == tf {
                return self.lib_type(vm, idx, a, nargs, wanted);
            }
            if self.cfg.f2rand && c.f as usize == rn_std::lib_math::jit_random_addr() {
                return self.lib_random(vm, idx, a, nargs, wanted);
            }
        }
        if fv.tag() == LUA_VLCFC || fv.as_cclosure().is_some() {
            return self.stitch(idx, AbortReason::CFunc);
        }
        if self.cfg.mm && fv.is_table() {
            return self.mm_call(vm, idx, a, nargs, wanted, false);
        }
        Err(AbortReason::Metamethod) // not a function: `__call` or an error
    }

    /// Section 158L: does a `Recursion` abort of this recording count as a depth abort (`sideblf`: the exit is blacklisted at the first one)? Yes when
    /// it went through a `leafdepth` extra frame, or when it is a side recording that stands at the depth limit and ended on its first step (an exit that
    /// the extension created beyond the limit: its recursion cannot be unrolled either).
    fn leaf_depth_abort(&self) -> bool {
        let md = if self.cfg.max_depth == 0 {
            MAX_DEPTH
        } else {
            self.cfg.max_depth as usize
        };
        self.leaf_used.get()
            || (self.cfg.leaf_depth & 1 != 0
                && self.cfg.side.is_some()
                && self.cur_depth + 1 >= md
                && self.path.len() <= 1)
    }

    /// Section 158L (`leafdepth` bit 2): the depth the limit is checked against: the frame stack's depth `d` minus the frames that repeat a prototype
    /// already lower on the stack (the levels of an unrolled recursion: they add no new callee to the chain, the recursion limit bounds them).
    fn depth_eff(&self, d: usize) -> usize {
        if self.cfg.leaf_depth & 4 == 0 || d == 0 || d + 3 >= super::exit::MAX_FRAMES {
            return d;
        }
        let rep = (1..=d.min(self.frames.len() - 1))
            .filter(|&i| {
                self.frames[..i]
                    .iter()
                    .any(|g| g.proto == self.frames[i].proto)
            })
            .count();
        d - rep
    }

    /// Section 158L (`leafdepth`): is a callee `p` entered at inlining depth `d >= max_depth` allowed as the one extra frame? Only a callee whose code
    /// contains no `CALL` / `TAILCALL` / `TFORCALL` (it cannot extend the chain by a call; a metamethod it triggers is refused by the same check one frame deeper).
    fn leaf_extra(&self, d: usize, max_depth: usize, p: &Proto, bit: u32) -> bool {
        let dc = self.depth_eff(d);
        let ok = self.cfg.leaf_depth & bit != 0
            && (self.cfg.leaf_depth & 8 == 0 || self.cfg.side.is_none())
            && (self.cfg.leaf_depth & 16 == 0 || self.cfg.side.is_some())
            && dc <= max_depth
            && (bit != 1 || dc < d)
            && d < super::exit::MAX_FRAMES - 3
            && (mutants::active("leafdepth_any")
                || !p.code().iter().any(|&w| {
                    matches!(
                        Instruction(w).opcode(),
                        Some(OpCode::Call | OpCode::Tailcall | OpCode::Tforcall)
                    )
                }));
        if ok {
            self.leaf_used.set(true);
        }
        ok
    }

    /// A `CALL` of a C function that the recorder cannot represent: with stitching on (and enough recorded work to pay
    /// for the extra entry and exit) the recording ends here with an always-taken exit whose snapshot is the state
    /// before the `CALL` (tier 1 re-executes it), otherwise `why` (`CFunc`; F4: `Recursion` beyond the unroll limit).
    fn stitch(&mut self, idx: usize, why: AbortReason) -> R<usize> {
        let _ = idx;
        if self.cfg.stitch0
            && self.cfg.side.is_some()
            && self.path.len() <= 1
            && !mutants::active("stitch_side_empty")
        {
            // BUNDLE-F: a side recording that stitches before its first bytecode is an empty trace (an entry, an exit at the same
            // `CALL`, hot again): chains of up to 16 of them. (`fn_end` refuses the same case.)
            return Err(why);
        }
        if self.cfg.rec_only
            && (self.cfg.fn_root || (self.cfg.rec_cont && self.cfg.rec_any))
            && self.cfg.side.is_none()
        {
            // P-M3: a native-recursion head records nothing but the recursion (R2: nor does a continuation head of `recany`)
            return Err(if why == AbortReason::Recursion {
                why
            } else {
                AbortReason::FnShort
            });
        }
        // (a function-entry recording stitches by its own minimum: it has no loop to pay for the extra exit; section 78.1: so does a generic
        // continuation root)
        // (section 78.7: a short leaf root is worth its entry only when it reaches its `RETURN`; one that would stitch at a C call keeps `fn_min`)
        let min = if self.cfg.fn_root {
            self.cfg.fn_min
        } else if self.cfg.cont_gen && self.cfg.side.is_none() {
            super::cache::STITCH_CONT_MIN as u32
        } else {
            self.cfg.stitch_min
        };
        if self.cfg.fn_root && self.cfg.side.is_none() && self.path.len() < min as usize {
            return Err(AbortReason::FnShort);
        }
        // M1: a side recording of a loop root stitches at a recursive call (the exit before the `CALL` has no link target,
        // as a function root's side trace; the interpreter / tier 1 runs the call and re-enters the root trace at its head)
        let side_stitch = (self.cfg.side_stitch
            && matches!(why, AbortReason::Recursion | AbortReason::Depth)
            && self.path.len() >= self.cfg.side_stitch_min as usize
            && !mutants::active("side_stitch_never"))
            // section 78.1 (`stitch` bit 1): also at a C call of a side recording of a loop root
            || (self.cfg.side_cstitch
                && why == AbortReason::CFunc
                && self.path.len() >= super::cache::STITCH_SIDE_MIN
                && !mutants::active("stitch_side_never"));
        if side_stitch && self.cfg.side.is_some() && why == AbortReason::CFunc {
            self.stitch_use |= 2;
        }
        if why == AbortReason::CFunc {
            self.stitch_feeds = Some((self.frames[self.cur_depth].proto, self.cur_pc + 1));
        }
        if (self.cfg.side.is_some() && !self.cfg.fn_root && !side_stitch)
            || (self.cfg.stitch_min == 0 && !self.cfg.fn_root && !self.cfg.side.is_some())
            || (self.cfg.side.is_none() && self.path.len() < min as usize)
            || mutants::active("stitch_never")
        {
            return Err(why);
        }
        self.end_exit()
    }

    /// Section 78.4 (`outerlink`): is the loop whose head is `head` (root frame) an outer loop of a loop head with an installed trace (a head
    /// inside its body, asked through the side recording's head query)?
    fn outer_of_traced(&self, st: &mut State, code: &[u32], head: usize) -> bool {
        let Some(q) = self.cfg.side.as_ref().map(|s| s.head_state.clone()) else {
            return false;
        };
        let mut end = None;
        for (j, &x) in code.iter().enumerate().skip(head) {
            let i = Instruction(x);
            match i.opcode() {
                Some(OpCode::Jmp) if j as i64 + 1 + i64::from(i.sj()) == head as i64 => {
                    end = Some(j);
                    break;
                }
                Some(OpCode::Forloop | OpCode::Tforloop)
                    if j as i64 + 1 - i64::from(i.bx()) == head as i64 =>
                {
                    end = Some(j);
                    break;
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            return false;
        };
        (head + 1..end).any(|h| q(st, h as u32) == Some(true))
    }

    /// Section 78.2 (`fnleaf`): the minimum length of this function-entry recording: `fn_min_leaf` when it entered no Lua callee.
    fn fn_min_eff(&self) -> u32 {
        match self.cfg.fn_min_leaf {
            Some(m) if !self.entered_lua => m,
            _ => self.cfg.fn_min,
        }
    }

    /// P-E2: the root frame of a function-entry recording reaches its `RETURN` / `TAILCALL`: the recording ends with an
    /// always-taken exit before the instruction (tier 1 executes it), provided it recorded enough (`fn_min`).
    fn fn_end(&mut self) -> R<usize> {
        if self.cfg.rec_only && self.cfg.side.is_none() {
            // P-M3: the root frame returned before a self-call (a leaf invocation): no recursion on this path
            return Err(AbortReason::FnShort);
        }
        if self.cfg.side.is_none() && self.path.len() < self.fn_min_eff() as usize {
            return Err(AbortReason::FnShort);
        }
        if self.cfg.side.is_some() && self.path.len() <= 1 && !mutants::active("fn_side_at_return")
        {
            // a side trace that would start at the `RETURN` itself (the final exit of a function root is hot by
            // construction) is empty: its own final exit would be hot again, and so on
            return Err(AbortReason::LeaveFrame);
        }
        self.end_exit()
    }

    /// P-M3: the root frame of a function-entry recording calls its own prototype: the callee-identity guard, the stack and
    /// `CallInfo` conditions of the interpreter's fast path (the entry checks), then the recording ends before the
    /// `CALL` with the placeholder exit, which the assembler turns into the native frame push (`TraceIr::rec_call`).
    #[allow(clippy::too_many_arguments)]
    fn end_rec_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        p: &Proto,
        cl: rn_core::value::Gc<LClosure>,
    ) -> R<usize> {
        let _ = cl;
        let key = p as *const Proto as usize;
        let nslots = usize::from(p.maxstacksize);
        // E1: the push happens in frame `d` (0 without unrolling; `d` frames of the unroll chain are inlined below it)
        let d = self.cur_depth;
        let top_rel = self.frames[d].base_off + a + 1 + nargs;
        let mut inl = [(0u16, 0u64); super::ir::MAX_INL];
        if d > 0 {
            if d > super::ir::MAX_INL || !self.frames[1..=d].iter().all(|f| f.unr && f.proto == key)
            {
                return Err(AbortReason::Unroll);
            }
            for j in 1..=d {
                let f = &self.frames[j];
                // (the inlined `CALL`'s `A` in its caller's frame, and that caller's continuation)
                let a_rel = f.base_off - 1 - self.frames[j - 1].base_off;
                let after = p.code_ptr() as u64 + 4 * (u64::from(f.call_pc) + 1);
                inl[j - 1] = (
                    a_rel as u16,
                    after + 4 * u64::from(mutants::active("h9_inl_savedpc_off")),
                );
            }
        }
        // callee identity (TR7a): the function slot holds a Lua closure of this very proto
        let (cref, _) = self.rd(vm, a)?;
        // (the callee is the running closure: equality with it implies the proto, and costs one compare; E1: the closure of frame `d`)
        let running = if d > 0 {
            self.frames[d].cref
        } else if (self.cfg.idfold_ident && !mutants::active("idfold_push_proto"))
            || (self.cfg.midfold_ident && !mutants::active("midfold_push_proto"))
        {
            // (E2: the push is guarded by identity with the running closure, never by the prototype alone)
            self.func_ref_load()?
        } else {
            self.func_ref
        };
        if mutants::active("callee_guard_skip") || (running != NOREF && cref == running) {
            // (mutant: no guard; E2: the callee is the running closure's own ref, a folded `GETUPVAL`)
        } else if self.uvk_holds(cref, cl.as_ptr() as usize) {
            // (section 77.3: the callee is a closure the trace holds by identity)
        } else if running != NOREF {
            self.entry_guard(TOp::Eq, Ty::I64, cref, running, 0)?;
        } else if self.cfg.rootproto
            && key == self.frames[0].proto
            && ((self.func_ref != NOREF && cref == self.func_ref)
                || mutants::active("rootproto_any_ref"))
        {
            // (section 79.3: the root frame's own closure)
        } else {
            let kp = self.b.ir.konst(KVal::Ptr(key as u64, PtrKind::Proto));
            self.entry_guard(TOp::Eqref, Ty::I64, cref, kp, 0)?;
        }
        // TR6c / TR6b: what the interpreter's fast path needs for this call (the entry checks of the trace)
        self.room = self.room.max((top_rel + nslots) as u32);
        // (E1: the `d` frames of the chain and the pushed one; mutant: one spare node too few)
        let need = (d + 1).saturating_sub(usize::from(d > 0 && mutants::active("h9_maxci_short")));
        self.max_ci = self.max_ci.max(need as u8);
        let code = p.code_ptr() as u64;
        // (the pushed arguments: from here on the snapshots of this `CALL` keep them, also one an entry guard above took already)
        let floor = self
            .oframe_floor
            .filter(|f| f.0 == self.cur_pc && f.1 == d)
            .map_or(top_rel, |f| f.2.max(top_rel));
        self.oframe_floor = Some((self.cur_pc, d, floor));
        if let Some(cs) = self.cur_snap {
            let fl = u16::try_from(floor).unwrap_or(u16::MAX);
            for e in self.oframe_lims.iter_mut().filter(|e| e.0 == cs) {
                e.1 = e.1.max(fl);
            }
        }
        self.oframe_wb = self.oframe_top();
        self.chainlive_dead.clear();
        if self.cfg.chainlive && !p.is_vararg() {
            // Section 79.1: the registers of the pushed frame above its arguments that the callee writes before it reads them (its bytecode
            // liveness at pc 0, the F4 rule: temporaries only, not captured; no debug information: none). The callee is guarded to be this
            // prototype; nothing reads them before the callee writes them, and the caller's registers from the `CALL`'s `A` up are the callee's.
            // MUTANT `chainlive_args`: the arguments are taken too.
            if let Some(pi) = super::cache::prune_cached(p, false, self.cfg.opencall) {
                if let Some(d0) = pi.dead.first() {
                    let cb = self.frames[d].base_off + a + 1;
                    let from = if mutants::active("chainlive_args") {
                        0
                    } else {
                        nargs
                    };
                    for r in from..nslots {
                        if crate::live::has(d0, r as u32)
                            || (r < nargs && mutants::active("chainlive_args"))
                        {
                            if let Ok(sl) = u16::try_from(cb + r) {
                                self.chainlive_dead.push(sl);
                            }
                        }
                    }
                }
            }
        }
        self.rec_call = Some(RecCall {
            a: a as u16,
            nargs: nargs as u16,
            c: (wanted + 1) as u32,
            maxstack: p.maxstacksize as u16,
            code,
            after: code + 4 * (idx as u64 + 1),
            inl,
            ninl: d as u8,
        });
        self.end_exit()
    }

    /// P-M3: `RETURN1` of the root frame of a continuation or return recording: the value is read (its type guard is an
    /// ordinary entry guard), the recording ends before the instruction with the placeholder exit, which the assembler
    /// guards (callstatus, calling frame) and turns into the native return (`TraceIr::rec_ret`).
    fn end_rec_ret(&mut self, vm: &Vm<'_>, i: Instruction, op: OpCode) -> R<usize> {
        if op == OpCode::Return0 {
            if self.ret0_fills(vm) {
                // Section 111B.6 (`recx` bit 3): the frame was called for one result: `RETURN0` gives its caller `nil` (the interpreter's
                // nil fill), which is the native `RETURN1` of `nil`; the site chain then takes the sites that want one result
                let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
                RECX_N.with(|c| c[3].set(c[3].get() + 1));
                self.rec_ret = Some((
                    RecRet {
                        c: 2,
                        n: 1,
                        fill: true,
                    },
                    nil,
                ));
                return self.end_exit();
            }
            self.rec_ret = Some((
                RecRet {
                    c: 1,
                    n: 0,
                    fill: false,
                },
                NOREF,
            ));
            return self.end_exit();
        }
        let (r, _) = self.rd(vm, i.a() as usize)?;
        self.rec_ret = Some((
            RecRet {
                c: 2,
                n: 1,
                fill: false,
            },
            r,
        ));
        self.end_exit()
    }

    /// Section 111B.6 (`recx` bit 3): is the `RETURN0` of the root frame recorded as the native return of `nil`? The frame (the recorded
    /// one, complete in the interpreter) was called for exactly one result. (A recording made in a frame called for another count would still
    /// be sound: the site chain of the native return admits only the sites that want one result.)
    fn ret0_fills(&self, vm: &Vm<'_>) -> bool {
        self.cfg.recx & 8 != 0
            && !mutants::active("recx_nilfill_never")
            && (vm.st.ci().r().callstatus & 0xFF) == 2
    }

    /// The always-taken exit that ends a straight-line recording before the instruction being recorded.
    fn end_exit(&mut self) -> R<usize> {
        if self.pcall.is_some() {
            // P-O: a recording cannot end inside an inlined protected call (its frames are not restorable)
            return Err(AbortReason::CFunc);
        }
        if self.cfg.side.as_ref().is_some_and(|s| !s.frames.is_empty()) {
            let n: u32 = self.cost.iter().sum();
            let min = self.cfg.side.as_ref().map_or(0, |s| s.frame_min);
            if n < min && !mutants::active("framemin_ignored") {
                return Err(AbortReason::SideShort);
            }
        }
        let s = self.cur_snapshot()?;
        let (k0, k1) = (self.kint(0), self.kint(1));
        self.b.emit_raw(Ins {
            op: TOp::Eq,
            t: Ty::I64,
            flags: F_GUARD,
            a: k0,
            b: k1,
            prev: NOREF,
            aux: guard_aux(s, 0),
        })?;
        self.end_snap = Some(s);
        self.stitched = true;
        Ok(self.cur_pc as usize)
    }

    /// [`Snap::top`] of a snapshot of the instruction being recorded.
    fn top_code(&self) -> u16 {
        if mutants::active("snap_top_dropped") {
            return 0;
        }
        self.top_in.map_or(0, |t| (t + 1) as u16)
    }

    /// The `top` the instruction being recorded reads, as the number of values from register `from` of the current frame
    /// to it (`CALL B=0`, `RETURN B=0`, `TAILCALL B=0`, `SETLIST B=0`); `MultRet` when no producer left one.
    fn values_to_top(&self, from: usize) -> R<usize> {
        let t = self.top_in.ok_or(AbortReason::MultRet)?;
        let f = self.frames[self.cur_depth].base_off + from;
        let t = if mutants::active("top_count_off") {
            t + 1
        } else {
            t
        };
        t.checked_sub(f).ok_or(AbortReason::Diverge)
    }

    /// The snapshot of the instruction being recorded (state before it, TR3a), created on first use.
    fn cur_snapshot(&mut self) -> R<u32> {
        if let Some(s) = self.cur_snap {
            return Ok(s);
        }
        if self.b.ir.snaps.len() >= MAX_SNAPS - 2 {
            super::diag::set_limit("snaps");
            return Err(AbortReason::TooLong);
        }
        let s = self.step_snap()?;
        let top = self.b.ir.snaps[s as usize].top;
        if top == 0 {
            if let Some(t) = self.oframe_top() {
                self.oframe_lims.push((s, t));
            }
        }
        self.cur_snap = Some(s);
        Ok(s)
    }

    /// Section 75 (`oframe`): the root-relative top (`base + maxstacksize`) of the innermost frame, at and above which no register of a
    /// live frame lies (the registers of inlined callees that have returned); `None`: nothing may be dropped (knob off, a vararg frame
    /// before its `VARARGPREP`, whose extra arguments may lie above `maxstacksize`). Mutant `oframe_root_top`: the root frame's top
    /// is used for inlined frames too (drops live registers of a callee whose frame reaches above its caller's).
    fn oframe_top(&self) -> Option<u16> {
        if !self.cfg.oframe {
            return None;
        }
        let d = if mutants::active("oframe_root_top") {
            0
        } else {
            self.cur_depth
        };
        let f = &self.frames[d];
        if self.frames[..=self.cur_depth]
            .iter()
            .any(|f| f.vpending.is_some())
        {
            return None;
        }
        let mut top = f.base_off + f.nslots;
        if let Some((pc, depth, end)) = self.oframe_floor {
            if pc == self.cur_pc && depth == self.cur_depth && !mutants::active("oframe_floor_skip")
            {
                top = top.max(end);
            }
        }
        u16::try_from(top).ok()
    }

    /// Section 75 (`oframe`): leaves the slots at or above the innermost frame's top out of the maps of the snapshots `cur_snapshot`
    /// took (only plain value entries: function slots and flagged entries stay).
    fn oframe_prune(&mut self) {
        if self.oframe_lims.is_empty() {
            return;
        }
        let ir = &mut self.b.ir;
        if self.oframe_lims.windows(2).all(|w| w[0].0 < w[1].0) && snap::snaps_ordered(ir) {
            // section 111B-R: the same result in place (`oframe_lims` is in snapshot order: one cursor instead of a table of limits; the kept
            // entries move down inside the map)
            let mut li = 0usize;
            let mut w = 0usize;
            for k in 0..ir.snaps.len() {
                let (start, len) = ir.snaps[k].map;
                let (start, len) = (start as usize, usize::from(len));
                let lim = match self.oframe_lims.get(li) {
                    Some(&(s, t)) if s as usize == k => {
                        li += 1;
                        t
                    }
                    _ => u16::MAX,
                };
                let at = w;
                if ir.snaps[k].top != 0 {
                    if at != start {
                        ir.snapmap.copy_within(start..start + len, at);
                    }
                    w += len;
                } else {
                    for j in start..start + len {
                        let e = ir.snapmap[j];
                        if !(e.flags == 0 && e.slot >= lim) {
                            ir.snapmap[w] = e;
                            w += 1;
                        }
                    }
                }
                ir.snaps[k].map = (at as u32, (w - at) as u16);
            }
            ir.snapmap.truncate(w);
            return;
        }
        let mut lim: Vec<u16> = vec![u16::MAX; ir.snaps.len()];
        for &(s, t) in &self.oframe_lims {
            if let Some(l) = lim.get_mut(s as usize) {
                *l = t;
            }
        }
        let mut new_map: Vec<SnapEntry> = Vec::with_capacity(ir.snapmap.len());
        let mut wins: Vec<(u32, u16)> = Vec::with_capacity(ir.snaps.len());
        for (k, sn) in ir.snaps.iter().enumerate() {
            let (start, len) = sn.map;
            let at = new_map.len() as u32;
            for e in &ir.snapmap[start as usize..start as usize + usize::from(len)] {
                if !(e.flags == 0 && e.slot >= lim[k] && sn.top == 0) {
                    new_map.push(*e);
                }
            }
            wins.push((at, (new_map.len() as u32 - at) as u16));
        }
        ir.snapmap = new_map;
        for (sn, w) in ir.snaps.iter_mut().zip(wins) {
            sn.map = w;
        }
    }

    /// E1 (section 34.2, the shape rule): the callee in register `a` of the current frame was read from an upvalue (a `ULOAD`, or the running
    /// closure that E2 folded a `GETUPVAL` to): the recursion of `local function f .. f() ..`. A callee found through a table (method recursion
    /// `self:m()`, a field, a global) is not unrolled: each inlined level would repeat the lookup chain and the leaf side traces of every level
    /// inline the method bodies (`awfy/towers` with a fixed `k = 3`: +36 % cycles, L1i misses x3.2).
    fn callee_from_upvalue(&self, a: usize) -> bool {
        let slot = self.frames[self.cur_depth].base_off + a;
        let c = self.sm.cur.get(slot).copied().unwrap_or(NOREF);
        if c == NOREF || !TraceIr::is_ins(c) {
            return false;
        }
        (c == self.func_ref && self.cfg.idfold.is_some())
            || self.b.ir.ins[usize::from(c - REF_BIAS)].op == TOp::Uload
    }

    /// BUNDLE-L (`cloreuse`): the ref of a closure that the trace holds for the closure object at `addr` (a frame `0..=d` whose function it is), other than `cref`
    /// itself. The root frame's ref exists once an upvalue of the root closure was addressed (`func_ref`); a frame without a ref (side traces start so) has none.
    fn known_closure(&self, addr: usize, d: usize, cref: Ref) -> Option<Ref> {
        // only a callee that is loaded from an upvalue of a closure the trace already holds (`ULOAD (UREF known, n)`): the identity then rests on the
        // upvalue cell, which is stable for the recursion / mutual-recursion shapes this is for. A callee that comes from anywhere else (an argument, a
        // table field, a result) is a different closure object of the same prototype often enough that the identity guard would exit (`apps/expr_lang`).
        if cref == NOREF || cref < REF_BIAS {
            return None;
        }
        let ld = self.b.ir.ins[usize::from(cref - REF_BIAS)];
        if ld.op != TOp::Uload || ld.a < REF_BIAS {
            return None;
        }
        let ur = self.b.ir.ins[usize::from(ld.a - REF_BIAS)];
        if ur.op != TOp::Uref {
            return None;
        }
        let base_ok = (0..=d).any(|j| {
            ur.a == if j == 0 {
                self.func_ref
            } else {
                self.frames[j].cref
            }
        });
        if !base_ok {
            return None;
        }
        for j in (0..=d).rev() {
            let f = &self.frames[j];
            if f.closure != addr {
                continue;
            }
            let r = if j == 0 { self.func_ref } else { f.cref };
            if r != NOREF && r != cref {
                return Some(r);
            }
        }
        None
    }

    /// Inlines a call of the Lua closure `cl` (4.4): checks (vararg, recursion, depth, extent, tier-1 labels), the
    /// callee-identity guard (`EQREF closure, KPTR proto`, an entry guard when TR6d allows), the callee frame (its
    /// parameters are the caller's argument slots; missing ones are `nil`) and the TR6b/TR6c conditions. The edge to
    /// the callee proto is registered by the step, right after this instruction (TR32).
    ///
    /// F4: `wanted == -1` is a call with `C == 0` (the results end at a `top`, left by the callee's `RETURN`);
    /// recursion is inlined up to `RecCfg::unroll` activations of a prototype (the root counts) and ends the recording
    /// with a stitching exit beyond; `tail` is a `TAILCALL`: the callee replaces the frame of the current function (same
    /// function slot, `CallInfo`, caller `pc` and wanted results; `CIST_TAIL`) instead of pushing one.
    #[allow(clippy::too_many_arguments)]
    fn call_lua(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        cl: rn_core::value::Gc<LClosure>,
        tail: bool,
    ) -> R<usize> {
        let p = cl.proto();
        let vararg = p.is_vararg();
        if vararg {
            // P-E: a vararg callee with the hidden-argument layout is inlined (its `VARARGPREP` is recorded as a step);
            // the 5.5 vararg *table* (`...t`) and a `TAILCALL` into a vararg function stay aborts
            #[cfg(not(rustynail_lua54))]
            if p.flag & rn_core::protodata::PF_VATAB != 0 {
                return Err(AbortReason::Vararg);
            }
            if tail && self.cfg.tailx & 2 == 0 {
                return Err(AbortReason::Vararg);
            }
        }
        let key = &*p as *const Proto as usize;
        let d = self.cur_depth;
        // recursion: the activations of this prototype on the frame stack (a tail call replaces frame `d`)
        let uses = self
            .frames
            .iter()
            .enumerate()
            .filter(|(i, f)| f.proto == key && !(tail && *i == d))
            .count();
        // Section 75.10 (`sidepush`): a side recording inside chain frames pushes from its innermost one (every frame between it and the root a
        // chain frame of the root prototype)
        let side_push = self.cfg.sidepush
            && d >= 1
            && self
                .cfg
                .side
                .as_ref()
                .is_some_and(|sd| !sd.frames.is_empty())
            && self.frames[1..=d].iter().all(|f| f.unr);
        let push_ok = uses > 0
            && self.cfg.rec_native
            && (self.cfg.fn_root || self.cfg.rec_cont || side_push)
            && (side_push
                || self.cfg.side.as_ref().map_or(true, |sd| {
                    self.cfg.rec_any && self.cfg.fn_root && sd.frames.is_empty()
                }))
            && !tail
            && !vararg
            && (wanted >= 0 || (wanted == -1 && self.cfg.recx & 16 != 0 && d == 0))
            && nargs == usize::from(p.numparams)
            // E2: inside a region every frame runs the closure the checked entry verified: a native push (or an inlined frame of the chain)
            // of another closure of the prototype is not made
            && (!self.cfg.idfold_ident || cl.as_ptr() as usize == self.frames[d].closure);
        // E5: inside a method region every frame runs the checked closure on its own (unchanged) register 0: a push (from the root frame) of
        // another closure or of another receiver is not made; the recording ends at the call with an exit (tier 1 makes the call, its frame starts a region through a
        // checked entry). (Inlining such a self-call instead met a defect of the inlined-recursion path under lazy regions that predates E5,
        // docs/JIT_TRACE.md section 35.8.)
        if push_ok
            && d == 0
            && self.cfg.midfold_ident
            && !(cl.as_ptr() as usize == self.frames[0].closure
                && self.midfold_recv_ok(vm, a, 0, nargs)?)
        {
            return self.end_exit();
        }
        // E1 (`recunroll`, docs/JIT_TRACE.md section 34.1): the unroll chain. In a function-entry recording (not a side, not a continuation)
        // whose frames are all activations of the root prototype, each entered by a self-call that satisfied the conditions of a native push,
        // a self-call that satisfies them too is inlined while the chain is shorter than `k - 1` frames; at depth `k - 1` it is the native push.
        let unr = push_ok
            && self.cfg.rec_unroll > 1
            && (self.callee_from_upvalue(a) || mutants::active("h9_shape_any"))
            && self.cfg.fn_root
            && self.cfg.side.is_none()
            && !self.cfg.rec_cont
            && uses == d + 1
            && self.frames[1..=d].iter().all(|f| f.unr)
            && d < self.cfg.rec_unroll as usize
            && d < (if self.cfg.max_depth == 0 {
                MAX_DEPTH
            } else {
                (self.cfg.max_depth as usize).min(super::exit::MAX_FRAMES)
            });
        // Section 75.9 (`recinl`): the unroll chain in a continuation or loop recording (E1 builds it only in function-entry recordings)
        // (only a prototype with a counted loop: the self-calls sit in a loop body, the shape LuaJIT's subtree traces win on; recursion without loops
        // keeps E1 / the plain push, section 75.9)
        // Section 83.3 (`sidesub`): a side recording inside chain frames extends the chain below its seeded frames (`klim`: the depth below which a
        // self-call is inlined; the chain push of `end_rec_call` holds at most `MAX_INL` frames)
        let side_sub = side_push && self.cfg.sidesub;
        let rk = (self.cfg.recinl & 7) as usize;
        let klim = if side_sub {
            let sbase = self.cfg.side.as_ref().map_or(0, |sd| sd.frames.len());
            (sbase + rk.saturating_sub(1)).min(super::ir::MAX_INL + 1)
        } else {
            rk
        };
        let unr2 = !unr
            && push_ok
            && self.cfg.recinl > 1
            && (self.cfg.recinl & 8 != 0
                || (p
                    .code()
                    .iter()
                    .any(|&w| Instruction(w).opcode_raw() == OpCode::Forprep as u8)
                    && !self.callee_from_upvalue(a)))
            && (!self.cfg.fn_root || side_sub)
            && (self.cfg.side.is_none() || side_sub)
            && uses == d + 1
            && self.frames[1..=d].iter().all(|f| f.unr)
            && d < klim
            && d < (if self.cfg.max_depth == 0 {
                MAX_DEPTH
            } else {
                (self.cfg.max_depth as usize).min(super::exit::MAX_FRAMES)
            });
        let unr = unr || unr2;
        let k = if unr2 {
            klim
        } else {
            self.cfg.rec_unroll as usize
        };
        if push_ok && ((d == 0 && !unr) || (unr && d + 1 >= k) || (side_push && !unr2)) {
            return self.end_rec_call(vm, idx, a, nargs, wanted, &p, cl);
        }
        if uses > 0 {
            CONT_OK.with(|c| c.borrow_mut().insert(key));
            if self.cfg.unroll == 0 && !unr {
                return Err(AbortReason::Recursion);
            }
            let limit =
                self.cfg.unroll as usize + usize::from(mutants::active("unroll_off_by_one"));
            if uses >= limit && !unr {
                return self.stitch(idx, AbortReason::Recursion);
            }
        }
        let max_depth = if self.cfg.max_depth == 0 {
            MAX_DEPTH
        } else {
            (self.cfg.max_depth as usize).min(super::exit::MAX_FRAMES)
        };
        if !tail && d >= max_depth && !self.leaf_extra(d, max_depth, &p, 1) {
            // M1: beyond the inlining depth the recording ends with a stitching exit before the call (as at the recursion unroll
            // limit) when it recorded enough; otherwise `Depth`
            if self.cfg.depth_stitch && !mutants::active("depth_stitch_never") {
                return self.stitch(idx, AbortReason::Depth);
            }
            return Err(AbortReason::Depth);
        }
        let func_rel = self.frames[d].base_off + a;
        let base_rel = func_rel + 1;
        let top_rel = base_rel + nargs;
        let nslots = usize::from(p.maxstacksize);
        // the frame's slots: a tail call reuses the replaced frame's base
        let new_base = if tail {
            self.frames[d].base_off
        } else {
            base_rel
        };
        // P-E: `luaT_adjustvarargs` lays the frame out `totalargs + 1` slots higher
        let totalargs = nargs.max(usize::from(p.numparams));
        let vshift = if vararg { totalargs + 1 } else { 0 };
        self.need_ext(new_base + vshift + nslots + usize::from(vararg))?;
        let low = self.low_for(&p)?;
        if !self.deps.iter().any(|k| k.0 == key) {
            self.deps.push(ProtoKey(key));
            self.want_dep.push(p);
        }
        // callee identity: the function slot holds a Lua closure (typecheck by the read) of this very proto (TR7a)
        let (cref, _) = self.rd(vm, a)?;
        // BUNDLE-L (`cloreuse`): the very same closure object as one the trace already holds in a register (a live frame's function: recursion through an
        // upvalue, a chain of calls back to a frame on the stack) is guarded by register equality with that closure instead of by its prototype, and the callee
        // frame then names the known closure's ref, so that its upvalue loads (`UREF` / `UVREL` / `UGE` / `ULOAD`) are the same instructions as the known
        // closure's and CSE with them. The guard is exact: at run time the loaded closure is the known one or the trace exits (a closure of the same prototype with
        // other upvalues, as after an upvalue assignment, fails it).
        let known = if self.cfg.cloreuse {
            self.known_closure(cl.as_ptr() as usize, d, cref)
        } else {
            None
        };
        // E2: a frame of the unroll chain in a family under the region invariant is guarded by identity with the calling frame's closure (no
        // guard at all when the callee is that closure's ref itself: a folded `GETUPVAL`)
        let idf_run = if unr && self.cfg.idfold_ident {
            Some(if d == 0 {
                self.func_ref_load()?
            } else {
                self.frames[d].cref
            })
        } else {
            None
        };
        let fcref = idf_run.unwrap_or(known.unwrap_or(cref));
        if let Some(run) = idf_run.filter(|_| !mutants::active("callee_guard_skip")) {
            if cref != run {
                self.entry_guard(TOp::Eq, Ty::I64, cref, run, 0)?;
            }
        } else if self.uvk_holds(cref, cl.as_ptr() as usize) {
            // (section 77.3: the callee is a closure the trace holds by identity: its proto is the recorded one)
        } else if self.cfg.rootproto
            && key == self.frames[0].proto
            && ((self.func_ref != NOREF && cref == self.func_ref)
                || mutants::active("rootproto_any_ref"))
        {
            // (section 79.3, `rootproto`: the callee is the root frame's own closure, whose prototype is the trace's: every entry of a trace is a frame
            // of its prototype, and after a `RETF` the root frame is the caller that the pop's site guard identified)
        } else if !mutants::active("callee_guard_skip") {
            if let Some(k) = known {
                if !mutants::active("cloreuse_guard_skip") {
                    self.entry_guard(TOp::Eqref, Ty::I64, cref, k, 0)?;
                }
            } else {
                let kp = self.b.ir.konst(KVal::Ptr(key as u64, PtrKind::Proto));
                self.entry_guard(TOp::Eqref, Ty::I64, cref, kp, 0)?;
            }
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        if tail {
            // `pre_tail_call`: the function and its arguments move down over the replaced frame's function slot (all
            // values are read before any slot is written), missing parameters are completed with nil. The stale
            // registers above stay as they are (TR3).
            let mut args = Vec::with_capacity(nargs);
            if let Some(v) = self.tail_args.take() {
                debug_assert_eq!(v.len(), nargs);
                args = v;
            } else {
                for j in 1..=nargs {
                    args.push(self.rd(vm, a + j)?.0);
                }
            }
            // section 86.1 (TAILF): the root frame's function slot lies below the trace's slots: the native op stores the callee there and
            // rewrites the `CallInfo` (the slot map moves below, as for an inlined frame)
            let tailf_ins = if d == 0 {
                let kp = self.b.ir.konst(KVal::Ptr(key as u64, PtrKind::Proto));
                Some(self.b.emit_tailf(fcref, kp, nslots as u32)?)
            } else {
                None
            };
            if tailf_ins.is_some() {
                // (mutant: the arguments stay where they were, one slot above the callee's parameters)
                let off = usize::from(mutants::active("tailf_args_unshifted"));
                for (j, r) in args.into_iter().enumerate() {
                    self.def_abs(new_base + j + off, r);
                }
            } else if !mutants::active("tail_args_not_moved") {
                let fslot = self.frames[d].base_off - 1;
                self.def_abs(fslot, cref);
                for (j, r) in args.into_iter().enumerate() {
                    self.def_abs(new_base + j, r);
                }
            }
            for j in nargs..usize::from(p.numparams) {
                if !mutants::active("tail_nil_fill_skip") {
                    self.def_abs(new_base + j, nil);
                }
            }
            // TR6c: `pre_tail_call` checks the stack like a call does (`stack_size - top > maxstacksize`)
            self.room = self.room.max((top_rel + nslots) as u32);
            // BUNDLE-N: a vararg callee (the replaced frame never is one: see `Rec::tailcall`): `VARARGPREP` runs next, as after a `CALL`
            if vararg && !mutants::active("vararg_room_skip") {
                self.room = self.room.max((new_base + totalargs + nslots + 1) as u32);
            }
            let f = &mut self.frames[d];
            f.proto = key;
            f.closure = cl.as_ptr() as usize;
            f.nslots = nslots;
            f.low = low;
            f.cref = fcref;
            f.tail = true;
            f.vpending = vararg.then_some(totalargs);
            f.vdelta = 0;
            f.nextra = 0;
            self.next_depth = d;
            if let Some(ti) = tailf_ins {
                self.tailf_rebase(cl, key, p.code_ptr() as u64, nslots, low, fcref, ti)?;
            }
            return Ok(0);
        }
        // `pre_call_lua_fast` completes the missing arguments with nil
        for j in nargs..usize::from(p.numparams) {
            self.def_abs(base_rel + j, nil);
        }
        // TR6c / TR6b: the interpreter's fast path needs `stack_size - top > maxstacksize` and a spare CallInfo; a vararg
        // callee's `VARARGPREP` runs `check_stack(maxstacksize + 1)` at `top = func + 1 + totalargs` (P-E, mutant
        // `vararg_room_skip`)
        self.room = self.room.max((top_rel + nslots) as u32);
        if vararg && !mutants::active("vararg_room_skip") {
            self.room = self.room.max((base_rel + totalargs + nslots + 1) as u32);
        }
        let vpending = vararg.then_some(totalargs);
        self.max_ci = self.max_ci.max((self.ci_depth(d) + 1) as u8);
        if unr {
            self.unr_started = true;
        }
        self.frames.push(RecFrame {
            ci: 0,
            func_abs: vm.base + a,
            proto: key,
            closure: cl.as_ptr() as usize,
            base_off: base_rel,
            nslots,
            call_pc: idx as u32,
            nresults: wanted as i16,
            low,
            cref: fcref,
            tail: false,
            vpending,
            vdelta: 0,
            nextra: 0,
            pc_shift: 0,
            pc_wanted: 0,
            mm: None,
            ectx: None,
            tfor: None,
            unr,
        });
        self.next_depth = d + 1;
        Ok(0)
    }

    /// `TAILCALL` of a Lua closure in an inlined frame (F4): [`Rec::call_lua`] with `tail`. The root frame, a callee
    /// that is not a Lua closure, upvalues to close (`k`) and vararg frames (`C`) stay aborts.
    fn tailcall(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        let (a, b) = (i.a() as usize, i.b() as usize);
        if self.cur_depth == 0 {
            // section 86.1 (`retf` bit 10, TAILF): after a pop the root frame is a real frame of the caller: its `TAILCALL` of a Lua closure is
            // recorded as the frame replacement `pre_tail_call` makes (the mirror of `RETF`); anything else ends with the stitching exit before it
            if self.cfg.retf & 1024 != 0 && !self.segs.is_empty() && self.cfg.side.is_some() {
                if let Some(r) = self.tailf(vm, idx, i)? {
                    return Ok(r);
                }
                return self.end_exit();
            }
            // Self-recursive `TAILCALL` of the exact same closure (fixed args, non-vararg, no upvalue close):
            // copy arguments to slots `0..numparams`, mark `CIST_TAIL` via self-`TAILF`, and jump to `pc = 0`.
            // Placed before `tailf0` so native-recursion function roots/sides loop/link directly without opening segments.
            if let Some(r) = self.self_tailcall(vm, idx, i)? {
                return Ok(r);
            }
            // section 101.1 (`tailf0`): the same frame replacement before any pop: the root frame is the real frame the side trace was entered in
            // (its `CallInfo`, function slot and base); the entry segment is opened first, the callee's segment follows
            // (an eager trace of a family that may pop: `TAILF` is assembled only there, as after a `RETF`)
            if self.cfg.tailf0
                && self.segs.is_empty()
                && self.cfg.side.is_some()
                && self.cfg.retf & 1 != 0
                && !cfg!(rustynail_lua54)
                && self.tailf_applicable(vm, i)
                && (!self.cfg.tailf0_static || tail_callee_static(vm.code, idx))
                && !mutants::active("tailf0_never")
            {
                self.push_entry_seg(vm);
                let first = self.path.len() <= 1;
                if let Some(r) = self.tailf(vm, idx, i)? {
                    self.stitch_use |= 64;
                    self.tailf0_first = first;
                    return Ok(r);
                }
                return Err(AbortReason::Diverge);
            }
            // section 101.1 (`tailf0`): `return setmetatable(t, mt)` / `return string.sub(..)` of the root frame (after a TAILF this is the
            // tail-called function's own tail): the recorded native, then the pop of the root frame with its results, when the pop is certain
            if self.cfg.tailf0 && self.cfg.side.is_some() && !cfg!(rustynail_lua54) {
                if let Some(r) = self.root_tailnat(vm, idx, i)? {
                    return Ok(r);
                }
            }
            // Section 111B.6 (`recx` bit 2): `return f(..)` of the root frame of a native family where `f` is a short Lua function that only
            // computes: its body is recorded in place (frame 1 is an alias of the root frame, as `pre_tail_call` leaves it) under the snapshot
            // taken here, and its `RETURN1` is the root's native return
            if self.cfg.recx & 4 != 0
                && self.segs.is_empty()
                && self.tinl.is_none()
                && self.tinl_applicable(vm, idx, i)
                && !mutants::active("recx_tinl_never")
            {
                return self.tinl_start(vm, idx, i);
            }
            // Section 111B.6 (`recx` bit 1): any other root `TAILCALL` of a continuation root of a native family, or of a side recording that is
            // not a function root's, ends the recording with the stitching exit before it (tier 1 makes the tail call) instead of aborting
            if self.cfg.recx & 2 != 0
                && self.segs.is_empty()
                && !self.cfg.fn_root
                && !(self.cfg.cont_gen && self.cfg.side.is_none())
                && (self.cfg.rec_cont || self.cfg.side.is_some())
                && self.path.len() > 1
                && !mutants::active("recx_tstitch_never")
            {
                if self.cfg.side.is_some() {
                    let n: u32 = self.cost.iter().sum();
                    let min = self.cfg.side.as_ref().map_or(0, |s| s.min_len);
                    if n < min {
                        return Err(AbortReason::SideShort);
                    }
                }
                RECX_N.with(|c| c[1].set(c[1].get() + 1));
                return self.end_exit();
            }
            if self.cfg.fn_root {
                // (section 78.7: a tail call of a Lua function is a dispatcher, not a leaf: the short-body exemption of `fnleaf` does not apply)
                if vm.slot(a).as_lclosure().is_some() {
                    self.entered_lua = true;
                }
                return self.fn_end();
            }
            if !self.cfg.fn_root
                && self.cfg.side.is_none()
                && self.segs.is_empty()
                && (self.cfg.cont_gen || self.cfg.cont_ret || self.cfg.rec_conts)
            {
                // section 78.1 / Wave 39: a generic continuation root or loop root ends with a stitching exit before a root `TAILCALL`
                // instead of blacklisting the entire loop/continuation (tier 1 makes the tail call).
                if self.path.len() < super::cache::STITCH_CONT_MIN {
                    return Err(AbortReason::FnShort);
                }
                return self.end_exit();
            }
            return Err(AbortReason::TailCall);
        }
        if self.frames[self.cur_depth].unr {
            return Err(AbortReason::Unroll); // E1: a frame of the unroll chain tail-calls before its self-call
        }
        if self.frames[self.cur_depth].pc_shift != 0 {
            return Err(AbortReason::TailCall); // P-O: the body of an inlined protected call returns normally
        }
        // P-E: in a vararg frame `C = numparams + 1`; only a native (intrinsic / `select`) may be tail-called from there
        let vtail = i.c() != 0;
        if vtail
            && !(self.frames[self.cur_depth].vdelta != 0
                && i.c() as usize == usize::from(vm.cl.proto().numparams) + 1)
        {
            return Err(AbortReason::Vararg);
        }
        if i.k() != 0 && !self.cfg.closeret {
            return Err(self.nyi()); // closes upvalues: no CLOSURE is recorded (M1: an inlined frame has none, see `Rec::ret`)
        }
        let nargs = if b == 0 {
            self.values_to_top(a + 1)?
        } else {
            b - 1
        };
        let fv = vm.slot(a);
        if vtail && fv.as_lclosure().is_some() {
            return Err(AbortReason::Vararg);
        }
        if let Some(cl) = fv.as_lclosure() {
            return self.call_lua(
                vm,
                idx,
                a,
                nargs,
                self.frames[self.cur_depth].nresults as i32,
                cl,
                true,
            );
        }
        if fv.tag() == LUA_VLCF {
            let addr = fv.as_native().map_or(0, |f| f as usize);
            if let Some(k) = jit_hooks::intrinsic_of(addr)
                .filter(|&k| k <= jit_hooks::intr::MAX || self.cfg.f1math)
            {
                // `return math.max(a, b)`: the interpreter runs the native on top of the frame (its results land at the
                // call register, `top` after them), then `post_call` moves them to the frame's function slot: an
                // intrinsic with `C = 0` followed by a `RETURN` of its one result from register `A`
                self.intrinsic(vm, idx, a, nargs, -1, k, addr)?;
                self.top_rel = None;
                return self.ret_from(vm, a, 1);
            }
            if addr == rn_std::lib_base::jit_select_addr() {
                // `return select(...)`: the native's results (any number) are returned from the call register
                self.select_call(vm, idx, a, nargs, -1, addr)?;
                let top = self.top_rel.take().ok_or(AbortReason::Diverge)?;
                let n = top - (self.frames[self.cur_depth].base_off + a);
                return self.ret_from(vm, a, n);
            }
            // N3b: `return setmetatable(t, mt)` / `return string.sub(...)`: the recorded native with `C = 0`, then a `RETURN` of its results
            if self.cfg.tailnat {
                let setmt = self.cfg.setmt && addr == rn_std::lib_base::jit_setmt_addr();
                let lf = self.libfn_enabled(addr);
                if setmt || lf.is_some() {
                    self.tail_lib = true;
                    let r = if setmt {
                        self.setmt_call(vm, idx, a, nargs, -1, addr)
                    } else {
                        self.lib_call(vm, idx, a, nargs, -1, lf.unwrap_or(u8::MAX), addr)
                    };
                    self.tail_lib = false;
                    r?;
                    let top = self.top_rel.take().ok_or(AbortReason::Diverge)?;
                    let n = top - (self.frames[self.cur_depth].base_off + a);
                    return self.ret_from(vm, a, n);
                }
            }
        }
        if self.cfg.mm && self.cfg.tailx & 1 != 0 && !vtail && fv.is_table() {
            return self.mm_call(
                vm,
                idx,
                a,
                nargs,
                self.frames[self.cur_depth].nresults as i32,
                true,
            );
        }
        Err(AbortReason::TailCall)
    }

    /// Section 86.1 (TAILF, `retf` bit 10): the `TAILCALL` of the root frame of a side recording after a `RETF` (the root is the real frame
    /// the pop returned into). `Ok(None)`: not applicable (a protected-call body or unroll frame, a vararg caller or callee, `k` (upvalues
    /// to close), `C` (vararg), a callee that is not a Lua closure); the caller ends the recording with the stitching exit before the
    /// instruction. Otherwise [`Rec::call_lua`] with `tail` at depth 0 emits the callee guard and [`TOp::Tailf`] (the native half of
    /// `pre_tail_call`: function slot, `ci.top`, `savedpc`, `kcache`, `CIST_TAIL`) and moves the slot map; a new segment with the callee's
    /// prototype starts at the next step (same shift and pops: the frame keeps its base and `CallInfo`).
    fn tailf(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<Option<usize>> {
        let (a, b) = (i.a() as usize, i.b() as usize);
        if self.pcall.is_some()
            || self.frames[0].pc_shift != 0
            || self.frames[0].unr
            || self.frames[0].vdelta != 0
            || i.c() != 0
            || i.k() != 0
            || vm.cl.proto().is_vararg()
            || self.segs.len() >= 250
        {
            return Ok(None);
        }
        let Some(cl) = vm.slot(a).as_lclosure() else {
            return Ok(None);
        };
        if cl.proto().is_vararg() {
            return Ok(None);
        }
        let nargs = if b == 0 {
            self.values_to_top(a + 1)?
        } else {
            b - 1
        };
        let wanted = self.frames[0].nresults as i32;
        self.call_lua(vm, idx, a, nargs, wanted, cl, true).map(Some)
    }

    /// Self-recursive `TAILCALL` at root depth (`cur_depth == 0`) calling the exact same closure:
    /// overwrites parameter slots `0..numparams`, emits a self-`TAILF` (`aux == u32::MAX`) to set
    /// `CIST_TAIL`, and continues at `pc = 0` (closing a loop on `fn_root` or linking into `pc = 0`).
    fn self_tailcall(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<Option<usize>> {
        let (a, b) = (i.a() as usize, i.b() as usize);
        if !self.cfg.rec_native
            || !(self.cfg.fn_root || self.cfg.rec_cont || self.cfg.side.is_some())
            || !self.segs.is_empty()
            || self.tinl.is_some()
            || self.pcall.is_some()
            || self.frames[0].pc_shift != 0
            || self.frames[0].unr
            || self.frames[0].vdelta != 0
            || i.c() != 0
            || i.k() != 0
            || vm.cl.proto().is_vararg()
        {
            return Ok(None);
        }
        let Some(cl) = vm.slot(a).as_lclosure() else {
            return Ok(None);
        };
        if cl.as_ptr() as usize != self.frames[0].closure {
            return Ok(None);
        }
        let p = cl.proto();
        let nargs = if b == 0 {
            self.values_to_top(a + 1)?
        } else {
            b - 1
        };
        if nargs != usize::from(p.numparams) {
            return Ok(None);
        }
        let (cref, _) = self.rd(vm, a)?;
        let running = self.func_ref_load()?;
        if cref != running {
            self.entry_guard(TOp::Eq, Ty::I64, cref, running, 0)?;
        }
        let mut args = Vec::with_capacity(nargs);
        for k in 0..nargs {
            args.push(self.rd(vm, a + 1 + k)?.0);
        }
        let kp = self
            .b
            .ir
            .konst(KVal::Ptr(self.frames[0].proto as u64, PtrKind::Proto));
        self.b.emit(TOp::Tailf, Ty::Nil, cref, kp, u32::MAX)?;
        self.retf_funcs.push_back(self.model_func);
        for (k, r) in args.into_iter().enumerate() {
            self.def(k, r);
        }
        let _ = idx;
        Ok(Some(0))
    }

    /// Section 101.1 (`tailf0`): a root-frame `TAILCALL` of `setmetatable` in a side
    /// recording. The interpreter calls the native and then returns from the frame with its results (`luaD_pretailcall` + `luaD_poscall`); the
    /// recording does the same: the native with all results (`C = 0`), then the root `RETURN` of those results as a `RETF` pop. Taken only when
    /// the pop's gate holds and its checks pass before anything is recorded (a dry run of [`Rec::retf`]); `Ok(None)` otherwise.
    fn root_tailnat(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<Option<usize>> {
        let (a, b) = (i.a() as usize, i.b() as usize);
        if b == 0
            || i.c() != 0
            || i.k() != 0
            || self.pcall.is_some()
            || self.frames[0].pc_shift != 0
            || !self.cfg.tailnat
        {
            return Ok(None);
        }
        let fv = vm.slot(a);
        if fv.tag() != LUA_VLCF {
            return Ok(None);
        }
        let addr = fv.as_native().map_or(0, |f| f as usize);
        // (only `setmetatable`: the pop's guard exits to the `TAILCALL` before the native, which tier 1 then runs again; setting the same
        // metatable twice is the same as once, the guards of the recorded native exit before its store)
        if !(self.cfg.setmt && addr == rn_std::lib_base::jit_setmt_addr()) {
            return Ok(None);
        }
        // the gate of `Rec::ret` for a root `RETURN` (`on_step` asked its questions at this `TAILCALL` too)
        let gate = self.cfg.retf & 1 != 0
            && (!self.cfg.fn_root
                || (self.cfg.retf & 4 != 0 && !self.retf_untraced_loop)
                || self.retf_sel_ok
                || self.inner_ret_ok
                || self.cont_ret_ok
                || (self.cfg.retf & 16 != 0 && self.retf_into_self(vm)));
        if !gate {
            return Ok(None);
        }
        self.retf_dry = true;
        let dry = self.retf(
            vm,
            Instruction::abck(OpCode::Return0, a as u32, 1, 0, 0),
            OpCode::Return0,
        );
        self.retf_dry = false;
        if !matches!(dry, Ok(Some(_))) || mutants::active("tailnat0_never") {
            return Ok(None);
        }
        let nargs = b - 1;
        let pre = self.cur_snapshot()?;
        self.tail_lib = true;
        let r = self.setmt_call(vm, idx, a, nargs, -1, addr);
        self.tail_lib = false;
        r?;
        self.retf_snap = Some(pre);
        // (the native's results end at the `top` it left: the synthetic `RETURN B=0` reads it as the next instruction would)
        self.top_in = self.top_rel.take();
        let synth = Instruction::abck(OpCode::Return, a as u32, 0, 0, 0);
        match self.retf(vm, synth, OpCode::Return)? {
            Some(r) => {
                self.stitch_use |= 128;
                Ok(Some(r))
            }
            None => Err(AbortReason::Diverge),
        }
    }

    /// Section 111B.6 (`recx` bit 2): may the root `TAILCALL` at `idx` be recorded as the callee's body in place followed by the root's native
    /// return? The gate of the native return of [`Rec::ret`] holds for this recording, the frame is a plain root frame, the instruction closes
    /// nothing ([`ret_k_noop`]), and the callee is a short Lua function whose every instruction is in the pure set ([`tinl_callee_ok`]).
    fn tinl_applicable(&self, vm: &Vm<'_>, idx: usize, i: Instruction) -> bool {
        self.cfg.rec_conts
            && (self.cfg.rec_cont || (self.cfg.fn_root && self.cfg.side.is_some()))
            && (!self.cfg.rec_any || self.cfg.rec_seen)
            && self.pcall.is_none()
            && self.frames.len() == 1
            && self.frames[0].pc_shift == 0
            && !self.frames[0].unr
            && self.frames[0].vdelta == 0
            && self.frames[0].mm.is_none()
            && i.c() == 0
            && (i.k() == 0 || ret_k_noop(vm.code, idx))
            && !vm.cl.proto().is_vararg()
            && vm.slot(i.a() as usize).as_lclosure().is_some_and(|cl| {
                let p = cl.proto();
                !p.is_vararg() && tinl_callee_ok(p.code())
            })
    }

    /// Section 111B.6 (`recx` bit 2): the root `TAILCALL` of [`Rec::tinl_applicable`]. The snapshot of the state before the instruction is
    /// taken and pinned ([`Rec::tinl`]): the callee guard, every guard of the body and the native return's guards exit through it, to the
    /// `TAILCALL` itself. The slot map moves as the interpreter's stack does (`pre_tail_call`: the arguments over the frame's registers from 0,
    /// missing parameters nil), frame 1 is the callee on the root frame's base and `CallInfo`. Nothing is stored and no frame field written:
    /// at run time the frame stays the caller's until the native return pops it, which is the state `TAILCALL` + `RETURN1` leave behind (the
    /// result in the function slot, the caller's frame current); the slots above it are dead to the caller either way.
    fn tinl_start(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        let (a, b) = (i.a() as usize, i.b() as usize);
        let Some(cl) = vm.slot(a).as_lclosure() else {
            return Err(AbortReason::Diverge);
        };
        let p = cl.proto();
        let key = &*p as *const Proto as usize;
        let nslots = usize::from(p.maxstacksize);
        let nargs = if b == 0 {
            self.values_to_top(a + 1)?
        } else {
            b - 1
        };
        let pre = self.cur_snapshot()?;
        let base = self.frames[0].base_off;
        self.need_ext(base + nslots.max(nargs))?;
        let low = self.low_for(&p)?;
        // callee identity (TR7a), under the pinned snapshot
        let (cref, _) = self.rd(vm, a)?;
        if !self.uvk_holds(cref, cl.as_ptr() as usize) {
            let kp = self.b.ir.konst(KVal::Ptr(key as u64, PtrKind::Proto));
            self.entry_guard(TOp::Eqref, Ty::I64, cref, kp, 0)?;
        }
        let mut args = Vec::with_capacity(nargs);
        for j in 1..=nargs {
            args.push(self.rd(vm, a + j)?.0);
        }
        for (j, r) in args.into_iter().enumerate() {
            self.def_abs(base + j, r);
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        for j in nargs..usize::from(p.numparams) {
            self.def_abs(base + j, nil);
        }
        let (func_abs, nresults) = (self.frames[0].func_abs, self.frames[0].nresults);
        self.frames.push(RecFrame {
            ci: self.root_ci,
            func_abs,
            proto: key,
            closure: cl.as_ptr() as usize,
            base_off: base,
            nslots,
            call_pc: idx as u32,
            nresults,
            low,
            cref,
            tail: true,
            vpending: None,
            vdelta: 0,
            nextra: 0,
            pc_shift: 0,
            pc_wanted: 0,
            mm: None,
            ectx: None,
            tfor: None,
            unr: false,
        });
        if !self.deps.iter().any(|k| k.0 == key) {
            self.deps.push(ProtoKey(key));
            self.want_dep.push(p);
        }
        self.next_depth = 1;
        // (the interpreter replaces the root frame's function next: the validation's root closure follows, as for a TAILF)
        self.retail = Some(cl.as_ptr() as usize);
        self.tinl = Some(pre);
        Ok(0)
    }

    /// N2c / section 101.1: opens the entry segment (the root frame as the trace was entered) before the first `RETF` or `TAILF`.
    fn push_entry_seg(&mut self, vm: &Vm<'_>) {
        if self.segs.is_empty() {
            self.segs.push(Seg {
                proto: ProtoKey(self.entry_proto),
                code: vm.code.as_ptr() as u64,
                shift: 0,
                pops: 0,
                call_pc: 0,
                a: 0,
                retf_ins: NOREF,
            });
        }
    }

    /// Section 101.1: the static conditions of [`Rec::tailf`] (checked before the entry segment is opened, so that `tailf` cannot refuse after it).
    fn tailf_applicable(&self, vm: &Vm<'_>, i: Instruction) -> bool {
        self.pcall.is_none()
            && self.frames[0].pc_shift == 0
            && !self.frames[0].unr
            && self.frames[0].vdelta == 0
            && i.c() == 0
            && i.k() == 0
            && !vm.cl.proto().is_vararg()
            && vm
                .slot(i.a() as usize)
                .as_lclosure()
                .is_some_and(|cl| !cl.proto().is_vararg())
    }

    /// N2c: frames popped since the entry (the `RETF`s of the recording; a `TAILF` segment keeps its predecessor's count).
    fn seg_pops(&self) -> usize {
        self.segs.last().map_or(0, |g| usize::from(g.pops))
    }

    /// Section 86.1 (TAILF): the root fields after the frame replacement of [`Rec::tailf`]: the root runs the callee (prototype, slot count, the
    /// closure ref its upvalue loads use, the model's function handle at the `TAILF`), and the steps from the next one on are a new segment
    /// (landing labels and frame restores in the callee's code, same shift and pops).
    #[allow(clippy::too_many_arguments)]
    fn tailf_rebase(
        &mut self,
        cl: rn_core::value::Gc<LClosure>,
        key: usize,
        code: u64,
        nslots: usize,
        low: u32,
        fcref: Ref,
        ti: Ref,
    ) -> R<()> {
        let last = self.segs.last().cloned().ok_or(AbortReason::Diverge)?;
        RETF_USED.with(|c| c.set(true));
        self.segs.push(Seg {
            proto: ProtoKey(if mutants::active("tailf_seg_proto_stale") {
                last.proto.0
            } else {
                key
            }),
            code: if mutants::active("tailf_seg_proto_stale") {
                last.code
            } else {
                code
            },
            shift: last.shift,
            pops: last.pops,
            call_pc: last.call_pc,
            a: last.a,
            retf_ins: ti,
        });
        self.seg_steps.push(self.path.len() as u32);
        let ch = self.closure_handle(cl);
        self.fill_closure(ch);
        self.retf_funcs.push_back(ch);
        self.proto = key;
        self.nslots = nslots;
        let _ = low;
        self.retail = Some(cl.as_ptr() as usize);
        // (the function slot holds the guarded callee now: its upvalue loads use that ref)
        self.func_ref = if mutants::active("tailf_func_ref_stale") {
            self.func_ref
        } else {
            fcref
        };
        Ok(())
    }

    /// `RETURN0` / `RETURN1` / `RETURN` in an inlined frame: the results move to the caller's slots from the function slot
    /// on (nil-filled up to the wanted count; F4: `RETURN B=0` returns up to the `top` a producer left, and a call with
    /// `C=0` takes all of them and leaves `top` after the last), the frame is popped. The callee's registers stay in the
    /// slot map (TR3: the interpreter leaves them in the stack, snapshots of later instructions restore them).
    fn ret(&mut self, vm: &Vm<'_>, i: Instruction, op: OpCode) -> R<usize> {
        let d = self.cur_depth;
        // Section 111B.6 (`recx` bit 0): `RETURN A B k` of the root frame with one or no result and provably nothing to close is what
        // `RETURN1` / `RETURN0` is (the compiler writes the long form in every function that has a generic `for` or a closure)
        let tinl = d == 1 && self.tinl.is_some();
        let op = if (d == 0 || tinl)
            && op == OpCode::Return
            && self.cfg.recx & 1 != 0
            && i.c() == 0
            && (i.b() == 1 || i.b() == 2)
            && !vm.cl.proto().is_vararg()
            && (i.k() == 0 || ret_k_noop(vm.code, self.cur_pc as usize))
            && !mutants::active("recx_retk_never")
        {
            RECX_N.with(|c| c[0].set(c[0].get() + 1));
            if i.b() == 1 {
                OpCode::Return0
            } else {
                OpCode::Return1
            }
        } else {
            op
        };
        if tinl {
            // Section 111B.6 (`recx` bit 2): the tail-called body returns: the root frame's native return of its value (the placeholder exit
            // takes the pinned snapshot: a failing return guard re-executes the `TAILCALL`)
            if !(op == OpCode::Return1
                || (op == OpCode::Return0 && (self.cfg.rec_any || self.ret0_fills(vm))))
            {
                return Err(AbortReason::TailCall);
            }
            RECX_N.with(|c| c[2].set(c[2].get() + 1));
            return self.end_rec_ret(vm, i, op);
        }
        if d == 0 {
            // Section 89.1 (`lzretf`): a side recording of a lazy-aware family pops its root frame into a caller of the same closure suspended at a
            // `CALL` and goes on in it (the RETF inside the region; at run time the region root exits instead of popping)
            if self.cfg.lzretf
                && self.cfg.side.is_some()
                && self.cfg.fn_root
                && op != OpCode::Return
                && self.segs.len() <= self.cfg.retfmax as usize
                && self.caller_is_self(vm)
            {
                self.lzretf_now = true;
                let r = self.retf(vm, i, op);
                self.lzretf_now = false;
                if let Some(r) = r? {
                    self.lzretf_at = self.b.ir.ins.len();
                    // (section 89.5, `lzretf` bit 5: a quarter of the budget when the caller's call is outside a loop and its continuation enters none:
                    // binary_trees' constructor continuation; permute's continuations (in its loop, or entering it) keep the whole budget)
                    let in_loop = super::cache::enclosing_loop_head(vm.code, r.saturating_sub(1))
                        .is_some()
                        || vm.code[r.min(vm.code.len())..vm.code.len().min(r + 32)]
                            .iter()
                            .map(|&w| Instruction(w))
                            .take_while(|i| {
                                !matches!(
                                    i.opcode(),
                                    Some(OpCode::Return | OpCode::Return0 | OpCode::Return1)
                                )
                            })
                            .any(|i| {
                                matches!(i.opcode(), Some(OpCode::Forprep | OpCode::Tforprep))
                            });
                    self.lzretf_budget = if self.cfg.lzretf_noalloc && !in_loop {
                        self.cfg.lzretfmax / 4
                    } else {
                        self.cfg.lzretfmax
                    };
                    return Ok(r);
                }
            }
            if self.cfg.rec_conts
                && (op == OpCode::Return1
                    || (op == OpCode::Return0 && (self.cfg.rec_any || self.ret0_fills(vm))))
                && (!self.cfg.rec_any || self.cfg.rec_seen)
                && (self.cfg.rec_cont || (self.cfg.fn_root && self.cfg.side.is_some()))
            {
                return self.end_rec_ret(vm, i, op);
            }
            // N2c (BUNDLE-N, `retf` bit 0): a side recording that reaches the `RETURN` of its root frame pops it for real and goes on in the
            // caller; anything that makes the pop unsound or unprofitable keeps the old behaviour (`None`)
            if self.cfg.retf & 1 != 0
                && (self.cfg.side.is_some() || (self.cfg.cont_gen && self.cont_ret_ok))
                && (!self.cfg.fn_root
                    // (section 86.5, bit 12: function-entry families do not pop into an untraced loop of the caller: the side trace would cover the
                    // loop's body after the call and stand in for the loop's own root trace)
                    || (self.cfg.retf & 4 != 0
                        && !self.retf_untraced_loop)
                    || self.retf_sel_ok
                    || self.inner_ret_ok
                    || self.cont_ret_ok
                    || (self.cfg.retf & 16 != 0 && self.retf_into_self(vm)))
            {
                if let Some(r) = self.retf(vm, i, op)? {
                    self.inner_ret_used |= self.inner_ret_ok || self.cont_ret_ok;
                    if self.cont_ret_ok {
                        self.stitch_use |= 8;
                    }
                    return Ok(r);
                }
            }
            if !self.segs.is_empty() && !mutants::active("retf_second_return_aborts") {
                // N3a: a second root `RETURN` the recording cannot pop (`retfmax`, a vararg / C caller, ...): it ends with the stitching exit before it
                return self.end_exit();
            }
            // section 78.7: the caller's continuation head the stitching exit before this `RETURN` leads into
            self.stitch_feeds = {
                let c = vm
                    .st
                    .ci()
                    .previous()
                    .filter(|c| c.r().callstatus & CIST_C == 0);
                c.and_then(|c| {
                    let cl = vm.st.ci_lclosure(c)?;
                    let cp = cl.proto();
                    let after =
                        (c.r().savedpc as usize).wrapping_sub(cp.code().as_ptr() as usize) / 4;
                    (after > 0 && after < cp.code().len())
                        .then_some((&*cp as *const Proto as usize, after as u32))
                })
            };
            if self.cfg.fn_root {
                return self.fn_end();
            }
            if self.cfg.cont_gen && self.cfg.side.is_none() {
                if self.path.len() < super::cache::STITCH_CONT_MIN {
                    return Err(AbortReason::FnShort);
                }
                return self.end_exit();
            }
            if self.cfg.cont_ret && self.cfg.side.is_some() && self.path.len() > 1 {
                // section 78.1 (`stitch` bit 3): a side recording ends with the stitching exit before the root `RETURN` it cannot pop (tier 1 returns
                // into the caller's continuation head)
                let n: u32 = self.cost.iter().sum();
                let min = self.cfg.side.as_ref().map_or(0, |s| s.min_len);
                if n < min {
                    return Err(AbortReason::SideShort);
                }
                return self.end_exit();
            }
            return Err(AbortReason::LeaveFrame);
        }
        let a = i.a() as usize;
        let nret = match op {
            OpCode::Return0 => 0,
            OpCode::Return1 => 1,
            _ => {
                // P-E: a vararg frame returns with `C = numparams + 1` (the delta `OP_RETURN` takes off `func`)
                let f = &self.frames[d];
                let ok_c = if f.vdelta != 0 {
                    i.c() as usize == usize::from(vm.cl.proto().numparams) + 1
                } else {
                    i.c() == 0
                };
                if !ok_c {
                    return Err(AbortReason::Vararg);
                }
                // M1: `k` (upvalues or to-be-closed variables to close): an inlined frame has none, because the recorder
                // entered the frame itself and records no `CLOSURE` / `TBC` / `TFORPREP` in it (they abort `Nyi`), so
                // `OP_RETURN`'s `luaF_close` is a no-op. The compiler sets `k` on every `RETURN` of a function that
                // contains a closure or a generic `for` (its closing value), which is most interpreter-shaped code.
                if i.k() != 0 && !self.cfg.closeret {
                    return Err(self.nyi()); // upvalues to close: no CLOSURE is recorded
                }
                if i.b() == 0 {
                    self.values_to_top(a)?
                } else {
                    i.b() as usize - 1
                }
            }
        };
        self.ret_from(vm, a, nret)
    }

    /// T9 (`inner_ret`): does the innermost loop of the caller of frame `ci` around its `CALL` have an installed root trace (asked through
    /// `retf_head`, so false where `RETF` is off for the family)?
    fn caller_loop_traced(&self, st: &mut State, ci: Ci) -> bool {
        q_caller_loop_traced(self.cfg.retf_head.as_ref(), st, ci)
    }

    /// Section 78.1 (`stitch` bit 3): does the continuation head of the caller of frame `ci` (the instruction behind its `CALL`) have an installed
    /// trace (asked through `retf_head`)? A pop there links straight into it.
    /// Section 84.3 (`stitch` bit 3): is the frame `ci` part of a recursion: its prototype is marked recursive (`cache::proto_recursive`) or runs
    /// in one of the 8 nearest caller frames too (a mutual or method recursion no probe has marked)?
    fn ret_in_recursion(st: &mut State, ci: Ci) -> bool {
        q_ret_in_recursion(st, ci)
    }

    fn caller_cont_traced(&self, st: &mut State, ci: Ci) -> bool {
        q_caller_cont_traced(self.cfg.cont_head.as_ref(), st, ci)
    }

    /// Section 78.1 (`stitch` bit 3): at the first step behind a pop (the instruction behind the caller's `CALL`), the state of a continuation head
    /// there (`cont_head`); `None` anywhere else.
    fn cont_head_at(&self, st: &mut State, p: &Proto, idx: usize) -> Option<bool> {
        if self.segs.is_empty() || self.seg_steps.last().copied() != Some(self.path.len() as u32) {
            return None;
        }
        // (section 81.5: only an installed trace there counts. An untraced continuation head is not a loop head: answering `Some(false)` ended the
        // recording behind every pop as if it had reached an untraced loop head (`SideUntraced`), where before it recorded on in the caller;
        // dijkstra_routes: the side traces of bfs' `ipairs` loop popped into `bfs`'s caller and stopped, 9.8 -> 22.3 M exits, +10.6 % instructions)
        self.cfg
            .cont_head
            .clone()
            .and_then(|q| q(st, p, idx as u32))
            .filter(|&t| t)
    }

    /// Section 77.7 (`retf` bit 4): the root frame of a function-entry family's side recording returns into a frame of its own prototype (a
    /// recursion returning into the caller's loop or continuation): the pop is allowed like the selector's. Every other condition of `Rec::retf`
    /// (I9 `retf_nolazy`, the caller suspended at an `OP_CALL`, the operands, `RetfAlias`) still applies.
    fn retf_into_self(&self, vm: &Vm<'_>) -> bool {
        let Some(c_ci) = vm.st.ci().previous() else {
            return false;
        };
        if c_ci.r().callstatus & CIST_C != 0 {
            return false;
        }
        let Some(ccl) = vm.st.ci_lclosure(c_ci) else {
            return false;
        };
        let cp = ccl.proto();
        // (the very closure: a recursion, not a tree of closures of one prototype calling each other)
        if &*cp as *const Proto as usize != self.frames[0].proto || ccl.as_ptr() != vm.cl.as_ptr() {
            return false;
        }
        if self.cfg.retf & 32 == 0 {
            return true;
        }
        // (bit 5: only a call inside a loop of the caller, which the pop continues)
        let ccode = cp.code();
        let sp = c_ci.r().savedpc as usize;
        let Some(call_pc) = (sp.wrapping_sub(ccode.as_ptr() as usize) / 4).checked_sub(1) else {
            return false;
        };
        if call_pc >= ccode.len() {
            return false;
        }
        let Some(h) = super::cache::enclosing_loop_head(ccode, call_pc) else {
            return false;
        };
        // (bit 7: not a generic `for` loop: its iterations are calls the pop would cut into)
        if self.cfg.retf & 128 != 0
            && ccode.iter().enumerate().any(|(j, &w)| {
                let i = Instruction(w);
                i.opcode() == Some(OpCode::Tforloop)
                    && j as i64 + 1 - i64::from(i.bx()) == i64::from(h)
            })
        {
            return false;
        }
        // (bit 6: and that loop's head has a root trace now)
        self.cfg.retf & 64 == 0 || self.retf_self_traced
    }

    /// Section 89.1 (`lzretf`): the root frame's caller is a Lua frame running the very closure of the root frame (a self-recursion of the family).
    fn caller_is_self(&self, vm: &Vm<'_>) -> bool {
        let Some(c_ci) = vm.st.ci().previous() else {
            return false;
        };
        if c_ci.r().callstatus & CIST_C != 0 {
            return false;
        }
        let Some(ccl) = vm.st.ci_lclosure(c_ci) else {
            return false;
        };
        let cp = ccl.proto();
        if &*cp as *const Proto as usize != self.frames[0].proto || ccl.as_ptr() != vm.cl.as_ptr() {
            return false;
        }
        // (not a frame entered through `__call`: its arguments were shifted over the caller's registers)
        if vm.st.ci().r().callstatus & rn_core::state::MAX_CCMT != 0 {
            return false;
        }
        if !self.cfg.lzretf_short && !self.cfg.lzretf_loopmeth && !self.cfg.lzretf_noret0 {
            return true;
        }
        let code = cp.code();
        let sp = c_ci.r().savedpc as usize;
        let Some(call_pc) = (sp.wrapping_sub(code.as_ptr() as usize) / 4)
            .checked_sub(1)
            .filter(|&c| c < code.len())
        else {
            return false;
        };
        // Do not pop via `lzretf` into an open `CALL C=0` continuation: a segmented trace cannot inline
        // `self_tailcall` there and would emit an always-taken exit into `lazy_leave`; use native `rec_ret`.
        if Instruction(code[call_pc]).c() == 0 {
            return false;
        }
        // (`lzretf` bit 3: not into a continuation that calls other methods of the receiver outside a loop, see `cont_methods`)
        if self.cfg.lzretf_loopmeth && cont_methods(code, call_pc) {
            return false;
        }
        // (`lzretf` bit 4: not into a bare `RETURN0` continuation: the pop saves one native return and costs a side trace per site)
        if self.cfg.lzretf_noret0
            && Instruction(code.get(call_pc + 1).copied().unwrap_or(0)).opcode()
                == Some(OpCode::Return0)
        {
            return false;
        }
        // (`lzretf` bit 1: only into a short continuation, see `cont_short`)
        !self.cfg.lzretf_short || cont_short(code, call_pc)
    }

    /// Section 86.5: the state of the head of the innermost loop of the caller of frame `ci` around its `CALL` (asked through `retf_head`):
    /// `None` when the call is in no loop (or the caller is not a Lua frame suspended at a call).
    fn caller_loop_state(&self, st: &mut State, ci: Ci) -> Option<bool> {
        q_caller_loop_state(self.cfg.retf_head.as_ref(), st, ci)
    }

    /// Section 131B.1 (`retf` bit 14): may a function-entry family's side recording pop its root frame `ci` into the caller (`retf` bit 2)? Only when
    /// the caller's `CALL` is inside a loop of the caller, or its continuation is short: at most 32 instructions to a `RETURN` / `TAILCALL` with no
    /// other `CALL` and no loop on the way. A long loop-free continuation (havlak's graph builders calling `createNode` / `addEdge` again and again)
    /// made the popped side traces record 170-440 steps of code that runs a few thousand times: compile cost, no gain.
    fn pop_cont_ok(&self, st: &mut State, ci: Ci) -> bool {
        q_pop_cont_ok(st, ci)
    }

    /// I9 of `retf`: may a `RETF` pop into a caller of prototype `cp` (never into one that may be lazy-aware: its frames can be lazy)?
    /// Section 89.1: the lazy RETF of a lazy family pops into its own frames, which are in the region (the assembler's lazy form).
    fn pop_into_ok(&self, cp: &Proto) -> bool {
        if self.lzretf_now {
            return std::ptr::eq(cp, self.frames[0].proto as *const Proto);
        }
        if !self.pop_into_ok0(cp) {
            return false;
        }
        // Section 133: 127B.4's post-condition on every admitted pop, independent of the decision above (124B.1 removed the stale region
        // root through which `retf_lazy_caller_ok` / `lazyloop_retf_ok` used to show; the forbidden state, a pop into a frame that can be lazy,
        // stays reachable with them): debug builds stop, release builds refuse the pop.
        let lazy_frames = super::cache::proto_lazy_frames(cp);
        debug_assert!(
            !lazy_frames,
            "RETF admitted into a recursive lazy-aware prototype (its frames below a native push are lazy)"
        );
        !lazy_frames
    }

    fn pop_into_ok0(&self, cp: &Proto) -> bool {
        if self.cfg.retf_nolazy == 0 || mutants::active("retf_lazy_caller_ok") {
            return true;
        }
        let any_c = self.cfg.retf_nolazy & 3 >= 2;
        if maybe_lazy_proto(cp, any_c, false) {
            // section 77.15 (`retf` bit 9): a loop-free caller that is not lazy-aware, or never recursed (demoted to eager when untraced)
            return self.cfg.retf & 512 != 0 && super::cache::retf_demote_proto(cp);
        }
        !(self.cfg.retf_nolazy & 4 != 0
            && maybe_lazy_proto(cp, any_c, true)
            && !mutants::active("lazyloop_retf_ok")
            && !super::cache::retf_into_loop_proto(cp))
    }

    /// Section 39.1 (T1, `retfsel`): the selector's question for the root frame `ci` about to return: the state of the head of the caller's innermost
    /// loop around its `CALL` (asked through `retf_head`: installed root trace or not) and whether the root's prototype is among the
    /// [`super::cache::RETFSEL_DEPTH`] frames from the caller down. A caller that is not a Lua frame suspended at a call answers no (`retf` refuses
    /// it anyway).
    fn retf_sel_check(&self, st: &mut State, ci: Ci) -> bool {
        q_retf_sel_check(self.cfg.retf_head.as_ref(), st, ci, self.entry_proto)
    }

    /// N2c (RETF): the `RETURN` of the root frame in a side recording. Emits `RETF` (the caller-identity guards and the native pop, see
    /// [`TOp::Retf`]) and rebases the recording on the caller `C`: the slot map, the known types, the model, the frame stack and the
    /// root fields all move to `C`'s coordinates (`C`'s base is `A + 1` slots below the returning frame's). `Ok(None)`: not applicable
    /// (the caller is not a plain Lua frame suspended after an `OP_CALL`, the frame is a vararg, closes upvalues, ...): the caller keeps
    /// the old behaviour. The recording ends at the first instruction of `C` after the pop (see `on_step`).
    fn retf(&mut self, vm: &Vm<'_>, i: Instruction, op: OpCode) -> R<Option<usize>> {
        // (see `maybe_lazy_proto` at the end of the file)
        const NO: R<Option<usize>> = Ok(None);
        if self.cfg.retfmax == 0
            || self.seg_pops() + usize::from(!self.segs.is_empty()) > self.cfg.retfmax as usize
        {
            return NO;
        }
        if self.pcall.is_some() || self.cur_depth != 0 || vm.cl.proto().is_vararg() {
            return NO;
        }
        // the returning frame F (the root) and its caller C
        let f_ci = vm.st.ci();
        if f_ci.as_ptr() as usize != self.root_ci
            || f_ci.r().callstatus & (CIST_C | CIST_MMRET | rn_core::state::CIST_FRESH) != 0
        {
            return NO;
        }
        let Some(c_ci) = f_ci.previous() else {
            return NO;
        };
        if c_ci.r().callstatus & CIST_C != 0 {
            return NO;
        }
        let Some(ccl) = vm.st.ci_lclosure(c_ci) else {
            return NO;
        };
        let cp = ccl.proto();
        // BUNDLE-K L1: never pop into a caller that may be lazy-aware (loop-free, non-vararg): its frames can be lazy, and the continuation after the pop
        // would run in a trace that is not part of its region (`lazyci` is on by default)
        if !self.pop_into_ok(&cp) && !self.cont_pop_lazy_ok {
            return NO;
        }
        let ccode = cp.code();
        // C is suspended after an `OP_CALL`; F's function slot is its register A
        let sp = c_ci.r().savedpc as usize;
        let cbase = c_ci.r().func.0 + 1;
        let Some(call_pc) = (sp.wrapping_sub(ccode.as_ptr() as usize) / 4).checked_sub(1) else {
            return NO;
        };
        if call_pc >= ccode.len() || ccode.as_ptr().wrapping_add(call_pc + 1) as usize != sp {
            return NO;
        }
        // (5.4: only the side recordings of loop families pop, only from a `RETURN0` and only into a call inside a loop of the caller, or
        // where `inner_ret` asks for it. Instructions lost with a wider rule: pops of function-entry families
        // `corpus2/heldout/prototype_objects` +17 %, into a loop-free caller `awfy/list` +12 %, with a result
        // `corpus2/heldout/stream_closures` +4 % and `dijkstra_routes` +2 %. `programs/heapsort` gains 15 % from what is left)
        if cfg!(rustynail_lua54)
            && !self.inner_ret_ok
            && (self.cfg.fn_root
                || op != OpCode::Return0
                || super::cache::enclosing_loop_head(ccode, call_pc).is_none())
        {
            return NO;
        }
        let ci_ins = Instruction(ccode[call_pc]);
        // section 82.2 (`retf` bit 8): C may also be suspended at a `TFORCALL` whose Lua iterator tier 1 pushed as a flat frame (`t1g` bit 2): the
        // iterator's frame starts at the call copy (`R[A+3]`, 5.4 `R[A+4]`), it wants `C` results, and C goes on at the `TFORLOOP` behind it
        let (ca, wanted) = match ci_ins.opcode() {
            Some(OpCode::Call) => (ci_ins.a() as usize, ci_ins.c() as i32 - 1),
            Some(OpCode::Tforcall) if self.cfg.retf & 256 != 0 => {
                let fa = if rn_core::jit_layout::LUA54 { 4 } else { 3 };
                (ci_ins.a() as usize + fa, ci_ins.c() as i32)
            }
            _ => return NO,
        };
        if f_ci.r().func.0 != cbase + ca || ca + 1 > 200 {
            return NO;
        }
        if (f_ci.r().callstatus & 0xFF) as i32 != wanted + 1 {
            return NO; // (a call through something that changed the wanted count)
        }
        // the instruction after the CALL must have a tier-1 label (the exit lands there)
        let cow = self.low_for(&cp)?;
        if self.lows[cow as usize].label_kind(call_pc as u32 + 1) == LabelKind::Dead {
            return NO;
        }
        // `RETURN` operands as for an inlined frame (the root is never vararg)
        let a = i.a() as usize;
        let nret = match op {
            OpCode::Return0 => 0,
            OpCode::Return1 => 1,
            _ => {
                if i.c() != 0 {
                    return NO;
                }
                if i.b() == 0 {
                    self.values_to_top(a)?
                } else {
                    i.b() as usize - 1
                }
            }
        };
        // `k`: the RETURN closes upvalues / to-be-closed variables. The guards of the `RETF` require that there are none at run time; if there are
        // some now, the trace could never pass them
        let kflag = op == OpCode::Return && i.k() != 0;
        if kflag && self.retf_closes(vm, vm.base) {
            return NO;
        }
        // the dependency: C's code address is a constant of the trace (TR32), and the exit lands in C's tier-1 code
        let ckey = &*cp as *const Proto as usize;
        // N3a (R4): a store through an open upvalue into the region below the root frame (the caller's slots) was recorded; after the pop the
        // caller's slots are the root's and the recorder's picture of them could be stale
        // (stack indices of the slots written: only the caller's registers `A..` below the returning frame matter, the other stores go to memory the
        // recording does not model)
        let c_lo = cbase;
        let f_lo = f_ci.r().func.0;
        if self
            .uv_below_stores
            .iter()
            .any(|&x| x >= c_lo && x < f_lo + 1)
        {
            return Err(AbortReason::RetfAlias);
        }
        if self.retf_dry {
            return Ok(Some(0));
        }
        self.uv_below_stores.clear();
        // ---- point of no return: from here the recording is a RETF recording ----
        let b = ca + 1;
        let nmove = if wanted < 0 { nret } else { wanted as usize };
        if wanted < 0 {
            self.need_ext(a + nret)?;
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let mut vals = Vec::with_capacity(nmove);
        for j in 0..nmove {
            vals.push(if j < nret {
                self.rd_slot(vm, a + j)?.0
            } else {
                nil
            });
        }
        if !self.deps.iter().any(|k| k.0 == ckey) {
            self.deps.push(ProtoKey(ckey));
            self.want_dep.push(cp.clone());
        }
        if self.lzretf_now {
            // Section 89.1: the region-root test, with a snapshot of its own (its exit is `noretf`: the root returns natively from its side trace)
            self.cur_snap = None;
            let rs = self.cur_snapshot()?;
            self.b.emit_raw(Ins {
                op: TOp::Lroot,
                t: Ty::Nil,
                flags: F_GUARD,
                a: NOREF,
                b: NOREF,
                prev: NOREF,
                aux: guard_aux(rs, 0),
            })?;
            self.cur_snap = None;
        }
        let snap = match self.retf_snap.take() {
            Some(s) => s,
            _ => self.cur_snapshot()?,
        };
        let site = self.b.ir.konst(KVal::Ptr(sp as u64, PtrKind::Raw));
        let bits = ((wanted + 1) as u32 & 0xFF) | if kflag { RETF_K } else { 0 };
        let retf_ins = self.b.emit_retf(site, b as Ref, guard_aux(snap, bits))?;
        // ---- the rebase onto C ----
        self.push_entry_seg(vm);
        let (cum_shift, cum_pops) = (self.shift + b, self.seg_pops() as u8 + 1);
        RETF_USED.with(|c| c.set(true));
        self.segs.push(Seg {
            proto: ProtoKey(ckey),
            code: ccode.as_ptr() as u64,
            shift: cum_shift as u16,
            pops: cum_pops,
            call_pc: call_pc as u32,
            a: ca as u16,
            retf_ins,
        });
        self.seg_steps.push(self.path.len() as u32);
        // entry-relative maxima of the segment that ends here (its coordinates are `shift` slots / `segs.len() - 1` pops above the entry's)
        let (sh0, pops0) = (self.shift, self.segs[self.segs.len() - 2].pops);
        self.ext_entry = self.ext_entry.max(self.ext.saturating_sub(sh0));
        self.room_entry = self
            .room_entry
            .max((self.room as usize).saturating_sub(sh0) as u32);
        self.ci_entry = self.ci_entry.max(self.max_ci.saturating_sub(pops0));
        // the model: C's registers 0..=A (the last is F's function slot) go below the old frame
        if !self.light {
            let mut below = Vec::with_capacity(b);
            for j in 0..b {
                let v = vm.st.get(StkId(cbase + j));
                below.push(self.val_of(&v));
            }
            self.retf_below.push_back(below);
        }
        let ch = self.closure_handle(ccl);
        self.fill_closure(ch);
        self.retf_funcs.push_back(ch);
        self.shift += b;
        // the slot map and the facts about slots move up by `b`
        let old = std::mem::take(&mut self.sm);
        let cn = usize::from(cp.maxstacksize);
        let len = (old.len() + b).max(cn);
        let mut nsm = SlotMap::new(len);
        let sh = if mutants::active("retf_slot_remap_off") {
            b + 1
        } else {
            b
        };
        for s in 0..old.len() {
            if s + sh >= len {
                break;
            }
            nsm.cur[s + sh] = old.cur[s];
            nsm.sload[s + sh] = old.sload[s];
            nsm.entry_ty[s + sh] = old.entry_ty[s];
            nsm.set_written(s + sh, old.written[s]);
            nsm.last_read[s + sh] = old.last_read[s];
        }
        self.sm = nsm;
        let mut nk = vec![None; self.known.len() + b];
        let kb = if mutants::active("retf_known_unshifted") {
            0
        } else {
            b
        };
        for (s, t) in self.known.iter().enumerate() {
            nk[s + kb] = *t;
        }
        self.known = nk;
        if !self.side_const.is_empty() {
            let mut nc = vec![None; self.side_const.len() + b];
            for (s, c) in self.side_const.iter().enumerate() {
                nc[s + kb] = *c;
            }
            self.side_const = nc;
        }
        if !self.side_group.is_empty() {
            let mut ng = vec![None; self.side_group.len() + b];
            for (s, g) in self.side_group.iter().enumerate() {
                ng[s + kb] = *g;
            }
            self.side_group = ng;
        }
        // Shift slot-based parent table facts on RETF (just like `side_const`/`side_group`).
        if !self.side_mem.is_empty() {
            let shift_tab = |st: &mut super::exit::SideTab| -> bool {
                match st {
                    super::exit::SideTab::Slot(s) => match usize::from(*s)
                        .checked_add(kb)
                        .and_then(|v| u16::try_from(v).ok())
                    {
                        Some(ns) => {
                            *s = ns;
                            true
                        }
                        None => false,
                    },
                    super::exit::SideTab::Field { parent, .. } => match usize::from(*parent)
                        .checked_add(kb)
                        .and_then(|v| u16::try_from(v).ok())
                    {
                        Some(ns) => {
                            *parent = ns;
                            true
                        }
                        None => false,
                    },
                    super::exit::SideTab::Kptr(_) => true,
                }
            };
            self.side_mem.nomt.retain_mut(shift_tab);
            self.side_mem.asize.retain_mut(|(st, _)| shift_tab(st));
            self.side_mem.lsizenode.retain_mut(|(st, _)| shift_tab(st));
            self.side_mem.hrefk.retain_mut(|(st, _, _)| shift_tab(st));
            self.side_mem
                .mt_lcf
                .retain_mut(|(st, _, _, _)| shift_tab(st));
            self.side_tab_map.retain_mut(|(_, st)| shift_tab(st));
        }
        self.stale = std::mem::take(&mut self.stale)
            .into_iter()
            .map(|s| s + b)
            .collect();
        self.ls_memo.clear();
        // the results land in C's registers A.. (over the popped frame's function slot and first registers)
        let dest = if mutants::active("retf_results_dest_off") {
            ca + 1
        } else {
            ca
        };
        for (j, r) in vals.into_iter().enumerate() {
            self.def_abs(dest + j, r);
        }
        if wanted < 0 {
            let t = if mutants::active("retf_multret_top_unmapped") {
                nret
            } else {
                ca + nret
            };
            self.top_rel = Some(t);
        }
        // the frame stack is [C]; the root fields describe C
        let low = self.low_for(&cp)?;
        self.frames.clear();
        self.frames.push(RecFrame {
            ci: c_ci.as_ptr() as usize,
            func_abs: c_ci.r().func.0,
            proto: ckey,
            closure: ccl.as_ptr() as usize,
            base_off: 0,
            nslots: cn,
            call_pc: 0,
            nresults: 0,
            low,
            cref: NOREF,
            tail: false,
            vpending: None,
            vdelta: 0,
            nextra: 0,
            pc_shift: 0,
            pc_wanted: 0,
            mm: None,
            ectx: None,
            tfor: None,
            unr: false,
        });
        self.root_ci = c_ci.as_ptr() as usize;
        if !mutants::active("retf_root_func_stale") {
            self.root_func = c_ci.r().func.0;
        }
        self.proto = ckey;
        self.nslots = cn;
        if !mutants::active("retf_func_ref_stale") {
            self.func_ref = NOREF;
        }
        self.ext = (self.ext + b).max(cn);
        self.room += b as u32;
        self.max_ci = 0;
        self.reroot = Some(c_ci.as_ptr() as usize);
        self.first_store = None;
        Ok(Some(call_pc + 1))
    }

    /// N2c: would the `RETURN` of the frame based at stack index `base` close something (a registered to-be-closed variable, an open upvalue at
    /// or above `base`)?
    fn retf_closes(&self, vm: &Vm<'_>, base: usize) -> bool {
        use rn_core::jit_hooks::thread as thr;
        let th = jit_hooks::thread_ptr_ro(vm.st);
        let bp = vm.st.slot_ptr(StkId(base)) as usize;
        // SAFETY: `th` is the live `Thread` of the recording (`Thread` offsets from `jit_hooks::thread`); `openupval` is null or a live `UpVal`.
        unsafe {
            if th.add(thr::TBC_LEN).cast::<usize>().read_unaligned() != 0 {
                return true;
            }
            let uv = th.add(thr::OPENUPVAL).cast::<usize>().read_unaligned();
            uv != 0
                && ((uv as *const u8)
                    .add(rn_core::jit_layout::upval::V)
                    .cast::<usize>()
                    .read_unaligned())
                    >= bp
        }
    }

    /// The results `R[a .. a + nret]` of the current inlined frame move to the caller (see [`Rec::ret`]).
    fn ret_from(&mut self, vm: &Vm<'_>, a: usize, nret: usize) -> R<usize> {
        let d = self.cur_depth;
        if d > 0
            && self.frames[d].unr
            && !(self.cfg.sidepush
                && (!self.cfg.fn_root || (self.cfg.sidesub && self.cfg.side.is_some()))
                && self.frames[d].proto_loops())
        {
            // (section 75.10, `sidepush`: outside function-entry recordings a chain frame may return: it is then an ordinary inlined frame that
            // is gone before any push)
            // E1: a frame of the unroll chain returns before its self-call: the chain is broken (the trace would bake a leaf path into the
            // inlined levels); the recording fails as `Unroll`
            return Err(AbortReason::Unroll);
        }
        if self.frames[d].pc_shift != 0 {
            return self.pcall_ret(vm, a, nret);
        }
        let (wanted, fb, nslots, call_pc, vdelta) = {
            let f = &self.frames[d];
            (f.nresults as i32, f.base_off, f.nslots, f.call_pc, f.vdelta)
        };
        let mm = self.frames[d].mm;
        let tfor = self.frames[d].tfor;
        // P-E: a vararg frame returns its results to the *original* function slot (`ci.func -= delta`)
        let vdelta = if mutants::active("vararg_ret_dest") {
            0
        } else {
            vdelta
        };
        let dest = fb - 1 - vdelta;
        let nmove = if wanted < 0 { nret } else { wanted as usize };
        if wanted < 0 {
            self.need_ext(fb + a + nret)?;
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let mut vals = Vec::with_capacity(nmove);
        for j in 0..nmove {
            // (P-E: the values of a `RETURN B=0` after a `VARARG C=0` may lie beyond the frame's `maxstacksize`)
            vals.push(if j < nret {
                self.rd_slot(vm, fb + a + j)?.0
            } else {
                nil
            });
        }
        self.frames.pop();
        self.next_depth = d - 1;
        if mutants::active("popped_frame_drop") {
            // mutant: the popped frame's registers are forgotten (the snapshots after the return omit them)
            for s in fb..fb + nslots {
                self.sm.undef(s);
            }
        }
        let first = vals.first().copied();
        for (j, r) in vals.into_iter().enumerate() {
            self.def_abs(dest + j, r);
        }
        if wanted < 0 {
            // `post_call` leaves `top` after the last result: the next instruction reads it
            self.top_rel = Some(dest + nret);
        }
        if let Some(tf) = tfor {
            return self.tfor_after_ret(
                call_pc as usize,
                tf,
                first.ok_or(AbortReason::Diverge)?,
                d - 1,
            );
        }
        match mm {
            Some(MmFin::Reg(r)) => {
                // N3: `mm_return` completes the caller's instruction: the result also lands in its target register
                if !mutants::active("mm_result_skip") {
                    let v = first.ok_or(AbortReason::Diverge)?;
                    let cb = self.frames[d - 1].base_off;
                    self.def_abs(
                        cb + usize::from(r) + usize::from(mutants::active("mm_result_slot_off")),
                        v,
                    );
                }
            }
            Some(MmFin::Cond(k)) => {
                // N3: the comparison's condition is the truth value of the first result (its type is a recorded fact: the value was
                // produced on the recorded path); `mm_return` skips the `JMP` when the condition differs from `k`, else dispatches it
                let v = first.ok_or(AbortReason::Diverge)?;
                let cond = !falsy(self.b.ir.ty_of(v)) != mutants::active("mm_cond_inverted");
                if cond != k {
                    return Ok(call_pc as usize + 2);
                }
                self.mm_jmp = true;
                return Ok(call_pc as usize + 1);
            }
            Some(MmFin::Drop) | None => {}
        }
        Ok(call_pc as usize + 1)
    }

    /// `VARARGPREP` of an inlined vararg callee (P-E), recorded as `luaT_adjustvarargs` performs it (the `CALL` pushed the
    /// frame with the pre-adjust layout; no guard is emitted here, so no snapshot sees that layout): the function and the
    /// fixed parameters are copied above the arguments (`totalargs + 1` slots up), the original parameters are erased,
    /// `R[numparams]` of the new frame is nil, and the frame's function slot, base and `CallInfo::func` move up.
    fn varargprep(&mut self, vm: &Vm<'_>, idx: usize) -> R<usize> {
        let d = self.cur_depth;
        let Some(total) = self.frames[d].vpending else {
            return Err(AbortReason::Vararg); // a vararg root frame: `nextraargs` is a runtime value
        };
        let np = usize::from(vm.cl.proto().numparams);
        let base_rel = self.frames[d].base_off;
        let nslots = self.frames[d].nslots;
        let cref = self.frames[d].cref;
        let delta = total + 1;
        let nb = base_rel + delta;
        self.need_ext(nb + nslots + 1)?;
        let mut params = Vec::with_capacity(np);
        for j in 0..np {
            params.push(self.rd_slot(vm, base_rel + j)?.0);
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        self.def_abs(nb - 1, cref);
        for (j, r) in params.into_iter().enumerate() {
            self.def_abs(nb + j, r);
            if !mutants::active("vararg_orig_not_nilled") {
                self.def_abs(base_rel + j, nil);
            }
        }
        self.def_abs(nb + np, nil);
        let shift = if mutants::active("vararg_delta_off") {
            delta + 1
        } else {
            delta
        };
        let f = &mut self.frames[d];
        f.vpending = None;
        f.vdelta = delta;
        f.nextra = total - np;
        f.base_off = base_rel + shift;
        f.func_abs += shift;
        Ok(idx + 1)
    }

    /// `VARARG A C` in an inlined vararg frame (P-E): the hidden arguments are slots below the frame's function slot, and
    /// their number is a recorder constant (the inlined `CALL`'s argument count), so this is a plain copy: `C - 1` values
    /// (nil-filled), or (`C == 0`) all of them with an explicit `top` after the last.
    fn vararg_op(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        let d = self.cur_depth;
        let (vdelta, nextra, base, nslots) = {
            let f = &self.frames[d];
            (f.vdelta, f.nextra, f.base_off, f.nslots)
        };
        #[cfg(not(rustynail_lua54))]
        if i.k() != 0 {
            return Err(AbortReason::Vararg); // the vararg table
        }
        if vdelta == 0 {
            return Err(AbortReason::Vararg);
        }
        let a = i.a() as usize;
        let n = i.c() as i32 - 1;
        let cnt = if n < 0 { nextra } else { n as usize };
        if n >= 0 && a + cnt > nslots {
            return Err(AbortReason::Diverge);
        }
        let hidden0 = base - 1 - nextra;
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let mut vals = Vec::with_capacity(cnt);
        for j in 0..cnt {
            vals.push(if j < nextra {
                self.rd_slot(vm, hidden0 + j)?.0
            } else {
                nil
            });
        }
        if n < 0 {
            self.need_ext(base + a + nextra + 1)?;
            // `get_varargs` runs `check_stack(nextra)` with `top = ci.top` (`protect!`): the slow path grows the stack
            if !mutants::active("vararg_room_skip") {
                self.room = self.room.max((base + nslots + nextra) as u32);
            }
        }
        for (j, r) in vals.into_iter().enumerate() {
            let r = if j == 0 && mutants::active("vararg_first_nil") {
                nil
            } else {
                r
            };
            self.def_abs(base + a + j, r);
        }
        if n < 0 {
            let t = base + a + nextra + usize::from(mutants::active("vararg_top_off"));
            self.top_rel = Some(t);
        }
        Ok(idx + 1)
    }

    /// N7: `ipairs(t)` / `pairs(t)`, the call that creates the state of a generic `for`. The native (`base_ipairs` / `base_pairs`)
    /// pushes `(ipairs_aux, t, 0)` / `(next, t, nil[, nil])` above its arguments (`nil, nil` in 5.5: the closing value) and returns them; the
    /// recorder reproduces the pushes and the moved results under an identity guard on the callee. `ipairs` accepts any value (`luaL_checkany`:
    /// it only needs an argument; the iteration indexes through metamethods, which `TFORCALL` refuses by itself). `pairs` of a table without
    /// metatable has no `__pairs` to honour: the metatable pointer is guarded to be nil (a table with a metatable stays a `MetaTable` abort,
    /// the absence of `__pairs` in a metatable cannot be guarded); another type is not recorded (`__pairs` of its metatable, the error).
    #[allow(clippy::too_many_arguments)]
    fn gfor_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
        pairs: bool,
    ) -> R<usize> {
        if nargs == 0 {
            return Err(self.nyi()); // "bad argument #1 to 'ipairs' (table expected, got no value)"
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (tr, ty) = self.rd(vm, a + 1)?;
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let res: Vec<Ref> = if pairs {
            if ty != Ty::Tab {
                return Err(self.nyi());
            }
            let t = vm.slot(a + 1).as_table().ok_or(AbortReason::Diverge)?;
            if t.metatable().is_some() {
                return Err(AbortReason::MetaTable);
            }
            if !mutants::active("gfor_pairs_meta_skip") {
                let mt = self.fload(tr, Field::Metatable, Ty::P64)?;
                let z = self.kint(0);
                self.guard(TOp::Eq, Ty::I64, mt, z, 0)?;
            }
            let next =
                jit_hooks::builtin_next() + usize::from(mutants::active("gfor_wrong_iterator"));
            let kn = self.b.ir.konst(KVal::Ptr(next as u64, PtrKind::Builtin));
            let mut v = vec![kn, tr, nil];
            if !cfg!(rustynail_lua54) {
                v.push(nil);
            }
            if mutants::active("gfor_result_count") {
                v.pop();
            }
            v
        } else {
            let aux = jit_hooks::builtin_ipairs_aux();
            let kn = self.b.ir.konst(KVal::Ptr(aux as u64, PtrKind::Builtin));
            let z = self.kint(i64::from(mutants::active("gfor_ipairs_start_one")));
            vec![kn, tr, z]
        };
        // the native's pushes land above its arguments (dead slots the interpreter's stack holds)
        self.need_ext(top_rel + res.len() + 1)?;
        for (j, &r) in res.iter().enumerate() {
            self.def_abs(top_rel + j, r);
        }
        self.lib_tail(idx, func_rel, top_rel, &res, false, wanted)
    }

    /// `select(n, ...)` / `select('#', ...)` with the argument count known at record time (P-E; the `...` of an inlined
    /// vararg frame or any fixed argument list): the callee-identity guard on the registered `select`, a guard on the
    /// selector, then pure slot moves. `'#'` pushes the count (the native's push above its arguments, then the result
    /// move); an integer selector `i` returns the arguments from `i` on, which are already on the stack.
    fn select_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs == 0 {
            return Err(self.nyi()); // "bad argument #1"
        }
        let d = self.cur_depth;
        let func_rel = self.frames[d].base_off + a;
        let top_rel = func_rel + 1 + nargs;
        self.need_ext(top_rel + 1)?;
        let (cr, _) = self.rd(vm, a)?;
        let kb = self.b.ir.konst(KVal::Ptr(addr as u64, PtrKind::Builtin));
        if !mutants::active("callee_guard_skip") {
            self.entry_guard(TOp::Eqref, Ty::I64, cr, kb, 0)?;
        }
        let (sr, sty) = self.rd(vm, a + 1)?;
        let vsel = vm.slot(a + 1);
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let mut res: Vec<Ref> = Vec::new();
        match sty {
            Ty::ShrStr => {
                let s = vsel.as_strref().ok_or(AbortReason::Diverge)?;
                if s.get().as_bytes() != b"#" {
                    return Err(self.nyi());
                }
                if !mutants::active("select_guard_skip") {
                    let kp = self
                        .b
                        .ir
                        .konst(KVal::Ptr(payload_bits(&vsel, sty), PtrKind::Raw));
                    let kr = self.b.emit_raw(Ins {
                        op: TOp::Kptr,
                        t: Ty::ShrStr,
                        flags: 0,
                        a: kp,
                        b: NOREF,
                        prev: NOREF,
                        aux: 0,
                    })?;
                    self.guard(TOp::Eqref, Ty::I64, sr, kr, 0)?;
                }
                let cnt = nargs as i64 - 1 + i64::from(mutants::active("select_count_off"));
                let c = self.kint(cnt);
                // the native's push (`lua_pushinteger`) lands above its arguments
                self.def_abs(top_rel, c);
                res.push(c);
            }
            Ty::Int => {
                let i = vsel.as_int().ok_or(AbortReason::Diverge)?;
                let n = nargs as i64;
                let ii = if i < 0 {
                    i + n
                } else if i > n {
                    n
                } else {
                    i
                };
                if ii < 1 {
                    return Err(self.nyi()); // "index out of range"
                }
                if !mutants::active("select_guard_skip") {
                    let ki = self.kint(i);
                    self.guard(TOp::Eq, Ty::I64, sr, ki, 0)?;
                }
                let ii = ii as usize + usize::from(mutants::active("select_index_off"));
                for j in 0..(nargs.saturating_sub(ii)) {
                    res.push(self.rd_slot(vm, func_rel + 1 + ii + j)?.0);
                }
            }
            _ => return Err(self.nyi()),
        }
        // TR6c / TR6b for the native frame
        if !mutants::active("native_room_skip") {
            self.room = self.room.max((top_rel + LUA_MINSTACK) as u32);
        }
        if !mutants::active("native_ci_skip") {
            self.max_ci = self.max_ci.max((self.ci_depth(d) + 1) as u8);
        }
        let nmove = if wanted < 0 {
            res.len()
        } else {
            wanted as usize
        };
        self.need_ext(func_rel + nmove + 1)?;
        for j in 0..nmove {
            let r = res.get(j).copied().unwrap_or(nil);
            self.def_abs(func_rel + j, r);
        }
        if wanted < 0 {
            self.top_rel = Some(func_rel + res.len());
        }
        Ok(idx + 1)
    }

    /// P-O: `pcall(f, ...)` / `xpcall(f, msgh, ...)` of a non-vararg Lua closure `f`, the call stays inside the trace. The native
    /// (`base_pcall` / `base_xpcall`) rearranges its frame (`[pcall, true, f, args]`, `[xpcall, f, msgh, true, f, args]`) and runs
    /// `f` protected; on a normal return `finishpcall` hands `true` and the results to the caller. The recorder models exactly
    /// that: the callee frame lies `shift` slots above the native's function slot with the native's `CallInfo` in between
    /// (`RecFrame::pc_shift`), and every guard of the body takes the snapshot of the `CALL` itself (`PcallCtx`): an exit, which is
    /// the only way an error of the body can leave the trace, lands on the `CALL`, so the interpreter runs the real `pcall` and
    /// raises (or not) with its own error values, status, handler order, traceback and `__close` calls. That is sound because no
    /// side effect may precede any exit of the body ([`Rec::pcall_guard_check`]). One more guard keeps the C-stack depth of the
    /// real call in reach ([`lib::CCALLS`]).
    #[allow(clippy::too_many_arguments)]
    fn pcall_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
        x: bool,
    ) -> R<usize> {
        let need = if x { 2 } else { 1 };
        if nargs < need {
            return Err(self.nyi()); // "bad argument"
        }
        let Some(cl) = vm.slot(a + 1).as_lclosure() else {
            return self.stitch(idx, AbortReason::CFunc);
        };
        let p = cl.proto();
        let key = &*p as *const Proto as usize;
        let d = self.cur_depth;
        let max_depth = if self.cfg.max_depth == 0 {
            MAX_DEPTH
        } else {
            (self.cfg.max_depth as usize).min(super::exit::MAX_FRAMES)
        };
        if self.pcall.is_some()
            || p.is_vararg()
            || d >= max_depth
            || self.frames.iter().any(|f| f.proto == key)
            || self.frames.len() + 1 >= super::exit::MAX_FRAMES
        {
            return self.stitch(idx, AbortReason::CFunc);
        }
        if x {
            // `luaL_checktype(L, 2, LUA_TFUNCTION)`: the handler's type is guarded, anything else raises
            let t = vm.slot(a + 2).tag();
            let is_fn = vm.slot(a + 2).as_lclosure().is_some()
                || t == LUA_VLCF
                || vm.slot(a + 2).as_cclosure().is_some();
            if !is_fn {
                return Err(self.nyi());
            }
            self.rd(vm, a + 2)?;
        }
        let shift = if x { 4 } else { 2 } + usize::from(mutants::active("pcall_shift_off"));
        let nf = nargs - need;
        let func_rel = self.frames[d].base_off + a;
        let nat_top = func_rel + 1 + nargs;
        let fslot = func_rel + shift;
        let base_rel = fslot + 1;
        let top_rel = base_rel + nf;
        let nslots = usize::from(p.maxstacksize);
        self.need_ext(base_rel + nslots.max(nf) + 1)?;
        let low = self.low_for(&p)?;
        if !self.deps.iter().any(|k| k.0 == key) {
            self.deps.push(ProtoKey(key));
            self.want_dep.push(p.clone());
        }
        // identity of the native and of `f` (entry guards when TR6d allows)
        let (cr, _) = self.rd(vm, a)?;
        let kb = self.b.ir.konst(KVal::Ptr(addr as u64, PtrKind::Builtin));
        if !mutants::active("callee_guard_skip") {
            self.entry_guard(TOp::Eqref, Ty::I64, cr, kb, 0)?;
        }
        let (fr, _) = self.rd(vm, a + 1)?;
        let kp = self.b.ir.konst(KVal::Ptr(key as u64, PtrKind::Proto));
        if !mutants::active("callee_guard_skip") {
            self.entry_guard(TOp::Eqref, Ty::I64, fr, kp, 0)?;
        }
        // the C stack: `pcall_with` -> `ccall` adds one level
        if !mutants::active("pcall_ccalls_skip") {
            let k1 = self.kint(1);
            self.lib_op(lib::CCALLS, Ty::Int, k1, k1, None, usize::MAX)?;
        }
        // TR6c / TR6b: the native's frame (`LUA_MINSTACK` free slots, one `CallInfo`), `base_pcall`'s `check_stack`, then the
        // callee's frame (`stack_size - top > maxstacksize`, one more `CallInfo`)
        if !mutants::active("native_room_skip") {
            self.room = self.room.max((nat_top + LUA_MINSTACK) as u32);
        }
        if !mutants::active("pcall_room_skip") {
            self.room = self.room.max((top_rel + nslots) as u32);
        }
        if !mutants::active("native_ci_skip") {
            self.max_ci = self.max_ci.max((self.ci_depth(d) + 2) as u8);
        }
        // the state a guard of the body restores: before this `CALL`
        let ctx = PcallCtx {
            sm: self.sm.clone(),
            frames: self.frame_recs(),
            top: self.top_code(),
            pc: self.cur_pc,
            step: self.path.len() as u32 - 1,
            low: self.frames[d].low,
            snap: self.cur_snap,
            scan: self.b.ir.ins.len(),
            impure: false,
        };
        // the arguments of `f`, read before the native moves them up
        let mut args = Vec::with_capacity(nf);
        for j in 0..nf {
            args.push(self.rd_slot(vm, func_rel + 1 + need + j)?.0);
        }
        let tr = self.b.ir.konst(KVal::Pri(Ty::True));
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        self.first_store.get_or_insert(self.b.ir.ins.len());
        self.def_abs(fslot - 1, tr);
        self.def_abs(fslot, fr);
        for (j, r) in args.into_iter().enumerate() {
            self.def_abs(base_rel + j, r);
        }
        for j in nf..usize::from(p.numparams) {
            self.def_abs(base_rel + j, nil);
        }
        self.pcall = Some(ctx);
        self.frames.push(RecFrame {
            ci: 0,
            func_abs: vm.base + a + shift,
            proto: key,
            closure: cl.as_ptr() as usize,
            base_off: base_rel,
            nslots,
            call_pc: idx as u32,
            nresults: -1,
            low,
            cref: fr,
            tail: false,
            vpending: None,
            vdelta: 0,
            nextra: 0,
            pc_shift: shift,
            pc_wanted: wanted,
            mm: None,
            ectx: None,
            tfor: None,
            unr: false,
        });
        self.next_depth = d + 1;
        Ok(0)
    }

    /// P-O: the callee of an inlined protected call returns `R[a .. a + nret]`: `RETURN` puts them at its function slot, then
    /// `finishpcall` returns `true` and the results (the top `1 + nret` values of the native's frame, which already lie in
    /// place) and `poscall` moves them to the native's function slot, adjusted to the results the `CALL` wants.
    fn pcall_ret(&mut self, vm: &Vm<'_>, a: usize, nret: usize) -> R<usize> {
        let d = self.cur_depth;
        let (fb, shift, wanted, call_pc) = {
            let f = &self.frames[d];
            (f.base_off, f.pc_shift, f.pc_wanted, f.call_pc)
        };
        let fslot = fb - 1;
        let dest = fslot - shift;
        let mut src = Vec::with_capacity(nret + 1);
        let tr = self.sm.cur[fslot - 1];
        src.push(if tr == NOREF {
            self.b.ir.konst(KVal::Pri(Ty::True))
        } else {
            tr
        });
        for j in 0..nret {
            src.push(self.rd_slot(vm, fb + a + j)?.0);
        }
        self.frames.pop();
        self.next_depth = d - 1;
        self.pcall = None;
        self.need_ext(fslot + nret + 1)?;
        for j in 0..nret {
            self.def_abs(fslot + j, src[1 + j]);
        }
        let total = nret + 1;
        let nmove = if wanted < 0 { total } else { wanted as usize };
        self.need_ext(dest + nmove.max(total) + 1)?;
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        for k in 0..nmove {
            let r = src.get(k).copied().unwrap_or(nil);
            self.def_abs(dest + k, r);
        }
        if wanted < 0 {
            self.top_rel = Some(dest + total);
        }
        Ok(call_pc as usize + 1)
    }

    /// `table.pack(...)` with the argument count known at record time (P-E2): the callee-identity guard on the registered
    /// `tpack`, then what `tpack` does as IR: `TNEW` with array size `n` and a one-node hash part
    /// (`new_table_sized(n, 1)`), `n` array stores, and the field `n` inserted through `NEWREF` + `HSTORE` into the free
    /// node. The key string must be a constant of the current prototype (it is kept alive by the traces' dependency on
    /// it; the recorder never creates or pins a string), otherwise the call stays a stitching C call. The native pushes
    /// the table above its arguments and the call moves it to the function slot (TR3); the native frame needs
    /// `LUA_MINSTACK` free slots and a spare `CallInfo`. An allocation the interpreter would have to step the collector
    /// for (or that fails) exits before the `CALL` (the guard on `TNEW`), tier 1 then runs the real function.
    fn pack_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        let _ = idx;
        if nargs > MAX_PACK || wanted > 1 {
            return self.stitch(idx, AbortReason::CFunc);
        }
        // the key "n": a short-string constant of the current prototype
        let Some(nk) = vm.k.iter().find_map(|v| {
            (ty_of_value(v) == Some(Ty::ShrStr))
                .then(|| v.as_strref())
                .flatten()
                .filter(|s| s.get().as_bytes() == b"n")
        }) else {
            return self.stitch(idx, AbortReason::CFunc);
        };
        let nkv =
            vm.k.iter()
                .find(|v| v.as_strref().is_some_and(|s| s.get().as_bytes() == b"n"))
                .copied()
                .ok_or(AbortReason::Diverge)?;
        if self.elems.saturating_add(nargs) > self.cfg.max_model_elems {
            return Err(AbortReason::Charge);
        }
        let d = self.cur_depth;
        let func_rel = self.frames[d].base_off + a;
        let top_rel = func_rel + 1 + nargs;
        self.need_ext(top_rel + 1)?;
        let (cr, _) = self.rd(vm, a)?;
        let kb = self.b.ir.konst(KVal::Ptr(addr as u64, PtrKind::Builtin));
        if !mutants::active("callee_guard_skip") {
            self.entry_guard(TOp::Eqref, Ty::I64, cr, kb, 0)?;
        }
        let mut vals = Vec::with_capacity(nargs);
        for j in 0..nargs {
            vals.push(self.rd_slot(vm, func_rel + 1 + j)?);
        }
        self.first_store.get_or_insert(self.b.ir.ins.len());
        // `new_table_sized(n, 1)`: array part `n`, hash part of one node (NEWTABLE's B = log2(1) + 1)
        let asize = nargs as u32 + u32::from(mutants::active("pack_asize_off"));
        let t = self
            .b
            .emit_flags(TOp::Tnew, Ty::Tab, 0, 1 as Ref, NOREF, asize)?;
        let z = self.kint(0);
        if !mutants::active("tnew_ne_guard_skip") {
            self.guard(TOp::Ne, Ty::I64, t, z, 0)?;
        }
        self.post_slot = Some(vm.base + a);
        if nargs > 0 {
            let arr = self.fload(t, Field::Array, Ty::P64)?;
            for (j, v) in vals.iter().enumerate() {
                let u = self.kint(j as i64);
                #[cfg(rustynail_lua54)]
                if !mutants::active("atouch_skip") {
                    self.ins(TOp::Atouch, Ty::Nil, t, u)?;
                }
                let aref = self.ins(TOp::Aref, Ty::P64, arr, u)?;
                self.astore(aref, v.0)?;
                if collectable(v.1) {
                    self.ins(TOp::Tbar, Ty::I64, t, v.0)?;
                }
            }
        }
        // `raw_set_str(t, "n", nargs)`: the key is absent from the fresh table, whose one node is free
        let key = self
            .b
            .ir
            .konst(KVal::Ptr(payload_bits(&nkv, Ty::ShrStr), PtrKind::Raw));
        let nr = self.ins(TOp::Newref, Ty::P64, t, key)?;
        if !mutants::active("newref_ne_guard_skip") {
            self.guard(TOp::Ne, Ty::I64, nr, z, 0)?;
        }
        self.newref_keys.push_back(nk);
        if !self.cfg.lockstep {
            self.ls_tabs.push_back(None);
        }
        if TraceIr::is_ins(t) && !mutants::active("nr_img_record_skip") {
            self.nr_img.insert(t, None);
        }
        self.newref_exp.push_back(None);
        let cnt = self.kint(nargs as i64 + i64::from(mutants::active("pack_n_off")));
        self.ins(TOp::Hstore, Ty::I64, nr, cnt)?;
        // TR6c / TR6b for the native frame; the native's push (the table) lands above its arguments
        if !mutants::active("native_room_skip") {
            self.room = self.room.max((top_rel + LUA_MINSTACK) as u32);
        }
        if !mutants::active("native_ci_skip") {
            self.max_ci = self.max_ci.max((self.ci_depth(d) + 1) as u8);
        }
        self.def_abs(top_rel, t);
        // what the native leaves above its own push (scratch of `new_table_sized` / `raw_set_*`) is not modelled: stale
        for slot in top_rel + 1..self.sm.len() {
            self.stale.insert(slot);
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let nmove = if wanted < 0 { 1 } else { wanted as usize };
        self.need_ext(func_rel + nmove.max(1) + 1)?;
        for j in 0..nmove {
            self.def_abs(func_rel + j, if j == 0 { t } else { nil });
        }
        if wanted < 0 {
            self.top_rel = Some(func_rel + 1);
        }
        Ok(idx + 1)
    }

    /// The `math` intrinsics `sqrt abs floor ceil min max` (TR12), called with the fixed argument count (1; `min` /
    /// `max`: 2): guards on the callee (`EQREF callee, KPTR builtin`, an entry guard when TR6d allows) and the
    /// argument types, then typed IR. The interpreter's native call pushes its result above the arguments and moves it
    /// to the function slot, so besides the results the slot `func + 1 + nargs` holds a copy (TR3); the native frame
    /// needs `LUA_MINSTACK` free slots and a spare `CallInfo` (TR6c / TR6b, mutants `native_room_skip` /
    /// `native_ci_skip`).
    #[allow(clippy::too_many_arguments)]
    fn intrinsic(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        kind: u8,
        addr: usize,
    ) -> R<usize> {
        use jit_hooks::intr as I;
        let two = matches!(kind, I::MIN | I::MAX);
        // F1: `min` / `max` of three or more arguments fold pairwise (`math_min`: `imin` starts from the first argument)
        let nary = two && self.cfg.f1math && nargs >= 2;
        if nargs != if two { 2 } else { 1 } && !nary {
            return Err(self.nyi()); // fewer arguments raise, more are ignored: not recorded
        }
        let d = self.cur_depth;
        let func_rel = self.frames[d].base_off + a;
        let top_rel = func_rel + 1 + nargs;
        self.need_ext(top_rel + 1)?;
        let (cr, _) = self.rd(vm, a)?;
        let kb = self.b.ir.konst(KVal::Ptr(addr as u64, PtrKind::Builtin));
        if !mutants::active("callee_guard_skip") {
            self.entry_guard(TOp::Eqref, Ty::I64, cr, kb, 0)?;
        }
        let x = self.rd(vm, a + 1)?;
        let vx = vm.slot(a + 1);
        let y = if two {
            Some((self.rd(vm, a + 2)?, vm.slot(a + 2)))
        } else {
            None
        };
        let mut more: Vec<((Ref, Ty), Value)> = Vec::new();
        if nary {
            for k in 3..=nargs {
                more.push((self.rd(vm, a + k)?, vm.slot(a + k)));
            }
        }
        let num = |t: Ty| matches!(t, Ty::Int | Ty::Num);
        if !num(x.1) || y.is_some_and(|(y, _)| !num(y.1)) || more.iter().any(|(m, _)| !num(m.1)) {
            return Err(self.non_number(x.1, y.map_or(Ty::Int, |(y, _)| y.1)));
        }
        let (res, rty): (Ref, Ty) = match kind {
            I::SIN | I::COS | I::EXP | I::LOG => {
                // F1: a pure helper call (the same `f64` function as the library's, no call frame)
                let xf = self.num_of(x.0, x.1)?;
                let which = match kind {
                    I::SIN => interp::CALLN_SIN,
                    I::COS => interp::CALLN_COS,
                    I::EXP => interp::CALLN_EXP,
                    _ => interp::CALLN_LOG,
                };
                (self.b.emit(TOp::Calln, Ty::Num, xf, NOREF, which)?, Ty::Num)
            }
            I::SQRT => {
                let xf = self.num_of(x.0, x.1)?;
                (self.ins(TOp::Fsqrt, Ty::Num, xf, NOREF)?, Ty::Num)
            }
            I::ABS => match x.1 {
                Ty::Num => (self.ins(TOp::Fabs, Ty::Num, x.0, NOREF)?, Ty::Num),
                _ => {
                    // `wrapping_abs`: the observed sign is guarded (the IR has no integer abs)
                    let z = self.kint(0);
                    if vx.as_int().unwrap_or(0) >= 0 {
                        self.guard(TOp::Ge, Ty::I64, x.0, z, 0)?;
                        (x.0, Ty::Int)
                    } else {
                        self.guard(TOp::Lt, Ty::I64, x.0, z, 0)?;
                        (self.ins(TOp::Neg, Ty::Int, x.0, NOREF)?, Ty::Int)
                    }
                }
            },
            I::FLOOR | I::CEIL => match x.1 {
                Ty::Int => (x.0, Ty::Int),
                _ => {
                    let f = vx.as_float().unwrap_or(f64::NAN);
                    let obs = if kind == I::FLOOR {
                        f.floor()
                    } else {
                        f.ceil()
                    };
                    if float_to_int(obs, F2I::Eq).is_none() {
                        return Err(self.nyi()); // `pushnumint` would push a float: not recorded
                    }
                    let fl = if self.cfg.f1floor
                        && (kind == I::FLOOR || mutants::active("f1_ceil_as_floor"))
                    {
                        self.ins(TOp::Ffloor, Ty::Num, x.0, NOREF)?
                    } else if self.cfg.f1floor {
                        // ceil(x) = -floor(-x), exactly
                        let n = self.ins(TOp::Fneg, Ty::Num, x.0, NOREF)?;
                        let q = self.ins(TOp::Ffloor, Ty::Num, n, NOREF)?;
                        self.ins(TOp::Fneg, Ty::Num, q, NOREF)?
                    } else if kind == I::FLOOR {
                        self.b
                            .emit(TOp::Calln, Ty::Num, x.0, NOREF, interp::CALLN_FLOOR)?
                    } else {
                        // ceil(x) = -floor(-x), exactly
                        let n = self.ins(TOp::Fneg, Ty::Num, x.0, NOREF)?;
                        let q = self
                            .b
                            .emit(TOp::Calln, Ty::Num, n, NOREF, interp::CALLN_FLOOR)?;
                        self.ins(TOp::Fneg, Ty::Num, q, NOREF)?
                    };
                    (self.guard(TOp::F2iExact, Ty::Int, fl, NOREF, 0)?, Ty::Int)
                }
            },
            _ => {
                let (y, vy) = y.expect("two arguments");
                // (accumulator, observed value) after each argument: `max = (acc < next) ? next : acc` (`min`: `next < acc`)
                let mut acc = (x.0, x.1, vx);
                let mut rest = vec![(y, vy)];
                rest.extend(more.iter().copied());
                for (nx, vnx) in rest {
                    if acc.1 != nx.1 {
                        // K1: mixed integer / float. `math_max` keeps the *original* argument (`lua_pushvalue`) of the winning compare
                        // (`lua_compare(LT)`, exact for any int/float pair): the recorded `compare` guard decides the direction and the
                        // result takes the type of that branch (a lossy int conversion beyond +-2^53 is not recorded, in `compare`)
                        let vacc = acc.2;
                        let (p, q, vp, vq) = if kind == I::MIN {
                            ((nx.0, nx.1), (acc.0, acc.1), &vnx, &vacc) // min: take b iff b < a
                        } else {
                            ((acc.0, acc.1), (nx.0, nx.1), &vacc, &vnx) // max: take b iff a < b
                        };
                        // (MUTANT `k1_mix_le`: `<=`, wrong on ties: `max(2, 2.0)` is the integer 2)
                        let cmp = if mutants::active("k1_mix_le") {
                            Cmp::Le
                        } else {
                            Cmp::Lt
                        };
                        let take_b =
                            self.compare(cmp, p, q, vp, vq)? && !mutants::active("k1_mix_take_a");
                        if take_b {
                            acc = (nx.0, nx.1, vnx);
                        }
                        continue;
                    }
                    if acc.1 == Ty::Num {
                        // Lua: min = (b < a) ? b : a, max = (a < b) ? b : a; `Fmin` / `Fmax` return their *second* operand
                        // unless the first is strictly smaller / larger, so the operands are passed as (b, a) (J4 M4)
                        let op = if kind == I::MIN { TOp::Fmin } else { TOp::Fmax };
                        let r = if mutants::active("f1_minmax_order") {
                            self.ins(op, Ty::Num, acc.0, nx.0)?
                        } else {
                            self.ins(op, Ty::Num, nx.0, acc.0)?
                        };
                        let (fa, fb) = (
                            acc.2.as_float().unwrap_or(f64::NAN),
                            vnx.as_float().unwrap_or(f64::NAN),
                        );
                        let take_b = if kind == I::MIN { fb < fa } else { fa < fb };
                        acc = (r, Ty::Num, if take_b { vnx } else { acc.2 });
                    } else {
                        let (xi, yi) = (acc.2.as_int().unwrap_or(0), vnx.as_int().unwrap_or(0));
                        // min: take b iff b < a; max: take b iff a < b
                        let take_b = if kind == I::MIN { yi < xi } else { xi < yi };
                        let (lo, hi) = if kind == I::MIN {
                            (nx.0, acc.0)
                        } else {
                            (acc.0, nx.0)
                        };
                        if take_b {
                            self.guard(TOp::Lt, Ty::I64, lo, hi, 0)?;
                            acc = (nx.0, Ty::Int, vnx);
                        } else {
                            self.guard(TOp::Ge, Ty::I64, lo, hi, 0)?;
                        }
                    }
                }
                (acc.0, acc.1)
            }
        };
        let _ = rty;
        // TR6c / TR6b for the native frame
        if !mutants::active("native_room_skip") {
            self.room = self.room.max((top_rel + LUA_MINSTACK) as u32);
        }
        if !mutants::active("native_ci_skip") {
            self.max_ci = self.max_ci.max((self.ci_depth(d) + 1) as u8);
        }
        // effects (after every guard): the native's push, then the moved results
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let c = self.pushed_copy(func_rel, top_rel, wanted, res);
        self.def_abs(top_rel, c);
        // F1: the copy above the result is dead; a collector step in the native (a string allocated by the next call, `luaD_shrinkstack`'s
        // clearing of the dead slice) may nil it in the VM, so the lockstep leaves it out
        self.stale.insert(top_rel);
        let nmove = if wanted < 0 { 1 } else { wanted as usize };
        for j in 0..nmove {
            self.def_abs(func_rel + j, if j == 0 { res } else { nil });
        }
        if wanted < 0 {
            self.top_rel = Some(func_rel + 1); // F4: `post_call` leaves `top` after the one result
        }
        Ok(idx + 1)
    }

    /// `CONCAT A B` of two or three operands that are non-empty strings or numbers (F3b). The interpreter converts the
    /// numbers in place, from the top down (`luaO_tostring`: an interned short string each), then builds one string from
    /// all operands. The recording does the same with class-A helpers: a `SNEW` per number operand (the converted string
    /// replaces the operand's register), then one `CONCAT` of the strings, each with the "nothing done: exit" guard on the
    /// snapshot of the instruction. The interpreter checks the collector once, behind the whole instruction; each helper
    /// checks that its own allocation fits, and the totals only grow, so the last helper's check is the interpreter's. An
    /// exit after an earlier helper allocated leaves interned strings that the interpreter's re-execution finds again.
    /// Section 127B.2 (`closrec`): `CLOSURE A Bx` as the class-A helper `LIB closure` (`a` = the child prototype, `b` / third = the values of
    /// at most two captured registers). The helper builds the closure with *closed* upvalues holding those values. That equals the interpreter's
    /// open upvalues only while nothing can observe the difference: every upvalue is captured from the stack (`instack`), the instruction right
    /// behind is the frame's `RETURN` of the closure (its `luaF_close` would close exactly these upvalues with exactly these values, and no guard,
    /// call or store lies in between), the frame was entered by the trace (an inlined frame, or the root frame of a function-entry family, so no
    /// interpreter code made open upvalues in it before) and the interpreter has none in it now. A closure without upvalues needs none of that.
    /// Not sunk: the closure is a real allocation (the helper returns 0 when the collector's debt says no; the guard then exits before the
    /// instruction and the interpreter runs it).
    fn closure_op(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        let a = i.a() as usize;
        let p = vm.cl.proto();
        // section 129B.1 (`closrec` bit 1): a main-chunk parent (the closure is marked by a `CLUPV` with index 255), upvalues inherited from
        // the enclosing closure (its `UpVal`, shared as `push_closure` shares it), more than two upvalues (`CLUPV` per upvalue from the third)
        let ext = self.cfg.closrec_ext;
        let main = p.linedefined == 0;
        if main && !ext {
            // (`push_closure` marks closures the main chunk makes)
            return Err(self.nyi());
        }
        let sub = *p
            .protos()
            .get(i.bx() as usize)
            .ok_or(AbortReason::Diverge)?;
        let descs = sub.upvalue_descs();
        if (!ext && (descs.len() > 2 || descs.iter().any(|d| !d.instack))) || descs.len() > 16 {
            return Err(self.nyi());
        }
        if descs.iter().any(|d| d.instack) {
            let ni = Instruction(*vm.code.get(idx + 1).ok_or(AbortReason::Diverge)?);
            let returns_it = match ni.opcode() {
                Some(OpCode::Return1) => ni.a() as usize == a,
                Some(OpCode::Return) => ni.a() as usize == a && ni.b() == 2,
                _ => false,
            };
            let entered = self.cur_depth > 0 || self.cfg.fn_root;
            let returns_it = returns_it || mutants::active("closrec_any_next");
            if !returns_it || !entered || !vm.st.jit_close_is_noop(StkId(vm.base)) {
                return Err(self.nyi());
            }
        }
        let mut vals = vec![NOREF; descs.len()];
        for (j, d) in descs.iter().enumerate() {
            if !d.instack {
                // (the enclosing closure's `UpVal` as a pointer: only a cell outside the trace's frames, whose `UREF` is the object itself)
                match self.uref(vm, d.idx as usize)? {
                    UvAcc::Cell(u) => vals[j] = u,
                    UvAcc::Slot(_) => return Err(self.nyi()),
                }
                continue;
            }
            let (r, t) = self.rd(vm, d.idx as usize)?;
            if !matches!(
                t,
                Ty::Int | Ty::Num | Ty::ShrStr | Ty::LngStr | Ty::Tab | Ty::Lcf
            ) {
                return Err(self.nyi());
            }
            vals[j] = r;
        }
        if descs.len() >= 2 && mutants::active("closrec_swap_vals") {
            vals.swap(0, 1);
        }
        self.storm_check()?;
        let kp = self
            .b
            .ir
            .konst(KVal::Ptr(sub.as_ptr() as u64, PtrKind::Raw));
        let z = self.kint(0);
        let b = vals.first().copied().unwrap_or(z);
        let third = vals.get(1).copied();
        let mut r = self.lib_op(lib::CLOSURE, Ty::Lcf, kp, b, third, vm.base + a)?;
        for (j, &v) in vals.iter().enumerate().skip(2) {
            let kj = self.kint(j as i64);
            r = self.lib_op(lib::CLUPV, Ty::Lcf, r, v, Some(kj), vm.base + a)?;
        }
        if main {
            let kj = self.kint(255);
            r = self.lib_op(lib::CLUPV, Ty::Lcf, r, z, Some(kj), vm.base + a)?;
        }
        self.def(a, r);
        // section 129B.1: the interpreter's `checkGC(L, ra + 1)` right behind clears the dead slice above `A` when it steps (GC stress): like
        // `NEWTABLE` / `CONCAT`, the lockstep does not compare those slots
        let a_root = self.frames[self.cur_depth].base_off + a;
        for slot in a_root + 1..self.sm.len() {
            self.stale.insert(slot);
        }
        Ok(idx + 1)
    }

    fn concat(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        let a = i.a() as usize;
        let n = i.b() as usize;
        if !(2..=3).contains(&n) {
            return Err(self.nyi());
        }
        if self.cfg.mm && n == 2 && (vm.slot(a).is_table() || vm.slot(a + 1).is_table()) {
            return self.mm_concat(vm, idx, a);
        }
        if self.cfg.fmt0 && n == 2 {
            // section 78.1 (`stitch` bit 4): `"" .. s` / `s .. ""` of a string `s` is `s` itself (`luaV_concat`'s empty-operand shortcuts)
            let (x, y) = (vm.slot(a), vm.slot(a + 1));
            let empty = |v: &Value| v.as_strref().is_some_and(|s| s.get().is_empty());
            let is_str = |v: &Value| matches!(ty_of_value(v), Some(Ty::ShrStr | Ty::LngStr));
            let pick = if empty(&x) && is_str(&y) {
                Some((a, a + 1))
            } else if empty(&y) && is_str(&x) {
                Some((a + 1, a))
            } else {
                None
            };
            if let Some((e, o)) = pick {
                let (er, et) = self.rd(vm, e)?;
                let (or, ot) = self.rd(vm, o)?;
                if et != Ty::ShrStr || !matches!(ot, Ty::ShrStr | Ty::LngStr) {
                    return Err(self.nyi());
                }
                let er_k = TraceIr::is_const(er)
                    || (TraceIr::is_ins(er) && self.b.ir.at(er).op == TOp::Kptr);
                if !er_k && !mutants::active("concat_empty_guard_skip") {
                    let ev = vm.slot(e);
                    let k = self
                        .b
                        .ir
                        .konst(KVal::Ptr(payload_bits(&ev, Ty::ShrStr), PtrKind::Raw));
                    self.guard(TOp::Eqref, Ty::I64, er, k, 0)?;
                }
                self.def(a, or);
                // (the interpreter's `check_gc` behind the instruction, as for every `CONCAT`)
                let a_root = self.frames[self.cur_depth].base_off + a;
                for slot in a_root + 1..self.sm.len() {
                    self.stale.insert(slot);
                }
                return Ok(idx + 1);
            }
        }
        let mut ops = [(NOREF, Ty::Nil); 3];
        let mut tl = 0usize;
        for (j, op) in ops.iter_mut().enumerate().take(n) {
            *op = self.rd(vm, a + j)?;
            let v = vm.slot(a + j);
            let l = match op.1 {
                Ty::ShrStr | Ty::LngStr => v.as_strref().ok_or(AbortReason::Diverge)?.get().len(),
                Ty::Int => {
                    rn_core::number::tostring(rn_core::number::Number::Int(v.as_int().unwrap_or(0)))
                        .as_bytes()
                        .len()
                }
                Ty::Num => rn_core::number::tostring(rn_core::number::Number::Float(
                    v.as_float().unwrap_or(0.0),
                ))
                .as_bytes()
                .len(),
                _ => return Err(AbortReason::Metamethod), // `__concat`, or an error
            };
            if l == 0 || l > (1 << 40) {
                return Err(self.nyi()); // an empty string: the interpreter returns another operand (its general path)
            }
            tl += l;
        }
        // constant strings in, constant string out (`"hello " .. "tweet"` behind an inlined call): the result is the interned
        // string, so no helper call and no allocation. A string-table miss records the `CONCAT` as usual.
        if tl <= rn_core::string::MAX_SHORT_LEN
            && ops[..n].iter().all(|&(r, t)| {
                t == Ty::ShrStr && TraceIr::is_ins(r) && self.b.ir.at(r).op == TOp::Kptr
            })
            && concat_fold_on()
        {
            let mut buf = [0u8; rn_core::string::MAX_SHORT_LEN];
            let mut off = 0;
            for j in 0..n {
                let s = vm.slot(a + j).as_strref().ok_or(AbortReason::Diverge)?;
                let b = s.get().as_bytes();
                buf[off..off + b.len()].copy_from_slice(b);
                off += b.len();
            }
            if let Some(found) = vm.st.g().heap.jit_pinnable_str(&buf[..off]) {
                self.kstr_pin = Some(buf[..off].to_vec());
                let k = self.b.ir.konst(KVal::Ptr(found as u64, PtrKind::Raw));
                let r = self.b.emit(TOp::Kptr, Ty::ShrStr, k, NOREF, 0)?;
                self.def(a, r);
                // (the interpreter's `check_gc` behind the instruction, as for every `CONCAT`)
                let a_root = self.frames[self.cur_depth].base_off + a;
                for slot in a_root + 1..self.sm.len() {
                    self.stale.insert(slot);
                }
                return Ok(idx + 1);
            }
        }
        // (the model never holds a string's bytes: the lockstep takes the strings' addresses from the VM)
        let nconv = if self.cfg.cnum {
            0
        } else {
            ops[..n]
                .iter()
                .filter(|o| matches!(o.1, Ty::Int | Ty::Num))
                .count()
        };
        for _ in 0..=nconv {
            self.storm_check()?;
        }
        self.first_store.get_or_insert(self.b.ir.ins.len());
        let z = self.kint(0);
        let mut sref = [ops[0].0, ops[1].0, ops[2].0];
        let mut converted = [false; 3];
        let mut hints: Vec<usize> = Vec::new();
        for j in (0..n).rev() {
            // (B3-4 `cnum`: the `CONCAT` helper formats the number operands itself)
            if matches!(ops[j].1, Ty::Int | Ty::Num) && !self.cfg.cnum {
                let p = self
                    .b
                    .emit_flags(TOp::Snew, Ty::ShrStr, 0, ops[j].0, NOREF, 0)?;
                if !mutants::active("snew_ne_guard_skip") {
                    self.guard(TOp::Ne, Ty::I64, p, z, 0)?;
                }
                sref[j] = p;
                converted[j] = true;
                // R[A] is overwritten by the result: its converted string is unobservable
                hints.push(if j == 0 { usize::MAX } else { vm.base + a + j });
            }
        }
        let rty = if tl > rn_core::string::MAX_SHORT_LEN {
            Ty::LngStr
        } else {
            Ty::ShrStr
        };
        let third = if n == 3 { u32::from(sref[2]) } else { 0 };
        let c = self
            .b
            .emit_flags(TOp::Concat, rty, 0, sref[0], sref[1], third)?;
        if !mutants::active("concat_ne_guard_skip") {
            self.guard(TOp::Ne, Ty::I64, c, z, 0)?;
        }
        hints.push(vm.base + a);
        self.pend_str = hints;
        let a_root = self.frames[self.cur_depth].base_off + a;
        for j in 1..n {
            if converted[j] && !mutants::active("concat_conv_slot_skip") {
                self.def(a + j, sref[j]);
            }
        }
        self.def(a, c);
        // the interpreter's `check_gc` right behind runs with `top = A + 1` and clears the dead slice above it when it steps
        // (GC stress): like `NEWTABLE`, the lockstep does not compare those slots
        for slot in a_root + 1..self.sm.len() {
            self.stale.insert(slot);
        }
        Ok(idx + 1)
    }

    /// `TFORCALL` (+ the `TFORLOOP` the interpreter runs unfetched right behind it, F3b): the generic `for` whose iterator
    /// is the `ipairs` iterator or `next` (the builtin identities of `jit_hooks`). The call is recorded the way the
    /// interpreter performs it, *with* its native frame (the copies of iterator / state / control above the loop
    /// registers, the native's pushes above its arguments, the results moved down), so that the lockstep and the exit
    /// snapshots see the interpreter's stack. 5.5 layout: `R[A]` iterator, `R[A+1]` state, `R[A+2]` closing value,
    /// `R[A+3]` control variable = first variable; the call is made at `A+3`. 5.4 (TR30): `R[A+2]` control, `R[A+3]`
    /// closing value, the call at `A+4`, and `TFORLOOP` copies the first variable back to `R[A+2]`.
    fn tforcall(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction, prep: bool) -> R<usize> {
        let a = i.a() as usize;
        let nvars = i.c() as usize;
        let ni = Instruction(*vm.code.get(idx + 1).ok_or(AbortReason::Diverge)?);
        if ni.opcode_raw() != OpCode::Tforloop as u8 || ni.a() as usize != a || nvars == 0 {
            return Err(AbortReason::Diverge);
        }
        // (`prep`, N7: the first call of the loop, chained behind `TFORPREP`, which in 5.5 has not swapped the control and the
        // closing value yet: the control is still in `R[A+2]`)
        let (fslot, cslot) = if cfg!(rustynail_lua54) {
            (a + 4, a + 2)
        } else {
            (a + 3, if prep { a + 2 } else { a + 3 })
        };
        let fv = vm.slot(a);
        let addr = if fv.tag() == LUA_VLCF {
            fv.as_native().map_or(0, |f| f as usize)
        } else {
            0
        };
        let is_ipairs = addr != 0 && addr == jit_hooks::builtin_ipairs_aux();
        let is_next = addr != 0 && addr == jit_hooks::builtin_next();
        if let Some(cl) = fv.as_lclosure() {
            if self.cfg.gfor_lua {
                return self.tforcall_lua(vm, idx, a, fslot, cslot, nvars, ni.bx(), cl);
            }
        }
        if self.cfg.gmatch
            && fv
                .as_cclosure()
                .is_some_and(|c| c.f as usize == rn_std::lib_string::jit_gmatch_addr())
        {
            return self.tforcall_gmatch(vm, idx, i, fslot, cslot, prep);
        }
        if !is_ipairs && !is_next {
            return Err(if fv.as_lclosure().is_some() {
                self.nyi()
            } else {
                AbortReason::CFunc
            });
        }
        // N7: the end of a traversal is recorded by the side recordings of the root frame (the exit of the loop's trace lands on this
        // `TFORCALL`, the recording continues behind the loop); a root recording keeps `LeaveLoop`. (5.4: the helper of the `ipairs` end is
        // `luaH_getint` itself, so it moves the array limit as the interpreter does; `next` never does.)
        // (5.4: not the end of `next` in an unrolled loop of a root recording: `real/json_roundtrip` +2 % instructions)
        let can_end = self.cfg.gfor
            && ((self.cfg.side.is_some() && self.cur_depth == 0)
                || (self.cfg.gfor_inl
                    && self.unrolling()
                    && !(cfg!(rustynail_lua54) && is_next && self.cfg.side.is_none())));
        let d = self.cur_depth;
        let func_rel = self.frames[d].base_off + fslot;
        let top_rel = func_rel + 3; // the native's frame: function, state, control
        self.need_ext(top_rel + 2 + 1)?;
        let (cr, _) = self.rd(vm, a)?;
        let kb = self.b.ir.konst(KVal::Ptr(addr as u64, PtrKind::Builtin));
        if !mutants::active("tfor_callee_guard_skip") && !(TraceIr::is_const(cr) && cr == kb) {
            self.entry_guard(TOp::Eqref, Ty::I64, cr, kb, 0)?;
        }
        let st = self.rd(vm, a + 1)?;
        let ct = self.rd(vm, cslot)?;
        if st.1 != Ty::Tab {
            return Err(AbortReason::Metamethod); // `ipairs` of another type indexes through metamethods; `next` raises
        }
        let mut ended = false;
        let (key, val): (Ref, Ref) = if is_ipairs {
            if ct.1 != Ty::Int {
                return Err(self.nyi());
            }
            let kv = vm.slot(cslot).as_int().unwrap_or(0).wrapping_add(1);
            let tv = vm.slot(a + 1);
            let tbl = tv.as_table().ok_or(AbortReason::Diverge)?;
            if tbl.metatable().is_some()
                && !(self.cfg.amt && TableRef::no_tm(tbl.metatable(), rn_core::meta::Tm::Index))
            {
                return Err(AbortReason::MetaTable);
            }
            let inside = (1..=i64::from(tbl.array_size())).contains(&kv);
            if !inside && !tbl.get_int(kv).is_nil() {
                return Err(AbortReason::TableHash);
            }
            if !inside || tbl.peek_int_arr(kv).is_none_or(|e| e.is_nil()) {
                if !can_end {
                    return Err(AbortReason::LeaveLoop); // the iteration ends here
                }
                // N7: `t[i + 1]` is nil: no `__index` metamethod can run, and the raw integer-key lookup misses
                // (a nil array slot or an absent hash entry: a helper, once per traversal)
                if !mutants::active("gfor_end_meta_skip") {
                    self.meta_guard(st.0, tbl, rn_core::meta::Tm::Index)?;
                }
                let one = self.kint(1);
                let k1 = self.ins(TOp::Add, Ty::Int, ct.0, one)?;
                if !mutants::active("gfor_end_guard_skip") {
                    self.lib_op(lib::IPAIRS_END, Ty::Int, st.0, k1, None, usize::MAX)?;
                }
                ended = true;
                (k1, k1)
            } else {
                let one = self.kint(1);
                let k1 = self.ins(TOp::Add, Ty::Int, ct.0, one)?;
                let v = self.array_get(vm, st, a + 1, k1, kv)?;
                (k1, v)
            }
        } else {
            let cv = vm.slot(cslot);
            let supported = |t: Ty| {
                matches!(
                    t,
                    Ty::Int | Ty::Num | Ty::ShrStr | Ty::LngStr | Ty::Tab | Ty::True | Ty::False
                )
            };
            // (a nil control is the first call, chained behind `TFORPREP`)
            if !supported(ct.1) && !(self.cfg.gfor && ct.1 == Ty::Nil) {
                return Err(self.nyi()); // a type the helper cannot pass
            }
            let tbl = vm.slot(a + 1).as_table().ok_or(AbortReason::Diverge)?;
            let (k, v) = match tbl.next(&cv) {
                Ok(Some(kv)) => kv,
                Ok(None) if can_end => (Value::NIL, Value::NIL), // N7: the traversal ends here
                Ok(None) => return Err(AbortReason::LeaveLoop),
                Err(_) => return Err(AbortReason::Error),
            };
            ended = k.is_nil();
            let (tk, tv) = match (ty_of_value(&k), ty_of_value(&v)) {
                (Some(tk), Some(tv)) if (supported(tk) || ended) && (supported(tv) || ended) => {
                    (tk, tv)
                }
                _ => return Err(self.nyi()),
            };
            self.touch(&k)?;
            self.touch(&v)?;
            let mv = if self.light {
                (Val::NIL, Val::NIL)
            } else {
                (self.val_of(&k), self.val_of(&v))
            };
            let z = self.kint(0);
            let p = self.ins(TOp::Tnext, Ty::P64, st.0, ct.0)?;
            if !mutants::active("tnext_ne_guard_skip") {
                self.guard(TOp::Ne, Ty::I64, p, z, 0)?;
            }
            self.pending_next = Some(mv);
            let kbits = if mutants::active("tnext_key_type_skip") {
                0
            } else {
                1
            };
            let kr = self.guard(TOp::Hload, tk, p, NOREF, kbits | 2)?;
            if ended {
                (kr, kr)
            } else {
                let vr = self.guard(TOp::Hload, tv, p, NOREF, 1)?;
                (kr, vr)
            }
        };
        // effects (after every guard): the copies, the native's pushes, the moved results
        if !mutants::active("native_room_skip") {
            self.room = self.room.max((top_rel + LUA_MINSTACK) as u32);
        }
        if !mutants::active("native_ci_skip") {
            self.max_ci = self.max_ci.max((self.ci_depth(d) + 1) as u8);
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let args = (self.rd(vm, a + 1)?.0, ct.0);
        self.def_abs(func_rel + 2, args.1);
        self.def_abs(func_rel + 1, args.0);
        self.def_abs(func_rel, cr);
        if ended {
            // the iterator pushed one `nil` and returned it: every variable is nil, `TFORLOOP` falls through
            self.def_abs(top_rel, nil);
            for j in 0..nvars {
                self.def_abs(func_rel + j, nil);
            }
            return Ok(idx + 2);
        }
        self.def_abs(top_rel, key);
        self.def_abs(top_rel + 1, val);
        for j in 0..nvars {
            self.def_abs(
                func_rel + j,
                match j {
                    0 => key,
                    1 => val,
                    _ => nil,
                },
            );
        }
        if cfg!(rustynail_lua54) && !mutants::active("tfor54_no_ctl_copy") {
            self.def(a + 2, key); // TFORLOOP: the control variable
        }
        self.target(idx, idx as isize + 2 - ni.bx() as isize)
    }

    /// BUNDLE-GM: `TFORCALL` of a `gmatch` iterator (`gmatch_aux`, a C closure) whose step yields exactly one string (the whole match or one
    /// string capture): the `GMATCH` helper does the step (and advances the closure's position upvalues, so nothing may be forwarded across
    /// it: it is a `Lib` op, never hoisted or merged), the call is recorded with its native frame like the `ipairs` one. The end of the
    /// iteration, several or position captures and pattern errors are not recorded (`LeaveLoop` / `Nyi`: the interpreter's step raises or
    /// finishes the loop; at run time the helper answers 0 for them and the trace exits before the call).
    fn tforcall_gmatch(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        i: Instruction,
        fslot: usize,
        cslot: usize,
        prep: bool,
    ) -> R<usize> {
        let _ = prep;
        let a = i.a() as usize;
        let nvars = i.c() as usize;
        let ni = Instruction(*vm.code.get(idx + 1).ok_or(AbortReason::Diverge)?);
        let fv = vm.slot(a);
        let mut len = None;
        match rn_std::lib_string::jit_gmatch_step(&fv, false, true, &mut |b| {
            len = Some(b.len());
            true
        }) {
            rn_std::lib_string::GmStep::Yield(_) => {}
            rn_std::lib_string::GmStep::End
                if self.cfg.gm_end && self.cfg.side.is_some() && self.cur_depth == 0 =>
            {
                self.stitch_use |= 4;
                return self.tforcall_gmatch_end(vm, idx, i, fslot, cslot);
            }
            rn_std::lib_string::GmStep::End => return Err(AbortReason::LeaveLoop),
            rn_std::lib_string::GmStep::Other => return Err(self.nyi()),
        }
        let rty = if len.unwrap_or(0) > rn_core::string::MAX_SHORT_LEN {
            Ty::LngStr
        } else {
            Ty::ShrStr
        };
        let d = self.cur_depth;
        let func_rel = self.frames[d].base_off + fslot;
        let top_rel = func_rel + 3; // the native's frame: function, state, control
        self.need_ext(top_rel + 2 + 1)?;
        let (cr, cty) = self.rd(vm, a)?;
        if cty != Ty::Ccl {
            return Err(AbortReason::Diverge);
        }
        let st = self.rd(vm, a + 1)?;
        let ct = self.rd(vm, cslot)?;
        let hint = vm.base + fslot;
        let r = self.lib_op(lib::GMATCH, rty, cr, cr, None, hint)?;
        if !mutants::active("gm_end_guard_skip") {
            let one = self.kint(1);
            self.guard(TOp::Ne, Ty::I64, r, one, 0)?;
        }
        if self.cfg.gm_end {
            self.b.ir.gm_end_site = true;
        }
        // effects (after the guard of the helper): the copies, the native's push, the moved results
        self.def_abs(func_rel + 2, ct.0);
        self.def_abs(func_rel + 1, st.0);
        self.def_abs(func_rel, cr);
        self.lib_tail(idx, func_rel, top_rel, &[r], true, nvars as i32)?;
        if cfg!(rustynail_lua54) && !mutants::active("tfor54_no_ctl_copy") {
            self.def(a + 2, r);
        }
        self.target(idx, idx as isize + 2 - ni.bx() as isize)
    }

    /// Section 78.1 (`stitch` bit 2): the last step of a `gmatch` iteration in a side recording of the loop's frame (the exit of the loop trace at
    /// its end lands on this `TFORCALL`): the `GMATCH_END` helper checks at run time that no match is left and advances the position as the C
    /// function does (else it answers 0 with nothing changed and the guard exits); the variables are nil and `TFORLOOP` falls through.
    fn tforcall_gmatch_end(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        i: Instruction,
        fslot: usize,
        cslot: usize,
    ) -> R<usize> {
        let a = i.a() as usize;
        let nvars = i.c() as usize;
        let d = self.cur_depth;
        let func_rel = self.frames[d].base_off + fslot;
        let top_rel = func_rel + 3;
        self.need_ext(top_rel + 2 + 1)?;
        let (cr, cty) = self.rd(vm, a)?;
        if cty != Ty::Ccl {
            return Err(AbortReason::Diverge);
        }
        let st = self.rd(vm, a + 1)?;
        let ct = self.rd(vm, cslot)?;
        if !mutants::active("gm_end_probe_skip") {
            self.lib_op(lib::GMATCH_END, Ty::Int, cr, cr, None, usize::MAX)?;
        }
        if !mutants::active("native_room_skip") {
            self.room = self.room.max((top_rel + LUA_MINSTACK) as u32);
        }
        if !mutants::active("native_ci_skip") {
            self.max_ci = self.max_ci.max((self.ci_depth(d) + 1) as u8);
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        self.def_abs(func_rel + 2, ct.0);
        self.def_abs(func_rel + 1, st.0);
        self.def_abs(func_rel, cr);
        for j in 0..nvars {
            self.def_abs(func_rel + j, nil);
        }
        // (the C function pushes nothing at the end (no result to adjust from): its frame from `top_rel` up is dead stack the interpreter leaves as
        // it was; the lockstep does not compare it)
        for slot in top_rel..self.sm.len() {
            self.stale.insert(slot);
        }
        Ok(idx + 2)
    }

    /// The `TFORLOOP` the interpreter runs without a fetch right after a Lua iterator called by `TFORCALL` returned (`do_tforcall!`):
    /// the loop continues when the first variable (`first`, the iterator's first result) is not nil (5.4: the control copy
    /// `R[A+2] := R[A+4]`), else falls through. `depth` is the caller's depth (the frame is already popped). The nil test is a
    /// recorded fact: the type of `first` is known (an iterator's result is a typed load, a constant, or the result of a guarded
    /// operation), so no guard is emitted here.
    fn tfor_after_ret(
        &mut self,
        call_pc: usize,
        tf: TforRet,
        first: Ref,
        depth: usize,
    ) -> R<usize> {
        if !mutants::active("tfor_lua_ret_cost_skip") {
            if let Some(c) = self.cost.last_mut() {
                *c += 1; // the unfetched `TFORLOOP`
            }
        }
        let ended = self.b.ir.ty_of(first) == Ty::Nil;
        let saved = (self.cur_depth, self.cur_op);
        self.cur_depth = depth;
        self.cur_op = OpCode::Tforcall as u8;
        let r = if ended {
            let can_end = self.cfg.gfor
                && ((self.cfg.side.is_some() && depth == 0)
                    || (self.cfg.gfor_inl && self.unrolling()));
            if can_end {
                Ok(call_pc + 2)
            } else {
                Err(AbortReason::LeaveLoop)
            }
        } else {
            if cfg!(rustynail_lua54) && !mutants::active("tfor54_no_ctl_copy") {
                self.def(tf.a + 2, first); // TFORLOOP: the control variable
            }
            // (`cur_len` is the callee's code length; the target is a pc of the caller, which the interpreter validated)
            let len = std::mem::replace(&mut self.cur_len, usize::MAX);
            let r = self.target(call_pc, call_pc as isize + 2 - tf.bx as isize);
            self.cur_len = len;
            r
        };
        self.cur_depth = saved.0;
        self.cur_op = saved.1;
        r
    }

    /// A fetched `TFORLOOP`: the interpreter fetches it when a Lua iterator frame that a trace exit restored (a plain frame, not the
    /// nested `execute` of `do_tforcall!`) returns to its `TFORCALL`, which is how a side recording that starts inside the iterator
    /// reaches it. Same decision as [`Rec::tfor_after_ret`] (without the cost charge: this step is charged as a fetch).
    fn tforloop(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        let a = i.a() as usize;
        let slot = if cfg!(rustynail_lua54) { a + 4 } else { a + 3 };
        let (r, ty) = self.rd(vm, slot)?;
        if ty == Ty::Nil {
            let can_end = self.cfg.gfor
                && ((self.cfg.side.is_some() && self.cur_depth == 0)
                    || (self.cfg.gfor_inl && self.unrolling()));
            return if can_end {
                Ok(idx + 1)
            } else {
                Err(AbortReason::LeaveLoop)
            };
        }
        if cfg!(rustynail_lua54) && !mutants::active("tfor54_no_ctl_copy") {
            self.def(a + 2, r);
        }
        self.cur_op = OpCode::Tforcall as u8; // (`target`: a generic `for` back edge)
        let t = self.target(idx, idx as isize + 1 - i.bx() as isize);
        self.cur_op = OpCode::Tforloop as u8;
        t
    }

    /// `TFORCALL` of a Lua closure: the iterator is called like an ordinary call (its frame is inlined, 4.4) with the state and the
    /// control variable as arguments and `nvars` wanted results; the `TFORLOOP` behind it is recorded when the frame returns
    /// ([`Rec::tfor_after_ret`]). The interpreter runs the call in a nested `execute` (`CIST_FRESH`), which a trace never sees;
    /// an exit inside the frame restores an ordinary frame that the outer loop continues.
    #[allow(clippy::too_many_arguments)]
    fn tforcall_lua(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        fslot: usize,
        cslot: usize,
        nvars: usize,
        bx: u32,
        cl: rn_core::value::Gc<LClosure>,
    ) -> R<usize> {
        let key = &*cl.proto() as *const Proto as usize;
        if self.frames.iter().any(|f| f.proto == key) {
            return Err(self.nyi()); // recursion through the iterator: the plain call path's stitching does not apply here
        }
        let d = self.cur_depth;
        let st = self.rd(vm, a + 1)?;
        let ct = self.rd(vm, cslot)?;
        let (cr, _) = self.rd(vm, a)?;
        // the snapshot of this step is the state before the copies below
        self.cur_snapshot()?;
        // the interpreter copies function, state and control above the loop registers, then calls with two arguments
        self.def(fslot, cr);
        self.def(fslot + 1, st.0);
        self.def(fslot + 2, ct.0);
        self.call_lua(vm, idx, fslot, 2, nvars as i32, cl, false)?;
        if self.stitched || self.next_depth != d + 1 {
            return Err(AbortReason::Diverge);
        }
        if let Some(c) = self.cost.last_mut() {
            *c -= 1; // `step_cost` charges the unfetched `TFORLOOP` here; it is charged at the return instead
        }
        if let Some(f) = self.frames.last_mut() {
            f.tfor = Some(TforRet { a, bx });
        }
        Ok(0)
    }

    /// N7: `TFORPREP` (side recordings and nest roots, root frame): the closing value must be nil / false (`new_tbc_upval` does
    /// nothing), 5.5 swaps the control and the closing value, then the interpreter runs the first `TFORCALL` (and the `TFORLOOP` behind
    /// it) without another dispatch: one recorded step. Guards of the call see the state *before* `TFORPREP` (the snapshot of this
    /// step); the swap is an effect after them.
    fn tforprep(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        let a = i.a() as usize;
        let call = idx + 1 + i.bx() as usize;
        let ci = Instruction(*vm.code.get(call).ok_or(AbortReason::Diverge)?);
        if ci.opcode_raw() != OpCode::Tforcall as u8 || ci.a() as usize != a {
            return Err(AbortReason::Diverge);
        }
        let (clr, clty) = self.rd(vm, a + 3)?;
        if !matches!(clty, Ty::Nil | Ty::False) {
            return Err(self.nyi()); // a to-be-closed value
        }
        let r = self.tforcall(vm, call, ci, true)?;
        if self.tprep_ok && r == idx + 1 {
            // section 78.1: the next step is the loop head: it links
            self.prep_link = Some((self.cur_depth, idx as u32 + 1));
            self.prep_tfor = true;
            self.stitch_use |= 16;
        }
        // 5.5: `R[A+2]` now holds the closing value (`R[A+3]` was overwritten by the call). 5.4 swaps nothing. (The mutant leaves the
        // swap out on 5.5 and adds it on 5.4.)
        if cfg!(rustynail_lua54) == mutants::active("tforprep_no_swap") {
            self.def(a + 2, clr);
        }
        Ok(r)
    }

    /// `FORLOOP`. 5.5 layout: `R[A]` count / limit, `R[A+1]` step, `R[A+2]` control variable. 5.4 layout (TR30):
    /// `R[A]` internal index, `R[A+1]` count (integer loop) / limit (float loop), `R[A+2]` step, `R[A+3]` the visible
    /// control variable, a copy of the new index that every continuing `FORLOOP` stores (the body may overwrite it
    /// without disturbing the loop; mutant `forloop54_no_ctl_copy`).
    fn forloop(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        let a = i.a() as usize;
        // the (count / limit, step, index) slots of the version's layout
        let (sl_lim, sl_step, sl_ix) = if cfg!(rustynail_lua54) {
            (a + 1, a + 2, a)
        } else {
            (a, a + 1, a + 2)
        };
        let (step, ts) = self.rd(vm, sl_step)?;
        let target = idx as isize + 1 - i.bx() as isize;
        if vm.slot(sl_step).tag() == LUA_VNUMINT {
            if ts != Ty::Int {
                return Err(AbortReason::Diverge);
            }
            let (cnt, tc) = self.rd(vm, sl_lim)?;
            let (ix, ti) = self.rd(vm, sl_ix)?;
            if tc != Ty::Int || ti != Ty::Int {
                return Err(self.nyi());
            }
            if vm.slot(sl_lim).as_int().unwrap_or(0) as u64 == 0 {
                if (self.cfg.side.is_some() || self.cur_depth > 0 || self.cont_unroll())
                    && !mutants::active("side_forloop_end_abort")
                {
                    // F2b: a side trace continues behind a loop that ends (P-E: so does a loop of an inlined callee): guard `count == 0`, nothing is written
                    let z = self.kint(0);
                    if !(self.cont_unroll() && mutants::active("rec_loop_end_guard_skip")) {
                        self.guard(TOp::Eq, Ty::I64, cnt, z, 0)?;
                    }
                    return Ok(idx + 1);
                }
                return Err(AbortReason::LeaveLoop); // the loop ends here
            }
            // P7: the observed step is a constant of the trace (an `EQ` guard on the invariant step slot), so the index
            // arithmetic of consecutive iterations folds (TR24e) and array accesses of iteration `i + 1` can be proven
            // to hit (or miss) the elements of iteration `i`. In the peeled layout the guard is loop invariant.
            //
            // P-F: only when the step is a literal of the prototype (`LOADI` / `LOADK` right before the `FORPREP`, e.g. the
            // default step 1 or `for j = a, b, 2`). A step computed at run time (`for j = i * i, n, i`: the sieve) differs
            // between runs of the same loop, so a constant guard failed at the first iteration of every other run, the trace
            // never completed an iteration (Q2: `Ineffective`, then blacklisted) and its side traces ping-ponged; the
            // index then advances by the invariant `SLOAD`ed step (an integer `FORLOOP` needs no sign: the count is exact).
            let ks = vm.slot(sl_step).as_int().unwrap_or(0);
            let literal = (Self::forloop_literal_step(vm, target as usize, a + 2)
                && !mutants::active("forloop_step_always_var"))
                || mutants::active("forloop_step_always_lit");
            let kstep = if literal || mutants::active("forloop_step_guard_skip") {
                self.kint(ks)
            } else {
                step
            };
            if self.cfg.side.is_none() && self.cur_depth == 0 {
                // Section 63: the trip estimate of this loop instance: the iterations left after this one, this one, and for an upward loop the
                // iterations done so far assuming the usual start 1 (`(index - 1) / step`; the start itself is gone in 5.5's layout)
                let left = vm.slot(sl_lim).as_int().unwrap_or(0) as u64;
                let ixv = vm.slot(sl_ix).as_int().unwrap_or(0);
                let done = if ks > 0 && ixv >= 1 {
                    ((ixv - 1) / ks) as u64
                } else {
                    0
                };
                self.rec_trip = left.saturating_add(1).saturating_add(done);
            }
            let z = self.kint(0);
            self.guard(TOp::Ne, Ty::I64, cnt, z, 0)?;
            if literal && !mutants::active("forloop_step_guard_skip") {
                self.guard(TOp::Eq, Ty::I64, step, kstep, 0)?;
            }
            let one = self.kint(1);
            let c1 = self.ins(TOp::Sub, Ty::Int, cnt, one)?;
            let kadd = if mutants::active("forloop_step_add_wrong") {
                self.kint(ks.wrapping_add(1)) // MUTANT: the index advances by the wrong constant
            } else {
                kstep
            };
            let i1 = self.ins(TOp::Add, Ty::Int, ix, kadd)?;
            self.def(sl_lim, c1);
            self.def(sl_ix, i1);
            self.forloop_ctl_copy(a, i1);
        } else {
            let (lim, tl) = self.rd(vm, sl_lim)?;
            let (ix, ti) = self.rd(vm, sl_ix)?;
            if ts != Ty::Num || tl != Ty::Num || ti != Ty::Num {
                return Err(self.nyi());
            }
            let f = |n: usize| vm.slot(n).as_float().unwrap_or(f64::NAN);
            let (vs, vl, vi) = (f(sl_step), f(sl_lim), f(sl_ix));
            let up = 0.0 < vs;
            let idx1 = vi + vs;
            let continues = if up { idx1 <= vl } else { vl <= idx1 };
            if !continues
                && !((self.cfg.side.is_some() || self.cur_depth > 0 || self.cont_unroll())
                    && !mutants::active("side_forloop_end_abort"))
            {
                return Err(AbortReason::LeaveLoop);
            }
            let i1 = self.ins(TOp::Fadd, Ty::Num, ix, step)?;
            if !continues {
                // F2b: a side trace continues behind a float loop that ends: the step sign (invariant), then the
                // negated loop condition
                let zero = self.b.ir.knum(0.0);
                self.guard(TOp::Fcmp, Ty::I64, zero, step, 2 | u32::from(up) << 4)?;
                if up {
                    self.guard(TOp::Fcmp, Ty::I64, i1, lim, 3)?;
                } else {
                    self.guard(TOp::Fcmp, Ty::I64, lim, i1, 3)?;
                }
                return Ok(idx + 1);
            }
            // the sign of the step decides the compare (invariant guard), then the loop condition itself
            let zero = self.b.ir.knum(0.0);
            self.guard(TOp::Fcmp, Ty::I64, zero, step, 2 | u32::from(up) << 4)?;
            if up {
                self.guard(TOp::Fcmp, Ty::I64, i1, lim, 3 | 1 << 4)?;
            } else {
                self.guard(TOp::Fcmp, Ty::I64, lim, i1, 3 | 1 << 4)?;
            }
            self.def(sl_ix, i1);
            self.forloop_ctl_copy(a, i1);
        }
        self.target(idx, target)
    }

    /// `FORPREP` of an integer loop with an observed step (F2b; side traces and nest roots, root frame only): the
    /// operands are `SLOAD`ed and typechecked, the step is guarded to its observed value, the skip test is guarded in
    /// the observed direction and the iteration count is computed exactly as `forprep` does (unsigned: the guard
    /// `count >= 0` leaves for the interpreter when the difference does not fit). Float loops and a step of zero or
    /// `mininteger` are `Nyi`.
    fn forprep(&mut self, vm: &Vm<'_>, idx: usize, i: Instruction) -> R<usize> {
        let a = i.a() as usize;
        let (init, ti) = self.rd(vm, a)?;
        let (mut lim, mut tl) = self.rd(vm, a + 1)?;
        let (step, ts) = self.rd(vm, a + 2)?;
        // F3b: an integer loop whose limit is a numeral string: `forlimit` coerces it (`luaV_tointeger`)
        let mut limv = vm.slot(a + 1);
        if ti == Ty::Int && ts == Ty::Int && matches!(tl, Ty::ShrStr | Ty::LngStr) {
            let vs = vm.slot(a + 2).as_int().unwrap_or(0);
            let ceil = vs < 0;
            let mode = if ceil { F2I::Ceil } else { F2I::Floor };
            let Some(n) = rn_core::arith::to_integer(&limv, mode) else {
                return Err(self.nyi()); // not a numeral, or out of the integer range: the interpreter raises / clamps
            };
            let want = if mutants::active("strto_mode_swap") {
                !ceil
            } else {
                ceil
            };
            let p = self
                .b
                .emit_flags(TOp::Strto, Ty::P64, 0, lim, NOREF, u32::from(want))?;
            let z = self.kint(0);
            if !mutants::active("strto_ne_guard_skip") {
                self.guard(TOp::Ne, Ty::I64, p, z, 0)?;
            }
            self.pending_strto = Some(super::interp::Val::int(n));
            lim = self.guard(TOp::Hload, Ty::Int, p, NOREF, 1)?;
            tl = Ty::Int;
            limv = Value::int(n);
        }
        if ti != Ty::Int || tl != Ty::Int || ts != Ty::Int {
            // Float (or mixed int/float where not both init and step are int) numeric `for` loop.
            // Note: when both init and step are Int and limit is Num, Lua still uses the integer
            // `for_limit` path (`arith.rs:562`), so only handle the float path when init or step is Num.
            if (ti == Ty::Num || ts == Ty::Num)
                && matches!(ti, Ty::Int | Ty::Num)
                && matches!(tl, Ty::Int | Ty::Num)
                && matches!(ts, Ty::Int | Ty::Num)
            {
                return self.forprep_float(vm, idx, i, a, (init, ti), (lim, tl), (step, ts));
            }
            return Err(self.nyi());
        }
        // P-E: a loop of an inlined callee is unrolled only when its trip count is a trace constant (e.g. `select('#', ...)`
        // of an inlined vararg frame); a data-dependent count keeps the prototype's `InnerLoop` abort
        // (T9, `inner_link`: unless its loop head has a root trace: the prep is recorded and the next step links into that trace)
        let mut prep_link = self.cur_depth > 0 && (init >= REF_BIAS || lim >= REF_BIAS);
        let (vi, vl, vs) = (
            vm.slot(a).as_int().unwrap_or(0),
            limv.as_int().unwrap_or(0),
            vm.slot(a + 2).as_int().unwrap_or(0),
        );
        let mut dynu = false;
        if prep_link && !self.prep_link_ok {
            // Section 75.7 (`dynunroll`): a short loop is unrolled like one with constant bounds: the count is computed and guarded from the
            // bounds at run time below, every `FORLOOP` guards its own continuation, the back edges are charged to `loopunroll`
            // (knob bit 6: not in a frame whose prototype is already on the frame stack: a recursive callee's loop is unrolled into one copy per
            // recursion level and trip count, section 75.8)
            let fp = self.frames[self.cur_depth].proto;
            // Section 83.2 (`chainloop`): the loop of an inlined chain frame (the recursion level of a subtree recording) has its own bound and no
            // recursion rule (policy only: the unrolled copy keeps every guard)
            let chain = self.cfg.chainloop != 0 && self.frames[self.cur_depth].unr;
            let rec_frame = !chain
                && self.dynunroll_norec()
                && self.frames[..self.cur_depth].iter().any(|f| f.proto == fp);
            let bound = if chain {
                u64::from((self.cfg.dynunroll & 63).max(self.cfg.chainloop))
            } else {
                u64::from(self.cfg.dynunroll & 63)
            };
            let trips = dyn_trips(vi, vl, vs);
            let body_returns = || {
                let end = (idx + 1 + i.bx() as usize).min(vm.code.len());
                vm.code[idx + 1..end].iter().any(|&w| {
                    matches!(
                        Instruction(w).opcode(),
                        Some(OpCode::Return | OpCode::Return0 | OpCode::Return1)
                    )
                })
            };
            let eff_bound = if bound > 0 && trips > bound && body_returns() {
                bound.saturating_mul(2)
            } else {
                bound
            };
            if bound == 0 || rec_frame || trips > eff_bound {
                return Err(AbortReason::InnerLoop);
            }
            // Section 79.7 (`dynpol`): per-site policy bits (no semantic effect: a refused site records as with the knob off)
            let pol = self.cfg.dynpol;
            let body_calls = || {
                let end = (idx + 1 + i.bx() as usize).min(vm.code.len());
                vm.code[idx + 1..end].iter().any(|&w| {
                    let o = Instruction(w).opcode_raw();
                    o == OpCode::Call as u8 || o == OpCode::Tailcall as u8
                })
            };
            // Section 105.2 (`dynpol` bit 5): not a body that contains a generic `for` (bit 6 with bit 5: any loop) of its own (an unrolled
            // copy per trip of a loop whose trip count is data as well: one guard path per combination of the two counts)
            let body_loops = || {
                let end = (idx + 1 + i.bx() as usize).min(vm.code.len());
                vm.code[idx + 1..end].iter().any(|&w| {
                    let o = Instruction(w).opcode_raw();
                    o == OpCode::Tforprep as u8
                        || (pol & 64 != 0
                            && (o == OpCode::Forprep as u8
                                || (o == OpCode::Jmp as u8 && Instruction(w).sj() < 0)))
                })
            };
            // Section 105.2 (`dynpol` bit 7): not a body that contains a loop of its own and a call whose callee is loaded from a table
            // (`GETFIELD` / `GETTABLE` / `GETI` / `SELF`: a dispatch that may differ per trip and per inner trip)
            let body_loop_dispatch = || {
                let end = (idx + 1 + i.bx() as usize).min(vm.code.len());
                let body = &vm.code[idx + 1..end];
                let has_loop = body.iter().any(|&w| {
                    let o = Instruction(w).opcode_raw();
                    o == OpCode::Forprep as u8
                        || o == OpCode::Tforprep as u8
                        || (o == OpCode::Jmp as u8 && Instruction(w).sj() < 0)
                });
                has_loop
                    && body.iter().enumerate().any(|(j, &w)| {
                        let cw = Instruction(w);
                        let o = cw.opcode_raw();
                        if o != OpCode::Call as u8 && o != OpCode::Tailcall as u8 {
                            return false;
                        }
                        // the nearest earlier instruction of the body that writes the callee register
                        body[..j]
                            .iter()
                            .enumerate()
                            .rev()
                            .find(|(_, &x)| Instruction(x).a() == cw.a())
                            .is_some_and(|(k, &x)| {
                                let xi = Instruction(x);
                                let xo = xi.opcode_raw();
                                if xo == OpCode::Getfield as u8 {
                                    // A field loaded from a global module table (`GETTABUP`, e.g. `math.sqrt`)
                                    // is a static module call, not a per-trip polymorphic dispatch.
                                    let from_global = body[..k]
                                        .iter()
                                        .rev()
                                        .map(|&y| Instruction(y))
                                        .find(|y| y.a() == xi.b())
                                        .is_some_and(|y| y.opcode_raw() == OpCode::Gettabup as u8);
                                    !from_global
                                } else {
                                    xo == OpCode::Gettable as u8
                                        || xo == OpCode::Geti as u8
                                        || xo == OpCode::SelfOp as u8
                                }
                            })
                    })
            };
            if (pol & 1 != 0 && trips == 0)
                || (pol & 2 != 0 && self.cfg.side.is_some())
                || (pol & 4 != 0 && self.cur_depth >= 2)
                || (pol & 8 != 0 && body_calls())
                || (pol & 16 != 0 && trips <= 1)
            {
                return Err(AbortReason::InnerLoop);
            }
            // (mutant `dynpol_nested_ignored`: the nested-loop rules refuse nothing)
            if ((pol & 32 != 0 && body_loops()) || (pol & 128 != 0 && body_loop_dispatch()))
                && !mutants::active("dynpol_nested_ignored")
            {
                DYNPOL_NESTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err(AbortReason::InnerLoop);
            }
            prep_link = false;
            dynu = true;
            // Section 79.7 (`dynmiss`): a site the adaptive policy banned keeps the refusal; the others are recorded in the trace
            let code = vm.code.as_ptr() as u64;
            if self
                .cfg
                .dyn_ban
                .as_ref()
                .is_some_and(|b| b.contains(&(code, idx as u32)))
            {
                return Err(AbortReason::InnerLoop);
            }
            if !self.b.ir.dyn_sites.contains(&(code, idx as u32)) {
                self.b.ir.dyn_sites.push((code, idx as u32));
            }
        }
        if vs == 0 || vs == i64::MIN {
            return Err(self.nyi());
        }
        // P-F: a step computed at run time (`for j = i * i, n, i`) is not a trace constant: only its sign is guarded and the
        // count divides by the magnitude (a literal step keeps the constant guard and the division by a constant)
        let literal = (idx >= 1
            && (Instruction(vm.code[idx - 1]).opcode_raw() == OpCode::Loadi as u8
                || Instruction(vm.code[idx - 1]).opcode_raw() == OpCode::Loadk as u8)
            && Instruction(vm.code[idx - 1]).a() as usize == a + 2)
            || mutants::active("forprep_step_always_lit");
        let kstep = self.kint(vs);
        let mut mag_ref = None;
        if literal {
            if !mutants::active("forprep_step_guard_skip") {
                self.guard(TOp::Eq, Ty::I64, step, kstep, 0)?;
            }
        } else {
            let z0 = self.kint(0);
            if !mutants::active("forprep_var_sign_skip")
                && !mutants::active("forprep_step_guard_skip")
            {
                self.guard(if vs > 0 { TOp::Gt } else { TOp::Lt }, Ty::I64, step, z0, 0)?;
            }
            mag_ref = Some(if vs > 0 {
                step
            } else {
                // `0 - step`; the magnitude of `mininteger` stays negative: the guard leaves for the interpreter
                let m = self.ins(TOp::Sub, Ty::Int, z0, step)?;
                self.guard(TOp::Gt, Ty::I64, m, z0, 0)?;
                m
            });
        }
        let skip = if vs > 0 { vi > vl } else { vi < vl };
        // 5.4 stores the control variable before it looks at the limit
        if cfg!(rustynail_lua54) {
            self.def(a + 3, init);
        }
        if skip {
            if prep_link {
                return Err(AbortReason::InnerLoop); // (T9: only an entered loop links)
            }
            let op = if vs > 0 { TOp::Gt } else { TOp::Lt };
            // (mutant: the skip of a loop unrolled by `dynunroll` is not guarded)
            if !(dynu && mutants::active("dynunroll_skip_unguarded")) {
                self.guard(op, Ty::I64, init, lim, 0)?;
            }
            return Ok(idx + i.bx() as usize + 2);
        }
        // P-F: a difference that does not fit a signed integer (`-5 .. maxinteger`) would make the `count >= 0` guard below fail
        // at record time (the interpreter runs the loop with an unsigned count): not recorded
        let diff = if vs > 0 {
            vl.wrapping_sub(vi)
        } else {
            vi.wrapping_sub(vl)
        };
        if diff < 0 && !mutants::active("forprep_huge_diff_record") {
            return Err(self.nyi());
        }
        let op = if vs > 0 { TOp::Le } else { TOp::Ge };
        self.guard(op, Ty::I64, init, lim, 0)?;
        let sub = if vs > 0 {
            self.ins(TOp::Sub, Ty::Int, lim, init)?
        } else {
            self.ins(TOp::Sub, Ty::Int, init, lim)?
        };
        let z = self.kint(0);
        self.guard(TOp::Ge, Ty::I64, sub, z, 0)?;
        let mag = vs.unsigned_abs();
        let count = if let Some(m) = mag_ref {
            self.guard(TOp::Idiv, Ty::Int, sub, m, 0)?
        } else if mag == 1 {
            sub
        } else {
            let km = self.kint(mag as i64);
            self.guard(TOp::Idiv, Ty::Int, sub, km, 0)?
        };
        // (mutant: a loop unrolled by `dynunroll` keeps the count of the recording as a constant)
        let count = if dynu && mutants::active("dynunroll_count_const") {
            self.kint((diff as u64 / mag) as i64)
        } else {
            count
        };
        if cfg!(rustynail_lua54) {
            self.def(a + 1, count);
        } else {
            self.def(a, count);
            self.def(a + 1, step);
            self.def(a + 2, init);
        }
        if prep_link {
            self.prep_link = Some((self.cur_depth, idx as u32 + 1));
            self.prep_tfor = false;
        }
        Ok(idx + 1)
    }

    /// `FORPREP` of a float numeric loop (including mixed int/float operands when `init` or `step` is float).
    /// Matches `State::for_prep` (`crates/rn-core/src/arith.rs`): guards `step` sign (`!= 0.0` and non-NaN)
    /// and the exact skip comparison (`lim < init` if `step > 0`, `init < lim` if `step < 0`, preserving NaN).
    #[allow(clippy::too_many_arguments)]
    fn forprep_float(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        i: Instruction,
        a: usize,
        (init, ti): (Ref, Ty),
        (lim, tl): (Ref, Ty),
        (step, ts): (Ref, Ty),
    ) -> R<usize> {
        let to_f = |v: Value| match v.as_number() {
            Some(rn_core::number::Number::Float(f)) => Some(f),
            Some(rn_core::number::Number::Int(n)) => Some(n as f64),
            None => None,
        };
        let (Some(vi), Some(vl), Some(vs)) =
            (to_f(vm.slot(a)), to_f(vm.slot(a + 1)), to_f(vm.slot(a + 2)))
        else {
            return Err(self.nyi());
        };
        if vs == 0.0 || vs.is_nan() {
            return Err(self.nyi());
        }
        let prep_link =
            self.cur_depth > 0 && (init >= REF_BIAS || lim >= REF_BIAS || step >= REF_BIAS);
        if prep_link && !self.prep_link_ok {
            return Err(AbortReason::InnerLoop);
        }
        let finit = if ti == Ty::Int {
            self.ins(TOp::ConvNumInt, Ty::Num, init, NOREF)?
        } else {
            init
        };
        let flim = if tl == Ty::Int {
            self.ins(TOp::ConvNumInt, Ty::Num, lim, NOREF)?
        } else {
            lim
        };
        let fstep = if ts == Ty::Int {
            self.ins(TOp::ConvNumInt, Ty::Num, step, NOREF)?
        } else {
            step
        };
        let zero = self.b.ir.knum(0.0);
        let up = 0.0 < vs;
        // Guard `0.0 < step` (if up) or `step < 0.0` (if down): rejects 0.0, NaN, and opposite sign.
        if up {
            self.guard(TOp::Fcmp, Ty::I64, zero, fstep, 2 | (1 << 4))?;
        } else {
            self.guard(TOp::Fcmp, Ty::I64, fstep, zero, 2 | (1 << 4))?;
        }
        let skip = if up { vl < vi } else { vi < vl };
        if skip && prep_link {
            return Err(AbortReason::InnerLoop);
        }
        // Guard `(lim < init) == skip` (if up) or `(init < lim) == skip` (if down); exact even for NaN.
        if up {
            self.guard(TOp::Fcmp, Ty::I64, flim, finit, 2 | (u32::from(skip) << 4))?;
        } else {
            self.guard(TOp::Fcmp, Ty::I64, finit, flim, 2 | (u32::from(skip) << 4))?;
        }
        if skip {
            return Ok(idx + i.bx() as usize + 2);
        }
        if cfg!(rustynail_lua54) {
            self.def(a, finit);
            self.def(a + 1, flim);
            self.def(a + 2, fstep);
            self.def(a + 3, finit);
        } else {
            self.def(a, flim);
            self.def(a + 1, fstep);
            self.def(a + 2, finit);
        }
        if prep_link {
            self.prep_link = Some((self.cur_depth, idx as u32 + 1));
            self.prep_tfor = false;
        }
        Ok(idx + 1)
    }

    /// 5.4: the visible control variable `R[A+3]` receives the new index (stored by every `FORLOOP` that continues).
    /// 5.5: the index slot is the control variable itself, nothing to copy.
    fn forloop_literal_step(vm: &Vm<'_>, body: usize, step_reg: usize) -> bool {
        // `FORPREP` sits right before the loop body; the step expression is the last one evaluated, so its code is the
        // instruction before the `FORPREP`
        let Some(fp) = body.checked_sub(1) else {
            return false;
        };
        let Some(prev) = fp.checked_sub(1) else {
            return false;
        };
        let (Some(&w_prep), Some(&w_prev)) = (vm.code.get(fp), vm.code.get(prev)) else {
            return false;
        };
        let (ip, iv) = (Instruction(w_prep), Instruction(w_prev));
        ip.opcode_raw() == OpCode::Forprep as u8
            && (iv.opcode_raw() == OpCode::Loadi as u8 || iv.opcode_raw() == OpCode::Loadk as u8)
            && iv.a() as usize == step_reg
    }

    fn forloop_ctl_copy(&mut self, a: usize, i1: Ref) {
        if cfg!(rustynail_lua54) && !mutants::active("forloop54_no_ctl_copy") {
            self.def(a + 3, i1);
        }
    }
}

// ---- P-B: library-call intrinsics (docs/JIT_TRACE_REF.md, "P-B decisions") ----

/// `posrelatI` of `lstrlib.c`.
/// P-O: IR operations that change nothing an exit could observe (the body of an inlined protected call may contain only these
/// before a guard): arithmetic, comparisons, constants, loads. Everything else (stores, barriers, allocations, calls, helpers,
/// control markers) is a side effect.
fn pcall_pure(op: TOp) -> bool {
    matches!(
        op,
        TOp::Kint
            | TOp::Knum
            | TOp::Kpri
            | TOp::Kptr
            | TOp::Sload
            | TOp::Add
            | TOp::Sub
            | TOp::Mul
            | TOp::Neg
            | TOp::Band
            | TOp::Bor
            | TOp::Bxor
            | TOp::Bnot
            | TOp::Shl
            | TOp::Shr
            | TOp::Idiv
            | TOp::Mod
            | TOp::Fadd
            | TOp::Fsub
            | TOp::Fmul
            | TOp::Fdiv
            | TOp::Fneg
            | TOp::Fabs
            | TOp::Fsqrt
            | TOp::Ffloor
            | TOp::Fmin
            | TOp::Fmax
            | TOp::ConvNumInt
            | TOp::F2iExact
            | TOp::Eq
            | TOp::Ne
            | TOp::Lt
            | TOp::Le
            | TOp::Gt
            | TOp::Ge
            | TOp::Ult
            | TOp::Uge
            | TOp::Fcmp
            | TOp::Eqref
            | TOp::Fload
            | TOp::Aref
            | TOp::Aload
            | TOp::Uref
            | TOp::Uload
            | TOp::Hrefk
            | TOp::Hrefv
            | TOp::Hload
            | TOp::Hmiss
            | TOp::Hshape
            | TOp::Uvrel
            | TOp::Uvge
    )
}

fn lib_posrelat_i(pos: i64, len: usize) -> usize {
    if pos > 0 {
        pos as usize
    } else if pos == 0 || pos < -(len as i64) {
        1
    } else {
        len.wrapping_add(pos as usize).wrapping_add(1)
    }
}

/// `getendpos` of `lstrlib.c` (the argument already read).
fn lib_getendpos(pos: i64, len: usize) -> usize {
    if pos > len as i64 {
        len
    } else if pos >= 0 {
        pos as usize
    } else if pos < -(len as i64) {
        0
    } else {
        len.wrapping_add(pos as usize).wrapping_add(1)
    }
}

impl Rec {
    /// The shared head of a recorded library call: the callee-identity guard (an entry guard when TR6d allows) and the room for
    /// the argument pushes. Returns `(func_rel, top_rel)`.
    fn lib_head(&mut self, vm: &Vm<'_>, a: usize, nargs: usize, addr: usize) -> R<(usize, usize)> {
        let d = self.cur_depth;
        let func_rel = self.frames[d].base_off + a;
        let top_rel = func_rel + 1 + nargs;
        self.need_ext(top_rel + 1)?;
        let (cr, _) = self.rd(vm, a)?;
        let kb = self.b.ir.konst(KVal::Ptr(addr as u64, PtrKind::Builtin));
        if !mutants::active("callee_guard_skip")
            && !(mutants::active("next_callee_guard_skip") && addr == jit_hooks::builtin_next())
        {
            self.entry_guard(TOp::Eqref, Ty::I64, cr, kb, 0)?;
        }
        Ok((func_rel, top_rel))
    }

    /// The tail of a recorded library call (the native's effects after every guard): TR6c / TR6b for the native frame, the push
    /// of the first result above the arguments (`push`: the native pushes its result there, as `lua_push*` does), the results moved
    /// to the function slot and nil-filled up to `wanted`; `top` for `wanted < 0`.
    fn lib_tail(
        &mut self,
        idx: usize,
        func_rel: usize,
        top_rel: usize,
        res: &[Ref],
        push: bool,
        wanted: i32,
    ) -> R<usize> {
        let d = self.cur_depth;
        if !mutants::active("native_room_skip") {
            self.room = self.room.max((top_rel + LUA_MINSTACK) as u32);
        }
        if !mutants::active("native_ci_skip") {
            self.max_ci = self.max_ci.max((self.ci_depth(d) + 1) as u8);
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let nmove = if wanted < 0 {
            res.len()
        } else {
            wanted as usize
        };
        if push {
            if let Some(&r) = res.first() {
                let r = self.pushed_copy(func_rel, top_rel, wanted, r);
                self.def_abs(top_rel, r);
            }
        }
        self.need_ext(func_rel + nmove + 1)?;
        for j in 0..nmove {
            let r = res.get(j).copied().unwrap_or(nil);
            // (MUTANT `libnopush_lose_res`: with `libnopush` the first result is not moved to the function slot)
            if j == 0 && self.cfg.libnopush && mutants::active("libnopush_lose_res") {
                continue;
            }
            self.def_abs(func_rel + j, r);
        }
        if wanted < 0 {
            self.top_rel = Some(func_rel + res.len());
        } else {
            // the native (`tostring` & co. end in `check_gc`) runs with `top` right above its results: a collector step clears the
            // dead slice above them, so the lockstep does not compare those slots (like `NEWTABLE`); which call the step lands on
            // depends on the allocation pattern of the whole run
            for slot in func_rel + nmove..self.sm.len() {
                self.stale.insert(slot);
            }
        }
        Ok(idx + 1)
    }

    /// Emits `Lib(kind, a, b, third)` of type `t` followed by the guard `NE %lib, 0` on the snapshot of the call. `hint` is the VM slot the
    /// lockstep reads the helper's result from after the call.
    fn lib_op(
        &mut self,
        kind: u32,
        t: Ty,
        a: Ref,
        b: Ref,
        third: Option<Ref>,
        hint: usize,
    ) -> R<Ref> {
        if matches!(
            kind,
            lib::SUB
                | lib::CHAR
                | lib::TYPENAME
                | lib::TOSTR
                | lib::GMATCH
                | lib::CHAR2
                | lib::CHAR3
                | lib::LOWER
                | lib::UPPER
                | lib::REVERSE
                | lib::REP
                | lib::REPS
                | lib::CORO_STATUS
                | lib::GSUB
        ) || lib::is_fmt(kind)
        {
            self.storm_check()?;
        }
        self.first_store.get_or_insert(self.b.ir.ins.len());
        let aux = kind | u32::from(third.unwrap_or(0)) << 8;
        let r = self.b.emit_flags(TOp::Lib, t, 0, a, b, aux)?;
        let z = self.kint(0);
        if !mutants::active("lib_ne_guard_skip") {
            self.guard(TOp::Ne, Ty::I64, r, z, 0)?;
        }
        self.pend_str.push(hint);
        Ok(r)
    }

    /// P-B: one more string allocation per iteration; aborts `AllocStorm` when the collector steps about as often as the loop allocates
    /// (see [`RecCfg::storm_step`]).
    fn storm_check(&mut self) -> R<()> {
        self.str_allocs += 1;
        let step = self.cfg.storm_step;
        if step != 0
            && step < STORM_FACTOR * STORM_BYTES * self.str_allocs
            && !mutants::active("storm_guard_skip")
        {
            return Err(AbortReason::AllocStorm);
        }
        Ok(())
    }

    /// The VM slot the lockstep reads the result of a native call from: the function slot when a result is kept, else the push slot.
    fn lib_hint(&self, vm: &Vm<'_>, a: usize, nargs: usize, wanted: i32) -> usize {
        if self.tail_lib {
            // N3b: a tail call returned already: the first result is in the function slot the frame was called from
            // (a vararg frame's `TAILCALL` moves its function slot back down before the native runs, so the results end up there)
            let f = &self.frames[self.cur_depth];
            return f.func_abs - f.vdelta;
        }
        if wanted == 0 {
            vm.base + a + 1 + nargs
        } else {
            vm.base + a
        }
    }

    /// N3b: `setmetatable(t, mt)` of a table `t` and a table or nil `mt`, as the `SETMT` `Lib` kind. Everything the C function checks and
    /// that can differ between iterations is checked by the helper at run time (a protected old metatable, a `__gc` in the new one: it
    /// does nothing and returns 0, the guard exits and the interpreter runs the call, with its error or its finalizer registration);
    /// the recording refuses what already fails or finalizes now (`MetaTable`) and every other argument type (`Nyi`: the interpreter's
    /// message).
    fn setmt_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 2 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let tv = vm.slot(a + 1);
        let Some(tbl) = tv.as_table() else {
            return Err(self.nyi());
        };
        if let Some(old) = tbl.metatable() {
            if super::asm::setmt_protected(&vm.st.g().heap, old) {
                return Err(AbortReason::MetaTable); // "cannot change a protected metatable"
            }
        }
        let mv = vm.slot(a + 2);
        if let Some(m) = mv.as_table() {
            // (before the model sees the table: the flag byte it copies includes the cache bit this lookup sets, as the VM's will)
            if vm.st.g().heap.fast_tm(Some(m), Tm::Gc).is_some() {
                return Err(AbortReason::MetaTable); // `__gc`: the interpreter registers the finalizer
            }
        } else if !mv.is_nil() {
            return Err(self.nyi());
        }
        let t = self.rd(vm, a + 1)?;
        if t.1 != Ty::Tab {
            return Err(self.nyi());
        }
        let m = self.rd(vm, a + 2)?;
        let mr = match m.1 {
            Ty::Tab => m.0,
            Ty::Nil => self.kint(0),
            _ => return Err(self.nyi()),
        };
        let hint = usize::MAX;
        self.lib_op(lib::SETMT, Ty::Int, t.0, mr, None, hint)?;
        // MUTANT `setmt_result_mt`: the call returns the metatable
        let res = if mutants::active("setmt_result_mt") && m.1 == Ty::Tab {
            m.0
        } else {
            t.0
        };
        self.lib_tail(idx, func_rel, top_rel, &[res], true, wanted)
    }

    /// [`jit_hooks::libfn_of`], without the library functions of `set_libfns_ext` whose `libcall` bit is off (they stay plain C calls: stitching, tail-call aborts as before).
    fn libfn_enabled(&self, addr: usize) -> Option<u8> {
        use jit_hooks::libfn as L;
        jit_hooks::libfn_of(addr).filter(|&f| match f {
            L::TBL_UNPACK => self.cfg.libcall_mask & 32 != 0,
            L::TBL_MOVE => self.cfg.libcall_mask & 64 != 0,
            L::TBL_CONCAT => self.cfg.libcall_mask & LC_CONCAT != 0,
            _ => true,
        })
    }

    /// `CALL` of a registered library function ([`jit_hooks::libfn_of`]).
    pub(super) fn lib_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        f: u8,
        addr: usize,
    ) -> R<usize> {
        use jit_hooks::libfn as L;
        match f {
            L::STR_SUB => self.lib_str_sub(vm, idx, a, nargs, wanted, addr),
            L::STR_BYTE => self.lib_str_byte(vm, idx, a, nargs, wanted, addr),
            L::STR_CHAR => self.lib_str_char(vm, idx, a, nargs, wanted, addr),
            L::MATH_TYPE => self.lib_math_type(vm, idx, a, nargs, wanted, addr),
            L::TOSTRING => self.lib_tostring(vm, idx, a, nargs, wanted, addr),
            L::RAWLEN => self.lib_rawlen(vm, idx, a, nargs, wanted, addr),
            L::TBL_INSERT => self.lib_tinsert(vm, idx, a, nargs, wanted, addr),
            L::TBL_REMOVE => self.lib_tremove(vm, idx, a, nargs, wanted, addr),
            L::TONUMBER | L::MATH_TOINTEGER => {
                self.lib_num_identity(vm, idx, a, nargs, wanted, addr, f)
            }
            L::MATH_FMOD => self.lib_fmod(vm, idx, a, nargs, wanted, addr),
            L::RAWGET if self.cfg.f2raw => self.lib_rawget(vm, idx, a, nargs, wanted, addr),
            L::RAWSET if self.cfg.f2raw => self.lib_rawset(vm, idx, a, nargs, wanted, addr),
            L::TBL_MOVE if self.cfg.libcall_mask & 64 != 0 => {
                self.lib_tmove(vm, idx, a, nargs, wanted, addr)
            }
            L::TBL_CONCAT if self.cfg.libcall_mask & LC_CONCAT != 0 => {
                self.lib_tconcat(vm, idx, a, nargs, wanted, addr)
            }
            L::TBL_UNPACK if self.cfg.libcall_mask & 32 != 0 => {
                self.lib_tunpack(vm, idx, a, nargs, wanted, addr)
            }
            _ => Err(AbortReason::CFunc),
        }
    }

    /// BUNDLE-G1: is the call at `a` `string.format("%s", s)` with a short-string `s` (the shape [`Rec::lib_fmt_s`] folds)? Anything
    /// else keeps the stitching C call.
    fn fmt_s_shape(&self, vm: &Vm<'_>, a: usize, nargs: usize) -> bool {
        if nargs != 2 {
            return false;
        }
        let (f, s) = (vm.slot(a + 1), vm.slot(a + 2));
        match (f.as_strref(), s.as_strref()) {
            (Some(f), Some(_))
                if f.get().as_bytes() == b"%s"
                    && ty_of_value(&vm.slot(a + 1)) == Some(Ty::ShrStr) =>
            {
                ty_of_value(&s) == Some(Ty::ShrStr)
            }
            _ => false,
        }
    }

    /// BUNDLE-G1: `string.format("%s", s)` with a short string `s` returns `s` itself (the native's `luaL_tolstring` of a string is the
    /// string, `luaL_addvalue` copies it into the buffer, `luaL_pushresult` interns the bytes again: the same short string). Guards: the
    /// callee is the builtin, the format register is the recorded `"%s"` string (a proto constant needs none), the argument is a short
    /// string (the type guard of its load). Any failure exits and the interpreter runs the real call.
    fn lib_fmt_s(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (f, ft) = self.rd(vm, a + 1)?;
        let (s, st) = self.rd(vm, a + 2)?;
        if ft != Ty::ShrStr || st != Ty::ShrStr {
            return Err(self.nyi());
        }
        if !mutants::active("g1fmt_fmt_guard_skip") {
            self.reg_key(vm, a + 1, f)?;
        }
        // MUTANT `g1fmt_result_fmt`: the result is the format string
        let r = if mutants::active("g1fmt_result_fmt") {
            f
        } else {
            s
        };
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// BUNDLE-C (`tfmt`): is the call at `a` `string.format(f, ...)` with a short-string format of `%d %x %X %s %c` items (one to five, see
    /// `rn_std::lib_string::jit_fmt_shape`), exactly as many arguments as items of the types the items take (integers for `d x X c`, strings or
    /// integers for `s`), and does the reference engine succeed on them now? Anything else keeps the stitching C call. No side effects.
    fn fmt_gen_ok(&self, vm: &Vm<'_>, a: usize, nargs: usize) -> bool {
        if !(2..=6).contains(&nargs) {
            return false;
        }
        let f = vm.slot(a + 1);
        let (Some(fs), Some(Ty::ShrStr)) = (f.as_strref(), ty_of_value(&f)) else {
            return false;
        };
        let fb = fs.get().as_bytes();
        let ext = self.cfg.libcall_mask & LC_FMTEXT != 0;
        let Some(kinds) = rn_std::lib_string::jit_fmt_shape(fb, ext) else {
            return false;
        };
        if kinds.len() != nargs - 1 {
            return false;
        }
        let mut vals = Vec::with_capacity(3);
        for (j, &k) in kinds.iter().enumerate() {
            let v = vm.slot(a + 2 + j);
            match ty_of_value(&v) {
                Some(t) if fmt_arg_ok(k, t, ext) => vals.push(v),
                _ => return false,
            }
        }
        let mut out = Vec::new();
        rn_std::lib_string::jit_format(&*vm.st, fb, &vals, &mut out)
    }

    /// BUNDLE-C (`tfmt`): `string.format(f, ...)` of a shape [`Rec::fmt_gen_ok`] accepted: one `LIB` op of kind `FMT_BASE + id` over the
    /// arguments (a constant nil fills the absent operands), guarded against the result kind seen (the helper's own check) and the format
    /// register being the recorded string (a proto constant needs none). The helper answers 0 (the guard exits, the interpreter runs the
    /// real call) for what the reference engine would reject or what depends on a metatable now.
    fn lib_fmt(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (f, ft) = self.rd(vm, a + 1)?;
        let fv = vm.slot(a + 1);
        let (Some(fs), Ty::ShrStr) = (fv.as_strref(), ft) else {
            return Err(self.nyi());
        };
        let fb = fs.get().as_bytes();
        let Some(id) = rn_std::lib_string::jit_fmt_register(fb) else {
            return Err(AbortReason::CFunc); // the registry is full
        };
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let mut ops = [nil; 5];
        let mut tys = [Ty::Nil; 5];
        let mut vals = Vec::with_capacity(5);
        let ext = self.cfg.libcall_mask & LC_FMTEXT != 0;
        let kinds = rn_std::lib_string::jit_fmt_shape(fb, ext).ok_or(AbortReason::Diverge)?;
        for (j, &k) in kinds.iter().enumerate() {
            let (r, t) = self.rd(vm, a + 2 + j)?;
            if !fmt_arg_ok(k, t, ext) {
                return Err(self.nyi());
            }
            ops[j] = r;
            tys[j] = t;
            vals.push(vm.slot(a + 2 + j));
        }
        let _ = tys;
        let mut out = Vec::new();
        if !rn_std::lib_string::jit_format(&*vm.st, fb, &vals, &mut out) {
            return Err(self.nyi());
        }
        if !mutants::active("tfmt_fmt_guard_skip") {
            self.reg_key(vm, a + 1, f)?;
        }
        let rty = if out.len() > rn_core::string::MAX_SHORT_LEN {
            Ty::LngStr
        } else {
            Ty::ShrStr
        };
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let r = if kinds.len() <= 3 {
            self.lib_op(
                lib::FMT_BASE + id as u32,
                rty,
                ops[0],
                ops[1],
                Some(ops[2]),
                hint,
            )?
        } else {
            // four or five arguments: the stash op carries the last ones (consecutive ops: nothing is allocated in between)
            let link = self.lib_op(lib::FMTX, Ty::Int, ops[2], ops[3], Some(ops[4]), hint)?;
            self.lib_op(
                lib::FMT_BASE + 64 + id as u32,
                rty,
                ops[0],
                ops[1],
                Some(link),
                hint,
            )?
        };
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// Section 78.1 (`stitch` bit 4): `string.gmatch(s, p)` of two strings: the `GMATCH_NEW` helper allocates the iterator closure (the guard behind
    /// it exits when the allocation failed: the interpreter's call raises the error).
    fn lib_gmatch_new(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (sr, st) = self.rd(vm, a + 1)?;
        let (pr, pt) = self.rd(vm, a + 2)?;
        if !matches!(st, Ty::ShrStr | Ty::LngStr) || !matches!(pt, Ty::ShrStr | Ty::LngStr) {
            return Err(self.nyi());
        }
        self.storm_check()?;
        self.first_store.get_or_insert(self.b.ir.ins.len());
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let r = self.lib_op(lib::GMATCH_NEW, Ty::Ccl, sr, pr, None, hint)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// Section 78.1 (`stitch` bit 4): `string.format(f)` of a short string `f` without `%`: the result is `f` itself (the buffer copy of a short
    /// string interns to the same object). The register is guarded to hold the recorded string (a proto constant needs no guard).
    fn lib_fmt0(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (f, ft) = self.rd(vm, a + 1)?;
        if ft != Ty::ShrStr {
            return Err(self.nyi());
        }
        if !mutants::active("fmt0_guard_skip") {
            self.reg_key(vm, a + 1, f)?;
        }
        self.lib_tail(idx, func_rel, top_rel, &[f], true, wanted)
    }

    /// F1: `string.len(s)` / `s:len()` of a string: its length, a load of the header (`TLEN` of a string).
    fn lib_str_len(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 1 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (s, t, _) = self.lib_str_arg(vm, a + 1)?;
        let r = self.b.emit_flags(
            TOp::Tlen,
            Ty::Int,
            0,
            s,
            NOREF,
            if t == Ty::ShrStr { 1 } else { 2 },
        )?;
        // MUTANT `f1_strlen_off`: the length is one too large
        let r = if mutants::active("f1_strlen_off") {
            let one = self.kint(1);
            self.ins(TOp::Add, Ty::Int, r, one)?
        } else {
            r
        };
        // the lockstep reads the length from the VM (the pushed result)
        self.post_slot = Some(vm.base + a + 1 + nargs);
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// Wave 13: `os.clock()` lowered directly to `TOp::Calln(CALLN_CLOCK)` (SysV FP `Op::CallF`,
    /// never CSE'd, admitted by `bh_pure_call` so tight loops keep `budhoist`).
    fn lib_os_clock(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 0 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let z = self.b.ir.knum(0.0);
        let r = self
            .b
            .emit(TOp::Calln, Ty::Num, z, NOREF, interp::CALLN_CLOCK)?;
        self.post_slot = Some(vm.base + a + 1 + nargs);
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// F2: `math.random(m)` / `math.random(m, n)` of integers: the `RANDOM` helper draws from the generator in the closure's upvalues. The interval
    /// is the run-time one (an empty interval, or a draw of -1, makes the helper answer 0: the interpreter runs the call and raises or draws).
    fn lib_random(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
    ) -> R<usize> {
        if !(1..=2).contains(&nargs) && !(nargs == 0 && self.cfg.libcall) {
            return Err(self.nyi()); // the float form, `random(0)`'s raw word, "wrong number of arguments"
        }
        let d = self.cur_depth;
        let func_rel = self.frames[d].base_off + a;
        let top_rel = func_rel + 1 + nargs;
        self.need_ext(top_rel + 1)?;
        let (cr, cty) = self.rd(vm, a)?;
        if cty != Ty::Ccl {
            return Err(AbortReason::Diverge);
        }
        if nargs == 0 {
            // BUNDLE-H (`libcall`): `math.random()`: the helper draws and returns the 53-bit integer plus one; the float is `(raw - 1) * 2^-53`
            let hint = self.lib_hint(vm, a, nargs, wanted);
            let z = self.kint(0);
            let raw = self.lib_op(lib::RANDF, Ty::Int, cr, z, None, hint)?;
            let km1 = self.kint(-1);
            let m = self.ins(TOp::Add, Ty::Int, raw, km1)?;
            let f = self.ins(TOp::ConvNumInt, Ty::Num, m, NOREF)?;
            // MUTANT `randf_scale_off`: the scale is 2^-52
            let scale = self.b.ir.knum(if mutants::active("randf_scale_off") {
                0.5 / (1u64 << 51) as f64
            } else {
                0.5 / (1u64 << 52) as f64
            });
            let r = self.ins(TOp::Fmul, Ty::Num, f, scale)?;
            return self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted);
        }
        let (low, up) = if nargs == 1 {
            let (u, vu) = self.lib_int_arg(vm, a + 1)?;
            if vu < 1 {
                return Err(self.nyi());
            }
            (self.kint(1), u)
        } else {
            let (l, vl) = self.lib_int_arg(vm, a + 1)?;
            let (u, vu) = self.lib_int_arg(vm, a + 2)?;
            if vl > vu {
                return Err(self.nyi());
            }
            (l, u)
        };
        // (the draw the interpreter makes right after this step: a -1 cannot be carried by the helper's result convention)
        let (vl, vu) = if nargs == 1 {
            (1, vm.slot(a + 1).as_int().unwrap_or(0))
        } else {
            (
                vm.slot(a + 1).as_int().unwrap_or(0),
                vm.slot(a + 2).as_int().unwrap_or(0),
            )
        };
        if rn_std::lib_math::jit_random_peek(&vm.slot(a), vl, vu).is_none() {
            return Err(self.nyi());
        }
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let raw = self.lib_op(lib::RANDOM, Ty::Int, cr, low, Some(up), hint)?;
        let km1 = self.kint(-1);
        let r = self.ins(TOp::Add, Ty::Int, raw, km1)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// F2: `getmetatable(t)` of a table whose metatable (if any) has no `__metatable` field: the metatable word of the table (`FLOAD`), nil
    /// for none. The absence of the field in the metatable is proven like a missing metamethod (`HMISS` walk of the recorded layout).
    fn getmt_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 1 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (tr, ty) = self.rd(vm, a + 1)?;
        if ty != Ty::Tab {
            return Err(self.nyi());
        }
        let tbl = vm.slot(a + 1).as_table().ok_or(AbortReason::Diverge)?;
        let mp = self.fload(tr, Field::Metatable, Ty::P64)?;
        let z = self.kint(0);
        let res = match tbl.metatable() {
            None => {
                if !mutants::active("getmt_null_skip") {
                    self.guard(TOp::Eq, Ty::I64, mp, z, 0)?;
                }
                self.b.ir.konst(KVal::Pri(Ty::Nil))
            }
            Some(m) if self.gmtid_reg(vm, idx, a, wanted, m).is_some() => {
                // Section 102.2 (`gmtid`): the next instruction compares the result with register `o`, which holds `m` now: the metatable word is
                // guarded identical to `o` (no null test: `o` is a table), and the `__metatable` absence is proven on `o`'s table (a guard on a
                // loop-invariant register is CSE'd with the pre-roll's copy). Both guards take the `CALL`'s snapshot: an exit re-runs
                // `getmetatable` in the interpreter.
                let o = self.gmtid_reg(vm, idx, a, wanted, m).unwrap_or(0);
                let (or, _) = self.rd(vm, o)?;
                if !mutants::active("gmtid_guard_skip") {
                    self.guard(TOp::Eq, Ty::I64, mp, or, 0)?;
                }
                let name = vm.st.g().heap.metatable_name();
                if m.short_str_node(name).is_some() {
                    return Err(self.nyi());
                }
                self.touch(&Value::table(m))?;
                if !mutants::active("getmt_protected_skip") {
                    let kname = self.b.ir.konst(KVal::Ptr(
                        payload_bits(&Value::string(name), Ty::ShrStr),
                        PtrKind::Raw,
                    ));
                    self.hash_absent(or, m, (kname, name))?;
                }
                GMTID_USED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                or
            }
            Some(m) => {
                if !mutants::active("getmt_null_skip") {
                    self.guard(TOp::Ne, Ty::I64, mp, z, 0)?;
                }
                let name = vm.st.g().heap.metatable_name();
                if m.short_str_node(name).is_some() {
                    return Err(self.nyi()); // a protected metatable (or a nil-valued field): the value of the field is the result
                }
                self.touch(&Value::table(m))?;
                if !mutants::active("getmt_protected_skip") {
                    let kname = self.b.ir.konst(KVal::Ptr(
                        payload_bits(&Value::string(name), Ty::ShrStr),
                        PtrKind::Raw,
                    ));
                    self.hash_absent(mp, m, (kname, name))?;
                }
                self.fload(tr, Field::Metatable, Ty::Tab)?
            }
        };
        self.lib_tail(idx, func_rel, top_rel, &[res], true, wanted)
    }

    /// F2: `assert(v, ...)` with a truthy `v`: returns its arguments (the type of `v` is a guard of its load; a falsy one raises).
    fn assert_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs == 0 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (vr, vt) = self.rd(vm, a + 1)?;
        if matches!(vt, Ty::Nil | Ty::False) {
            return Err(self.nyi()); // the error: the interpreter raises it
        }
        let nres = if wanted < 0 {
            nargs
        } else {
            (wanted as usize).min(nargs)
        };
        let mut res = vec![vr];
        for j in 1..nres {
            res.push(self.rd(vm, a + 1 + j)?.0);
        }
        // MUTANT `assert_extra_dropped`: only the first argument is returned
        if mutants::active("assert_extra_dropped") {
            res.truncate(1);
        }
        self.lib_tail(idx, func_rel, top_rel, &res, false, wanted)
    }

    /// F2: `rawget(t, k)` of an integer key inside the array part: the element, whatever the metatable.
    fn lib_rawget(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 2 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (tr, ty) = self.rd(vm, a + 1)?;
        if ty != Ty::Tab {
            return Err(self.nyi());
        }
        if self.cfg.idxdeep & 2 != 0 && self.rd(vm, a + 2)?.1 == Ty::ShrStr {
            return self.lib_rawget_str(vm, idx, a, func_rel, top_rel, wanted);
        }
        let (key, k) = self.lib_int_arg(vm, a + 2)?;
        let tbl = vm.slot(a + 1).as_table().ok_or(AbortReason::Diverge)?;
        if !(1..=i64::from(tbl.array_size())).contains(&k) {
            return Err(self.nyi());
        }
        let ev = match tbl.get_int_arr(k) {
            Some(v) => v,
            None if self.cfg.nilload => Value::NIL,
            None => return Err(AbortReason::TableNil),
        };
        let ety = ty_of_value(&ev).ok_or_else(|| self.nyi())?;
        self.touch(&ev)?;
        let aref = self.array_guards_raw(tr, key, tbl, ety != Ty::Nil, true)?;
        let r = self.guard(TOp::Aload, ety, aref, NOREF, 1)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// BUNDLE-N: `rawget(t, k)` of a short-string key: the present value (a guarded `HREFK` / `HREFV` + `HLOAD`) or `nil` (the absence proof, or a
    /// present nil node), whatever the metatable: it is never looked at.
    fn lib_rawget_str(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        func_rel: usize,
        top_rel: usize,
        wanted: i32,
    ) -> R<usize> {
        let (tr, _) = self.rd(vm, a + 1)?;
        let tv = vm.slot(a + 1);
        let tbl = tv.as_table().ok_or(AbortReason::Diverge)?;
        let (kr, _) = self.rd(vm, a + 2)?;
        let key = self.reg_key_any(vm, a + 2, kr, &tv, Ty::Tab)?;
        let found = tbl.short_str_node(key.1);
        if let Some(ix) = found {
            if ix >= 1 << 15 {
                return Err(AbortReason::TableHash);
            }
        }
        let r = match found {
            Some(ix) => {
                let ev = tbl.node_value(ix);
                let ety = if ev.tag() & 0x0F == LUA_TNIL {
                    Ty::Nil
                } else {
                    ty_of_value(&ev).ok_or_else(|| self.nyi())?
                };
                self.touch(&ev)?;
                let hr = self.hash_ref(tr, tbl, key.0, ix)?;
                self.guard(TOp::Hload, ety, hr, NOREF, 1)?
            }
            None => {
                if mutants::active("rawget_str_absent_skip") {
                    // (mutant: the key is taken as absent without a proof)
                } else {
                    self.hash_absent(tr, tbl, key)?;
                }
                self.b.ir.konst(KVal::Pri(Ty::Nil))
            }
        };
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// F2: `rawset(t, k, v)` of an integer key inside the array part: the plain store, whatever the metatable (`__newindex` is not
    /// looked at); returns `t`.
    fn lib_rawset(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 3 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (tr, ty) = self.rd(vm, a + 1)?;
        if ty != Ty::Tab {
            return Err(self.nyi());
        }
        let (key, k) = self.lib_int_arg(vm, a + 2)?;
        let val = self.rd(vm, a + 3)?;
        let tbl = vm.slot(a + 1).as_table().ok_or(AbortReason::Diverge)?;
        if !(1..=i64::from(tbl.array_size())).contains(&k) || val.1 == Ty::Nil {
            return Err(self.nyi());
        }
        let ev = tbl.get_int_arr(k).unwrap_or(Value::NIL);
        self.touch(&ev)?;
        let aref = self.array_guards_raw(tr, key, tbl, false, true)?;
        self.first_store.get_or_insert(self.b.ir.ins.len());
        self.astore(aref, val.0)?;
        if collectable(val.1) && !mutants::active("rawset_tbar_skip") {
            self.ins(TOp::Tbar, Ty::I64, tr, val.0)?;
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let res = if mutants::active("rawset_result_nil") {
            nil
        } else {
            tr
        };
        self.lib_tail(idx, func_rel, top_rel, &[res], true, wanted)
    }

    /// A string (not a number: `luaL_checklstring` would convert it in place) argument.
    fn lib_str_arg(&mut self, vm: &Vm<'_>, local: usize) -> R<(Ref, Ty, usize)> {
        let (r, t) = self.rd(vm, local)?;
        if !matches!(t, Ty::ShrStr | Ty::LngStr) {
            return Err(self.nyi());
        }
        let l = vm
            .slot(local)
            .as_strref()
            .ok_or(AbortReason::Diverge)?
            .get()
            .len();
        Ok((r, t, l))
    }

    /// An integer argument (a float with an integral value converts: not recorded).
    fn lib_int_arg(&mut self, vm: &Vm<'_>, local: usize) -> R<(Ref, i64)> {
        let (r, t) = self.rd(vm, local)?;
        if t != Ty::Int {
            return Err(self.nyi());
        }
        Ok((r, vm.slot(local).as_int().ok_or(AbortReason::Diverge)?))
    }

    /// `string.sub(s, i [, j])` with integer `i`, `j`.
    fn lib_str_sub(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if !(2..=3).contains(&nargs) {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (s, _, l) = self.lib_str_arg(vm, a + 1)?;
        let (i, vi) = self.lib_int_arg(vm, a + 2)?;
        let (j, vj) = if nargs == 3 {
            self.lib_int_arg(vm, a + 3)?
        } else {
            (self.kint(-1), -1)
        };
        let start = lib_posrelat_i(vi, l);
        let end = lib_getendpos(vj, l);
        let rl = if start <= end { end - start + 1 } else { 0 };
        let rty = if rl > rn_core::string::MAX_SHORT_LEN {
            Ty::LngStr
        } else {
            Ty::ShrStr
        };
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let r = self.lib_op(lib::SUB, rty, s, i, Some(j), hint)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// `string.byte(s [, i])` with one result.
    fn lib_str_byte(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs == 3 && self.cfg.f2byte {
            return self.lib_str_byte_range(vm, idx, a, wanted, addr);
        }
        if !(1..=2).contains(&nargs) {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (s, _, l) = self.lib_str_arg(vm, a + 1)?;
        let (i, vi) = if nargs == 2 {
            self.lib_int_arg(vm, a + 2)?
        } else {
            (self.kint(1), 1)
        };
        if lib_posrelat_i(vi, l) != lib_getendpos(vi, l) {
            return Err(self.nyi()); // no result, or a range
        }
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let raw = if self.cfg.pureb && 1 <= vi && vi <= l as i64 {
            let one = self.kint(1);
            if nargs == 2 && !mutants::active("byte_range_guard_skip") {
                self.guard(TOp::Ge, Ty::I64, i, one, 0)?;
            }
            if !mutants::active("pureb_len_guard_skip") {
                let ts = self.rd(vm, a + 1)?.1;
                let fl = if ts == Ty::ShrStr { 1 } else { 2 };
                let n0 = self.b.ir.ins.len();
                let ls = self.b.emit_flags(TOp::Tlen, Ty::Int, 0, s, NOREF, fl)?;
                if self.b.ir.ins.len() > n0 {
                    self.pend_lens.push_back(l as i64);
                }
                self.guard(TOp::Le, Ty::I64, i, ls, 0)?;
            }
            self.first_store.get_or_insert(self.b.ir.ins.len());
            let r = self
                .b
                .emit_flags(TOp::Lib, Ty::Int, super::ir::F_PUREB, s, i, lib::BYTE)?;
            self.pend_str.push(hint);
            r
        } else {
            self.lib_op(lib::BYTE, Ty::Int, s, i, None, hint)?
        };
        let km1 = self.kint(-1);
        let r = self.ins(TOp::Add, Ty::Int, raw, km1)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// F2: `string.byte(s, i, j)` with `1 <= i <= j <= #s` and at most `MAX_BYTE_RANGE` results that the call site wants all of (`wanted` is
    /// at least the count): the guards say that `i >= 1` and `j == i + n - 1` (the same count at run time; the last `BYTE` guards `j <= #s`), then one `BYTE` per
    /// result. Other shapes (negative or clamped positions, an open result list) abort `Nyi` as before.
    fn lib_str_byte_range(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        const MAX_BYTE_RANGE: i64 = 8;
        let nargs = 3;
        let (s_v, i_v, j_v) = (vm.slot(a + 1), vm.slot(a + 2), vm.slot(a + 3));
        let (Some(sref), Some(vi), Some(vj)) = (s_v.as_strref(), i_v.as_int(), j_v.as_int()) else {
            return Err(self.nyi());
        };
        let l = sref.get().len() as i64;
        let n = vj.wrapping_sub(vi).wrapping_add(1);
        // (section 84.2, `mrset`: an open result list takes all `n`; the count guard below makes it the count at run time)
        let open = wanted < 0 && self.cfg.mrset;
        if vi < 1
            || vj < vi
            || vj > l
            || !(1..=MAX_BYTE_RANGE).contains(&n)
            || (wanted < n as i32 && !open)
        {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (s, _, _) = self.lib_str_arg(vm, a + 1)?;
        let (i, _) = self.lib_int_arg(vm, a + 2)?;
        let (j, _) = self.lib_int_arg(vm, a + 3)?;
        let one = self.kint(1);
        if !mutants::active("byte_range_guard_skip") {
            self.guard(TOp::Ge, Ty::I64, i, one, 0)?;
            let last = if n == 1 {
                i
            } else {
                let dn = self.kint(n - 1 - i64::from(mutants::active("byte_range_count_off")));
                self.ins(TOp::Add, Ty::Int, i, dn)?
            };
            self.guard(TOp::Eq, Ty::I64, j, last, 0)?;
            // (without `pureb`, `j <= #s` is the guard of the last `BYTE`: its helper answers 0 for a position behind the end)
        }
        // B1 (`pureb`): one `j <= #s` guard (a `TLEN` of the string) proves every position, then `BYTE`s without guards that DCE drops when
        // their result is dead (with the guards above, the helper never answers 0)
        let pureb = self.cfg.pureb && n >= 2;
        if pureb && !mutants::active("pureb_len_guard_skip") {
            let ts = self.rd(vm, a + 1)?.1;
            let fl = if ts == Ty::ShrStr { 1 } else { 2 };
            let n0 = self.b.ir.ins.len();
            let ls = self.b.emit_flags(TOp::Tlen, Ty::Int, 0, s, NOREF, fl)?;
            if self.b.ir.ins.len() > n0 {
                self.pend_lens.push_back(l);
            }
            self.guard(TOp::Le, Ty::I64, j, ls, 0)?;
        }
        let km1 = self.kint(-1);
        let mut res = Vec::new();
        for p in 0..n {
            let ix = if p == 0 {
                i
            } else {
                let kp = self.kint(p);
                self.ins(TOp::Add, Ty::Int, i, kp)?
            };
            let hint = vm.base + a + p as usize;
            let raw = if pureb {
                self.first_store.get_or_insert(self.b.ir.ins.len());
                let r =
                    self.b
                        .emit_flags(TOp::Lib, Ty::Int, super::ir::F_PUREB, s, ix, lib::BYTE)?;
                self.pend_str.push(hint);
                r
            } else {
                self.lib_op(lib::BYTE, Ty::Int, s, ix, None, hint)?
            };
            res.push(self.ins(TOp::Add, Ty::Int, raw, km1)?);
        }
        // the native pushes every result above its arguments
        self.need_ext(top_rel + res.len() + 1)?;
        // Section 163V (`bytenopush`): the copies of results 2..n above the arguments are stale stack (the results move to the function slot below, and
        // nothing reads the registers above them before a write): they are not defined, so no snapshot carries them and no loop PHI holds them
        for (p, &r) in res.iter().enumerate().skip(1) {
            if self.cfg.bytenopush {
                self.stale.insert(top_rel + p);
            } else {
                self.def_abs(top_rel + p, r);
            }
        }
        // (MUTANT `bytenopush_lose_last`: the last result is not moved to its register: it reads nil)
        let keep = if self.cfg.bytenopush && n >= 2 && mutants::active("bytenopush_lose_last") {
            res.len() - 1
        } else {
            res.len()
        };
        self.lib_tail(idx, func_rel, top_rel, &res[..keep], true, wanted)
    }

    /// `string.char(n)` with one argument.
    fn lib_str_char(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if self.cfg.libcall_mask & LC_CHARN != 0 && self.cfg.tfmt && (4..=5).contains(&nargs) {
            return self.lib_str_char_n(vm, idx, a, nargs, wanted, addr);
        }
        // BUNDLE-H (`libcall`): two or three arguments are one `LIB` op of kind `CHAR2` / `CHAR3`
        if nargs != 1 && !(self.cfg.libcall && (2..=3).contains(&nargs)) {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let mut ops = [NOREF; 3];
        for (j, o) in ops.iter_mut().enumerate().take(nargs) {
            let (n, vn) = self.lib_int_arg(vm, a + 1 + j)?;
            if !(0..=255).contains(&vn) {
                return Err(self.nyi()); // "value out of range"
            }
            *o = n;
        }
        let hint = self.lib_hint(vm, a, nargs, wanted);
        // Fuse `io.write(string.char(b))`: next instruction is `CALL (a-1) 0 1` (open multires) or
        // `CALL (a-1) 2 1` (parenthesized 1-arg) with `wanted == 0` on `io.write`.
        if nargs == 1
            && (wanted == -1 || wanted == 1)
            && a > 0
            && !mutants::any_active()
            && self.fused_iowrite.is_none()
            && vm.code.get(idx + 1).is_some_and(|&w| {
                let ni = Instruction(w);
                ni.opcode() == Some(OpCode::Call)
                    && ni.a() as usize == a - 1
                    && ni.c() == 1
                    && ((wanted == -1 && ni.b() == 0) || (wanted == 1 && ni.b() == 2))
            })
        {
            let io_addr = rn_std::lib_io::jit_iowrite_addr();
            let io_v = vm.slot(a - 1);
            if io_v.tag() == LUA_VLCF && io_v.as_native().map_or(0, |f| f as usize) == io_addr {
                let (io_r, _) = self.rd(vm, a - 1)?;
                let kio = self.b.ir.konst(KVal::Ptr(io_addr as u64, PtrKind::Builtin));
                self.entry_guard(TOp::Eqref, Ty::I64, io_r, kio, 0)?;
                let z = self.kint(0);
                self.lib_op(lib::IOWRITE_BYTE, Ty::Int, ops[0], z, None, usize::MAX)?;
                self.fused_iowrite = Some((self.cur_depth, idx + 1, a - 1));
                let d = self.cur_depth;
                if !mutants::active("native_room_skip") {
                    self.room = self.room.max((top_rel + LUA_MINSTACK) as u32);
                }
                if !mutants::active("native_ci_skip") {
                    self.max_ci = self.max_ci.max((self.ci_depth(d) + 1) as u8);
                }
                if wanted < 0 {
                    self.top_rel = Some(func_rel + 1);
                }
                for slot in func_rel..self.sm.len() {
                    self.stale.insert(slot);
                }
                return Ok(idx + 1);
            }
        }
        let r = match nargs {
            1 => {
                let z = self.kint(0);
                self.lib_op(lib::CHAR, Ty::ShrStr, ops[0], z, None, hint)?
            }
            2 => self.lib_op(lib::CHAR2, Ty::ShrStr, ops[0], ops[1], None, hint)?,
            _ => self.lib_op(lib::CHAR3, Ty::ShrStr, ops[0], ops[1], Some(ops[2]), hint)?,
        };
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// `string.char` of four or five integers: the `FMT` helper over the format `"%c%c%c%c[%c]"`, whose bytes are those of `string.char`
    /// for codes in `0..=255`; each code is guarded to that range (`%c` would truncate where `string.char` raises).
    fn lib_str_char_n(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let Some(id) = rn_std::lib_string::jit_fmt_register(&b"%c%c%c%c%c"[..2 * nargs]) else {
            return Err(AbortReason::CFunc); // the registry is full
        };
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let mut ops = [nil; 5];
        let k256 = self.kint(256);
        for (j, o) in ops.iter_mut().enumerate().take(nargs) {
            let (n, vn) = self.lib_int_arg(vm, a + 1 + j)?;
            if !(0..=255).contains(&vn) {
                return Err(self.nyi()); // "value out of range"
            }
            if !mutants::active("charn_guard_skip") {
                self.guard(TOp::Ult, Ty::I64, n, k256, 0)?;
            }
            *o = n;
        }
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let link = self.lib_op(lib::FMTX, Ty::Int, ops[2], ops[3], Some(ops[4]), hint)?;
        let r = self.lib_op(
            lib::FMT_BASE + 64 + id as u32,
            Ty::ShrStr,
            ops[0],
            ops[1],
            Some(link),
            hint,
        )?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// `table.concat(t [, sep])` of a table without a metatable with a string `sep`: one `LIB` op of kind `CONCAT` (the helper
    /// reads the elements and answers 0, so the guard exits and the interpreter runs the call, for anything but a plain success).
    /// Every other shape (`i` / `j`, a numeric or nil separator, a separator and more than [`CONCAT_SEP_MAX`] elements) is a plain C
    /// call, as with the bit off.
    fn lib_tconcat(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if !(1..=2).contains(&nargs) {
            return self.lib_unrecorded(idx);
        }
        let sep_len = if nargs == 2 {
            match vm.slot(a + 2).as_strref() {
                Some(s) => s.get().len(),
                None => return self.lib_unrecorded(idx),
            }
        } else {
            0
        };
        let Some(tbl) = vm.slot(a + 1).as_table() else {
            return self.lib_unrecorded(idx);
        };
        if tbl.metatable().is_some() {
            return self.lib_unrecorded(idx);
        }
        if nargs == 2 && tbl.len(&vm.st.g().heap) as u64 > CONCAT_SEP_MAX {
            return self.lib_unrecorded(idx);
        }
        let Some(len) = concat_len(tbl, &*vm.st, sep_len) else {
            return self.lib_unrecorded(idx);
        };
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (t, tt) = self.rd(vm, a + 1)?;
        if tt != Ty::Tab {
            return Err(self.nyi());
        }
        let rty = if len > rn_core::string::MAX_SHORT_LEN {
            Ty::LngStr
        } else {
            Ty::ShrStr
        };
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let sep = if nargs == 2 {
            self.lib_str_arg(vm, a + 2)?.0
        } else {
            self.kint(0)
        };
        let r = self.lib_op(lib::CONCAT, rty, t, sep, None, hint)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// BUNDLE-H (`libcall`): `string.lower(s)` / `upper(s)` / `reverse(s)` (one string argument, the result has its length) and
    /// `string.rep(s, n [, sep])` (a string, an integer and, for three arguments, a string: the result is built by the helper, which
    /// answers 0 above [`lib::REP_MAX`] bytes so the interpreter allocates it or raises).
    fn lib_strfn(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        let which = rn_std::lib_string::jit_str_fns()
            .iter()
            .position(|&x| x == addr)
            .ok_or(AbortReason::Diverge)?;
        if which < 3 {
            if nargs != 1 {
                return Err(self.nyi());
            }
            let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
            let (s, t, _) = self.lib_str_arg(vm, a + 1)?;
            let hint = self.lib_hint(vm, a, nargs, wanted);
            let kind = [lib::LOWER, lib::UPPER, lib::REVERSE][which];
            let z = self.kint(0);
            let r = self.lib_op(kind, t, s, z, None, hint)?;
            return self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted);
        }
        if !(2..=3).contains(&nargs) || !self.cfg.libcall_rep {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (s, _, l) = self.lib_str_arg(vm, a + 1)?;
        let (n, vn) = self.lib_int_arg(vm, a + 2)?;
        let (sep, lsep) = if nargs == 3 {
            let (r, _, ls) = self.lib_str_arg(vm, a + 3)?;
            (Some(r), ls)
        } else {
            (None, 0)
        };
        // the length of the result as the library computes it
        let total = if vn <= 0 || l + lsep == 0 {
            0
        } else {
            (l + lsep)
                .checked_mul(vn as usize)
                .map(|x| x - lsep)
                .ok_or_else(|| self.nyi())?
        };
        if total > lib::REP_MAX {
            return Err(self.nyi());
        }
        let rty = if total > rn_core::string::MAX_SHORT_LEN {
            Ty::LngStr
        } else {
            Ty::ShrStr
        };
        if self.cfg.libcall_repcls && !mutants::active("repcls_guard_skip") {
            // BUNDLE-R (`libcall` bit 4): the class of the result as an ordinary guard on the computed length, `(len(s) + len(sep)) * n - len(sep)`
            // against the short-string limit (`n` is first guarded into `0..=REP_MAX`, so the product cannot wrap for any string that fits
            // the helper's cap; the helper still refuses a result of the other class). A mixed-class loop then exits at this guard, which is an
            // `Other` exit (a side trace can follow it); before, the class mismatch was the helper's answer 0 behind the allocation guard
            // (`Alloc` site: no side traces, a storm of exits).
            if vn <= 0 {
                // a count of zero or less gives the empty string (a short one) whatever the lengths are
                let z = self.kint(0);
                self.guard(TOp::Le, Ty::I64, n, z, 0)?;
            } else {
                let lim = self.kint(lib::REP_MAX as i64 + 1);
                self.guard(TOp::Ult, Ty::I64, n, lim, 0)?;
                let flag = |t: Ty| if t == Ty::ShrStr { 1 } else { 2 };
                let ts = self.rd(vm, a + 1)?.1;
                let n0 = self.b.ir.ins.len();
                let ls = self
                    .b
                    .emit_flags(TOp::Tlen, Ty::Int, 0, s, NOREF, flag(ts))?;
                if self.b.ir.ins.len() > n0 {
                    self.pend_lens.push_back(l as i64);
                }
                let (per, lsp) = match sep {
                    Some(p) => {
                        let tp = self.rd(vm, a + 3)?.1;
                        let n1 = self.b.ir.ins.len();
                        let lp = self
                            .b
                            .emit_flags(TOp::Tlen, Ty::Int, 0, p, NOREF, flag(tp))?;
                        if self.b.ir.ins.len() > n1 {
                            self.pend_lens.push_back(lsep as i64);
                        }
                        (self.ins(TOp::Add, Ty::Int, ls, lp)?, Some(lp))
                    }
                    None => (ls, None),
                };
                let prod = self.ins(TOp::Mul, Ty::Int, per, n)?;
                let tot = match lsp {
                    Some(lp) => self.ins(TOp::Sub, Ty::Int, prod, lp)?,
                    None => prod,
                };
                let kl = self.kint(rn_core::string::MAX_SHORT_LEN as i64);
                self.guard(
                    if rty == Ty::LngStr { TOp::Gt } else { TOp::Le },
                    Ty::I64,
                    tot,
                    kl,
                    0,
                )?;
            }
        }
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let r = match sep {
            None => self.lib_op(lib::REP, rty, s, n, None, hint)?,
            Some(p) => self.lib_op(lib::REPS, rty, s, n, Some(p), hint)?,
        };
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// `math.type(x)`: the name of the number kind (the string is interned by the helper), `nil` for anything else.
    fn lib_math_type(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 1 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (_, t) = self.rd(vm, a + 1)?;
        let r = match t {
            Ty::Int | Ty::Num => {
                let k = self.kint(if t == Ty::Int { 8 } else { 9 });
                let z = self.kint(0);
                let hint = self.lib_hint(vm, a, nargs, wanted);
                self.lib_op(lib::TYPENAME, Ty::ShrStr, k, z, None, hint)?
            }
            _ => self.b.ir.konst(KVal::Pri(Ty::Nil)),
        };
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// `type(v)`: the callee is the C closure whose upvalues are the type names; the helper checks the closure's function at run time and
    /// returns the name (an upvalue of the closure: no allocation).
    pub(super) fn lib_type(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
    ) -> R<usize> {
        if nargs == 0 {
            return Err(self.nyi());
        }
        let d = self.cur_depth;
        let func_rel = self.frames[d].base_off + a;
        let top_rel = func_rel + 1 + nargs;
        self.need_ext(top_rel + 1)?;
        let (cr, cty) = self.rd(vm, a)?;
        if cty != Ty::Ccl {
            return Err(AbortReason::Diverge);
        }
        let (_, _) = self.rd(vm, a + 1)?; // the argument's type is a guard of its load
        let tidx = vm.slot(a + 1).type_of() as i64;
        let k = self.kint(tidx);
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let r = self.lib_op(lib::TYPE, Ty::ShrStr, cr, k, None, hint)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// `tostring(v)` for numbers, strings (no string `__tostring`), nil, and booleans (no type metatable).
    fn lib_tostring(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 1 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (x, t) = self.rd(vm, a + 1)?;
        let (arg0, tag, rty) = match t {
            Ty::Int | Ty::Num => (x, 0i64, Ty::ShrStr),
            Ty::ShrStr | Ty::LngStr => {
                if vm
                    .st
                    .type_metatable(rn_core::value::LuaType::String)
                    .is_some_and(|mt| !mt.get_str(vm.st.g().tostring_key).is_nil())
                {
                    return Err(self.nyi());
                }
                (x, 1i64, t)
            }
            Ty::Nil => {
                if vm.st.type_metatable(rn_core::value::LuaType::Nil).is_some() {
                    return Err(self.nyi());
                }
                (self.kint(0), 2i64, Ty::ShrStr)
            }
            Ty::False => {
                if vm
                    .st
                    .type_metatable(rn_core::value::LuaType::Boolean)
                    .is_some()
                {
                    return Err(self.nyi());
                }
                (self.kint(0), 3i64, Ty::ShrStr)
            }
            Ty::True => {
                if vm
                    .st
                    .type_metatable(rn_core::value::LuaType::Boolean)
                    .is_some()
                {
                    return Err(self.nyi());
                }
                (self.kint(0), 4i64, Ty::ShrStr)
            }
            _ => return Err(self.nyi()),
        };
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let tag_k = self.kint(tag);
        let r = self.lib_op(lib::TOSTR, rty, arg0, tag_k, None, hint)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// `rawlen(t)` / `rawlen(s)`: the length, no `__len`.
    fn lib_rawlen(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 1 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (x, t) = self.rd(vm, a + 1)?;
        let r = match t {
            Ty::Tab => {
                self.first_store.get_or_insert(self.b.ir.ins.len());
                self.b.emit_flags(TOp::Tlen, Ty::Int, 0, x, NOREF, 0)?
            }
            Ty::ShrStr | Ty::LngStr => self.b.emit_flags(
                TOp::Tlen,
                Ty::Int,
                0,
                x,
                NOREF,
                if t == Ty::ShrStr { 1 } else { 2 },
            )?,
            _ => return Err(self.nyi()),
        };
        // the lockstep reads the border from the VM (the pushed result)
        self.post_slot = Some(vm.base + a + 1 + nargs);
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// The border the recorder expects of a table without metatable: the leading non-nil elements of its array part (an estimate; a
    /// wrong one is caught by the lockstep, which compares the VM's elements with the model's).
    fn lib_border(tbl: TableRef) -> i64 {
        let mut n = 0i64;
        while n < i64::from(tbl.array_size()) && tbl.peek_int_arr(n + 1).is_some() {
            n += 1;
        }
        n
    }

    /// The only border of `tbl` when it has exactly one (the array part is a prefix of non-nils followed by nils only, and when the prefix fills
    /// the array part, `t[asize + 1]` is absent); `None` otherwise (`#t` may be any of several borders, or need the hash part).
    fn lib_border_exact(tbl: TableRef) -> Option<i64> {
        let asize = i64::from(tbl.array_size());
        let n = Self::lib_border(tbl);
        for k in n + 1..=asize {
            if tbl.peek_int_arr(k).is_some() {
                return None;
            }
        }
        if n == asize && !tbl.get_int(asize + 1).is_nil() {
            return None;
        }
        Some(n)
    }

    /// BUNDLE-R (`libcall` bit 5): `table.unpack(t [, i [, j]])` of a table without a metatable, at most 16 results: without `j` one
    /// `TLEN` guarded to the length seen, integer `i` / `j` guarded to the values seen, then the elements `t[i] .. t[j]` as array
    /// loads (no helper). The results are pushed above the arguments as the native does.
    fn lib_tunpack(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        const MAX_UNPACK: i64 = 16;
        if !(1..=3).contains(&nargs) {
            return self.lib_unrecorded(idx);
        }
        let tv = vm.slot(a + 1);
        // (a shape this does not record is a plain C call, as with the bit off: it stitches or aborts `CFunc`)
        let Some(tbl) = tv.as_table().filter(|t| t.metatable().is_none()) else {
            return self.lib_unrecorded(idx);
        };
        let from = match nargs {
            1 => 1,
            _ => match vm.slot(a + 2).as_int() {
                Some(i) => i,
                None => return self.lib_unrecorded(idx),
            },
        };
        let to = match nargs {
            3 => vm.slot(a + 3).as_int(),
            _ => Self::lib_border_exact(tbl),
        };
        let Some(to) = to else {
            return self.lib_unrecorded(idx);
        };
        let count = if to < from {
            0
        } else {
            to.saturating_sub(from).saturating_add(1)
        };
        // (with `i` / `j` the elements must all be in the array part; `t[1 .. #t]` is by definition)
        if count > MAX_UNPACK
            || (nargs > 1 && count > 0 && (from < 1 || to > i64::from(tbl.array_size())))
        {
            return self.lib_unrecorded(idx);
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let t = self.rd(vm, a + 1)?;
        if t.1 != Ty::Tab {
            return Err(self.nyi());
        }
        if !mutants::active("tunpack_meta_skip") {
            self.meta_guard(t.0, tbl, rn_core::meta::Tm::Len)?;
        }
        for j in 2..=nargs {
            let (r, v) = self.lib_int_arg(vm, a + j)?;
            if !mutants::active("tunpack_args_guard_skip") {
                let k = self.kint(v);
                self.guard(TOp::Eq, Ty::I64, r, k, 0)?;
            }
        }
        if nargs < 3 {
            let n = self.b.emit_flags(TOp::Tlen, Ty::Int, 0, t.0, NOREF, 0)?;
            self.post_val = Some(Value::int(to));
            if !mutants::active("tunpack_len_guard_skip") {
                let kn = self.kint(to);
                self.guard(TOp::Eq, Ty::I64, n, kn, 0)?;
            }
        }
        let mut res = Vec::new();
        for p in 0..count {
            let p = from + p;
            let key = self.kint(p + i64::from(mutants::active("tunpack_off_by_one")));
            res.push(self.array_get(vm, t, a + 1, key, p)?);
        }
        // the native pushes every result above its arguments
        self.need_ext(top_rel + res.len() + 1)?;
        for (p, &r) in res.iter().enumerate().skip(1) {
            self.def_abs(top_rel + p, r);
        }
        self.lib_tail(idx, func_rel, top_rel, &res, true, wanted)
    }

    /// BUNDLE-R: a call of a library function the recorder knows but not in this shape: what a plain C call does (stitch, or `CFunc`); a tail call keeps
    /// its `TailCall` abort.
    fn lib_unrecorded(&mut self, idx: usize) -> R<usize> {
        if self.tail_lib {
            return Err(AbortReason::TailCall);
        }
        self.stitch(idx, AbortReason::CFunc)
    }

    /// BUNDLE-R (`libcall` bit 6): `table.move(a1, f, e, t [, a2])` of tables without metatables, at most 16 elements (`1 <= f <= e`, `t >= 1`): `f`, `e`, `t` are
    /// guarded to the values seen (they fold when constants), the two tables to be the same / different objects as seen, and the copy is
    /// unrolled in the library's order (`fwd`: first to last, else last to first) as an array load and store per element (the stores keep the
    /// write barrier and the growth path of `table.insert`). The result is the destination table.
    fn lib_tmove(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        const MAX_MOVE: i64 = 16;
        if !(4..=5).contains(&nargs) {
            return self.lib_unrecorded(idx);
        }
        // (a shape this does not record is a plain C call, as with the bit off: it stitches or aborts `CFunc`)
        let Some(ints) = (2..=4)
            .map(|j| vm.slot(a + j).as_int())
            .collect::<Option<Vec<_>>>()
        else {
            return self.lib_unrecorded(idx);
        };
        let (f, e, t) = (ints[0], ints[1], ints[2]);
        let n = e.wrapping_sub(f).wrapping_add(1);
        if f < 1 || t < 1 || e < f || n > MAX_MOVE || t > i64::MAX - MAX_MOVE {
            return self.lib_unrecorded(idx);
        }
        let sv = vm.slot(a + 1);
        let Some(stbl) = sv.as_table() else {
            return self.lib_unrecorded(idx);
        };
        let (dslot, dtbl) = if nargs == 5 && !vm.slot(a + 5).is_nil() {
            let Some(dt) = vm.slot(a + 5).as_table() else {
                return self.lib_unrecorded(idx);
            };
            (a + 5, dt)
        } else {
            (a + 1, stbl)
        };
        if stbl.metatable().is_some() || dtbl.metatable().is_some() {
            return self.lib_unrecorded(idx);
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        self.need_ext(top_rel + 1)?;
        let (fr, _) = self.lib_int_arg(vm, a + 2)?;
        let (er, _) = self.lib_int_arg(vm, a + 3)?;
        let (tr, _) = self.lib_int_arg(vm, a + 4)?;
        let src = self.rd(vm, a + 1)?;
        let dst = if dslot == a + 1 {
            src
        } else if nargs == 5 {
            // (the fifth argument may be nil: the destination is then the source; a nil is a type guard of the load)
            self.rd(vm, dslot)?
        } else {
            src
        };
        if src.1 != Ty::Tab || dst.1 != Ty::Tab {
            return Err(self.nyi());
        }
        if !mutants::active("tmove_args_guard_skip") {
            for (r, v) in [(fr, f), (er, e), (tr, t)] {
                let k = self.kint(v);
                self.guard(TOp::Eq, Ty::I64, r, k, 0)?;
            }
        }
        let same = stbl.as_ptr() == dtbl.as_ptr();
        if !mutants::active("tmove_same_guard_skip") && src.0 != dst.0 {
            self.guard(
                if same { TOp::Eqref } else { TOp::Ne },
                Ty::I64,
                src.0,
                dst.0,
                0,
            )?;
        }
        // (the library: `t > e || t <= f || (a2 given and different from a1)`)
        let fwd = t > e || t <= f || (dslot != a + 1 && !same);
        // the lockstep copies elements of the model lazily, after the VM has run the call: copy every element the IR reads or overwrites now
        let (hs, hd) = (self.handle(stbl), self.handle(dtbl));
        for i in 0..n {
            if f + i <= i64::from(stbl.array_size()) {
                self.fill_elem(hs, (f + i - 1) as usize);
            }
            if t + i <= i64::from(dtbl.array_size()) {
                self.fill_elem(hd, (t + i - 1) as usize);
            }
        }
        // Same table: the elements are read (type / bounds guards) BEFORE the first store. A guard that fails between two stores exits to
        // the `CALL`, which the interpreter re-executes from the start over the partly moved elements; an overlapping move is not
        // idempotent (`move(t, 2, 6, 3)` run twice over a half-done first run copies the wrong values). The loads of the copy loop
        // below are then ordinary (CSE-able) re-reads of elements that no store before them has touched. A different destination
        // table is idempotent (the sources are not modified), so it needs no pre-read. (BUNDLE-VA: `instruction_count_identity`
        // `br_lib` `+exitstorm=7` found a storm exit between two stores; a natural guard failure has the same effect.)
        // The copy below uses these very values: a re-read after an insertion (`TSET` of a destination index beyond the array part,
        // which resyncs the model from the VM's final contents, the whole call having run) would read an element the move has
        // already overwritten (jit-diff `br` seeds 61 / 135 / 183, `+verify`: `table 2[8]: VM 18, IR ...`).
        let mut pre: Vec<Ref> = Vec::new();
        if same && !mutants::active("tmove_no_preread") {
            for i in 0..n {
                let ks = self.kint(f + i);
                pre.push(self.array_get(vm, src, a + 1, ks, f + i)?);
            }
        }
        let order: Vec<i64> = if fwd != mutants::active("tmove_order_flip") {
            (0..n).collect()
        } else {
            (0..n).rev().collect()
        };
        // Same table, every destination element inside the array part: the bounds / metatable guards of ALL the destination
        // elements come before the first store, and the stores follow back to back without a guard in between. A guard of
        // `array_set` between two stores (kept when the optimiser does not merge it with an earlier one: `-cse`, or a destination
        // index no source index covers) is an exit in the middle of a non-idempotent copy: the interpreter then re-executes the
        // `CALL` over the half-moved table (`br_lib` `m2`, `-fold -cse +exitstorm=7`: `1,3,3,3,3,4,4,8,9,10`).
        let mut arefs: Vec<Ref> = Vec::new();
        let two_phase = same
            && !mutants::active("tmove_interleaved_guards")
            && (0..n).all(|i| {
                let k = t + i;
                let old_none = dtbl.get_int_arr(k).is_none();
                (1..=i64::from(dtbl.array_size())).contains(&k)
                    && !(old_none && ty_of_value(&stbl.get_int(f + i)) == Some(Ty::Nil))
            });
        if two_phase {
            arefs = vec![NOREF; n as usize];
            for &i in &order {
                let kd = self.kint(t + i);
                arefs[i as usize] = self.array_guards_raw(dst.0, kd, dtbl, false, false)?;
            }
        }
        for i in order {
            let v = match pre.get(i as usize) {
                Some(&v) => v,
                None => {
                    let ks = self.kint(f + i);
                    self.array_get(vm, src, a + 1, ks, f + i)?
                }
            };
            let ety = ty_of_value(&stbl.get_int(f + i)).ok_or_else(|| self.nyi())?;
            if two_phase {
                self.first_store.get_or_insert(self.b.ir.ins.len());
                self.astore(arefs[i as usize], v)?;
                if collectable(ety) {
                    self.ins(TOp::Tbar, Ty::I64, dst.0, v)?;
                }
                continue;
            }
            let kd = self.kint(t + i);
            self.array_set(vm, dst, dslot, kd, t + i, (v, ety))?;
        }
        self.lib_tail(idx, func_rel, top_rel, &[dst.0], true, wanted)
    }

    /// `table.insert(t, v)`: `t[#t + 1] = v` for a table without metatable.
    fn lib_tinsert(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 2 {
            return self.lib_unrecorded(idx); // the positional form shifts elements: a plain C call
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let t = self.rd(vm, a + 1)?;
        if t.1 != Ty::Tab {
            return Err(self.nyi());
        }
        let tv = vm.slot(a + 1);
        let tbl = tv.as_table().ok_or(AbortReason::Diverge)?;
        if tbl.metatable().is_some() {
            return Err(AbortReason::MetaTable);
        }
        let val = self.rd(vm, a + 2)?;
        if val.1 == Ty::Nil {
            return Err(AbortReason::Insert);
        }
        // `aux_getn`: the length of a table without `__len` (the metatable guard of the store covers `__newindex`)
        if !mutants::active("tinsert_meta_skip") {
            self.meta_guard(t.0, tbl, rn_core::meta::Tm::Len)?;
        }
        self.first_store.get_or_insert(self.b.ir.ins.len());
        let n = self.b.emit_flags(TOp::Tlen, Ty::Int, 0, t.0, NOREF, 0)?;
        let nobs = Self::lib_border(tbl);
        self.post_val = Some(Value::int(nobs));
        let one = self.kint(1);
        let key = self.ins(TOp::Add, Ty::Int, n, one)?;
        self.array_set(vm, t, a + 1, key, nobs + 1, val)?;
        self.lib_tail(idx, func_rel, top_rel, &[], false, wanted)
    }

    /// `table.remove(t [, pos])` of a table without metatable. `table.remove(t)` and `remove(t, #t)` pop the last element. K1: `remove(t, p)`
    /// with `1 <= p < #t` and at most `MAX_REMOVE` elements to shift is unrolled as `tremove` runs it: `res = t[p]`, `t[q] = t[q + 1]` for
    /// `q = p .. #t - 1`, then `t[#t] = nil`. `#t` and `p` are guarded to the values seen (the unrolled shape depends on them: `p` folds when
    /// it is a constant), every source element is read (type guards) and every destination's bounds / metatable guard is emitted BEFORE the
    /// first store (an exit between two stores would re-run the call over a half-shifted table: see `lib_tmove`). `p == #t + 1`, `p` out of
    /// range (an error), an empty table and tables with a metatable (`__index` / `__newindex` / `__len`) stay unrecorded.
    fn lib_tremove(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        const MAX_REMOVE: i64 = 16;
        if !(1..=2).contains(&nargs) {
            return Err(self.nyi());
        }
        // The two-argument form: a shape this does not record (a position that is not an integer, an error, `#t + 1`, a metatable, an empty or
        // multi-border table, a shift of more than `MAX_REMOVE` elements) is a plain C call, as `table.move` is: it stitches (or aborts `CFunc`).
        // The one-argument form keeps its old refusals.
        let mut plan: Option<(i64, i64)> = None; // (position seen, border seen)
        if nargs == 2 {
            let shape = (|| {
                let tbl = vm
                    .slot(a + 1)
                    .as_table()
                    .filter(|t| t.metatable().is_none())?;
                let p = vm.slot(a + 2).as_int()?;
                let n = Self::lib_border_exact(tbl).filter(|&n| n >= 1)?;
                (1..=n)
                    .contains(&p)
                    .then_some(())
                    .filter(|()| p == n || n - p <= MAX_REMOVE)?;
                Some((p, n))
            })();
            match shape {
                Some(sh) => plan = Some(sh),
                None => return self.lib_unrecorded(idx),
            }
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let t = self.rd(vm, a + 1)?;
        if t.1 != Ty::Tab {
            return Err(self.nyi());
        }
        let tv = vm.slot(a + 1);
        let tbl = tv.as_table().ok_or(AbortReason::Diverge)?;
        if tbl.metatable().is_some() {
            return Err(AbortReason::MetaTable);
        }
        let pos = if plan.is_some() {
            Some(self.lib_int_arg(vm, a + 2)?.0)
        } else {
            None
        };
        let pobs = plan.map(|(p, _)| p);
        let nobs = plan.map_or_else(|| Self::lib_border(tbl), |(_, n)| n);
        if nobs < 1 {
            return Err(self.nyi()); // t[0]
        }
        // shifting: `1 <= p < #t`; `p == #t` is the pop below
        let shift = pobs.is_some_and(|p| p < nobs);
        // the elements read or overwritten are copied into the model now: the lazy copy at the IR's first read would run after the VM has
        // removed them
        let lo = if shift { pobs.unwrap_or(nobs) } else { nobs };
        for k in lo..=nobs {
            if k <= i64::from(tbl.array_size()) {
                let h = self.handle(tbl);
                self.fill_elem(h, (k - 1) as usize);
            }
        }
        if !mutants::active("tinsert_meta_skip") {
            self.meta_guard(t.0, tbl, rn_core::meta::Tm::Len)?;
        }
        self.first_store.get_or_insert(self.b.ir.ins.len());
        let n = self.b.emit_flags(TOp::Tlen, Ty::Int, 0, t.0, NOREF, 0)?;
        self.post_val = Some(Value::int(nobs));
        if !shift {
            if let Some(p) = pos {
                // `pos != size` is validated by the library: recorded as the equality (`p == #t`, the pop)
                self.guard(TOp::Eq, Ty::I64, p, n, 0)?;
            }
            // `res = t[n]`, then `t[n] = nil`
            let res = self.array_get(vm, t, a + 1, n, nobs)?;
            let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
            self.array_set(vm, t, a + 1, n, nobs, (nil, Ty::Nil))?;
            return self.lib_tail(idx, func_rel, top_rel, &[res], true, wanted);
        }
        let (p, pr) = (pobs.unwrap_or(1), pos.ok_or(AbortReason::Diverge)?);
        let kn = self.kint(nobs);
        if !mutants::active("k1_trm_len_guard_skip") {
            self.guard(TOp::Eq, Ty::I64, n, kn, 0)?;
        }
        let kp = self.kint(p);
        if !mutants::active("k1_trm_pos_guard_skip") {
            self.guard(TOp::Eq, Ty::I64, pr, kp, 0)?;
        }
        // every element `t[p .. n]`, read before the first store
        let mut vals: Vec<(Ref, Ty)> = Vec::new();
        for k in p..=nobs {
            let key = self.kint(k);
            let r = self.array_get(vm, t, a + 1, key, k)?;
            let ety = ty_of_value(&tbl.get_int(k)).ok_or_else(|| self.nyi())?;
            vals.push((r, ety));
        }
        // the guards of every destination `t[p .. n]`, then the stores back to back
        let mut arefs: Vec<Ref> = Vec::new();
        for k in p..=nobs {
            let key = self.kint(k);
            arefs.push(self.array_guards_raw(t.0, key, tbl, false, false)?);
        }
        let shift_by = if mutants::active("k1_trm_shift_off") {
            2
        } else {
            1
        };
        let m = (nobs - p) as usize;
        for j in 0..m {
            let (v, ety) = vals[(j + shift_by).min(m)];
            self.first_store.get_or_insert(self.b.ir.ins.len());
            self.astore(arefs[j], v)?;
            if collectable(ety) {
                self.ins(TOp::Tbar, Ty::I64, t.0, v)?;
            }
        }
        if !mutants::active("k1_trm_last_keep") {
            let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
            self.astore(arefs[m], nil)?;
        }
        self.lib_tail(idx, func_rel, top_rel, &[vals[0].0], true, wanted)
    }

    /// `coroutine.status(co)` of a thread: returns an interned short string via `lib::CORO_STATUS`.
    fn lib_coro_status(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (co, ct) = self.rd(vm, a + 1)?;
        if ct != Ty::Thread {
            return Err(self.nyi());
        }
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let z = self.kint(0);
        let r = self.lib_op(lib::CORO_STATUS, Ty::ShrStr, co, z, None, hint)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// `tonumber(x)` / `math.tointeger(x)` of a number: the number itself (an integral float for `tointeger`).
    fn lib_num_identity(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
        f: u8,
    ) -> R<usize> {
        if nargs == 2 && f == jit_hooks::libfn::TONUMBER && self.cfg.libnum {
            let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
            let (x, st) = self.rd(vm, a + 1)?;
            let (b, bt) = self.rd(vm, a + 2)?;
            if !matches!(st, Ty::ShrStr | Ty::LngStr) || bt != Ty::Int {
                return Err(self.nyi());
            }
            let sv = vm.slot(a + 1);
            let bv = vm.slot(a + 2).as_int().ok_or_else(|| self.nyi())?;
            if !(2..=36).contains(&bv) {
                return Err(self.nyi());
            }
            let iv = sv
                .as_strref()
                .and_then(|s| rn_std::lib_base::jit_str2int_base(s.get().as_bytes(), bv as u32))
                .ok_or_else(|| self.nyi())?;
            let p = self
                .b
                .emit_flags(TOp::Lib, Ty::P64, 0, x, b, lib::TONUM_BASE)?;
            let z = self.kint(0);
            self.guard(TOp::Ne, Ty::I64, p, z, 0)?;
            self.pending_strto = Some(super::interp::Val::int(iv));
            let r = self.guard(TOp::Hload, Ty::Int, p, NOREF, 1)?;
            return self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted);
        }
        if nargs != 1 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (x, t) = self.rd(vm, a + 1)?;
        let r = match (t, f == jit_hooks::libfn::MATH_TOINTEGER) {
            // BUNDLE-A (`libnum`): `tonumber(s)` of a numeral string: `STRTO` in tonumber mode, `NE 0` leaves on a non-numeral, the `HLOAD`
            // pins the observed result type (integer or float)
            (Ty::ShrStr | Ty::LngStr, false) if self.cfg.libnum => {
                let sv = vm.slot(a + 1);
                let Some(n) = sv
                    .as_strref()
                    .and_then(|s| rn_core::number::str2num(s.get().as_bytes()))
                else {
                    if self.cfg.libcall_mask & 128 == 0 {
                        return Err(self.nyi()); // not a numeral: the result is nil, no guard expresses it
                    }
                    // BUNDLE-R (`libcall` bit 7): `tonumber(s)` of a string that is no numeral: `STRTO` in tonumber mode answers 0 (it parses, allocates
                    // nothing), `EQ 0` pins the failure (a numeral exits), the result is `nil`. MUTANT `tonum_fail_guard_skip`: no guard
                    let flags = if mutants::active("tonum_mode_ignored") {
                        0
                    } else {
                        2
                    };
                    let p = self.b.emit_flags(TOp::Strto, Ty::P64, 0, x, NOREF, flags)?;
                    let z = self.kint(0);
                    if !mutants::active("tonum_fail_guard_skip") {
                        self.guard(TOp::Eq, Ty::I64, p, z, 0)?;
                    }
                    self.pending_strto = None;
                    let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
                    return self.lib_tail(idx, func_rel, top_rel, &[nil], true, wanted);
                };
                let (mv, rt) = match n {
                    rn_core::number::Number::Int(i) => (super::interp::Val::int(i), Ty::Int),
                    rn_core::number::Number::Float(f) => (super::interp::Val::num(f), Ty::Num),
                };
                let flags = if mutants::active("tonum_mode_ignored") {
                    0
                } else {
                    2
                };
                let p = self.b.emit_flags(TOp::Strto, Ty::P64, 0, x, NOREF, flags)?;
                let z = self.kint(0);
                self.guard(TOp::Ne, Ty::I64, p, z, 0)?;
                self.pending_strto = Some(mv);
                let bit = u32::from(!mutants::active("tonum_type_guard_skip"));
                self.guard(TOp::Hload, rt, p, NOREF, bit)?
            }
            (Ty::Int, _) => x,
            (Ty::Num, false) => x,
            (Ty::Num, true) => {
                let fv = vm.slot(a + 1).as_float().unwrap_or(f64::NAN);
                if float_to_int(fv, F2I::Eq).is_none() {
                    return Err(self.nyi()); // fail (nil): no guard expresses "not integral"
                }
                self.guard(TOp::F2iExact, Ty::Int, x, NOREF, 0)?
            }
            _ => return Err(self.nyi()),
        };
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// BUNDLE-A (`libfind`): `string.find(s, p [, init [, plain]])` of two strings and an integer (or nil / absent) `init`, searched plainly: the
    /// `plain` argument is truthy (its type is guarded), or the pattern had no specials (the helper checks at run time and exits when it has
    /// some, kind `FINDS`). The helper's result is guarded against the outcome seen (found / not found); start is `r - 1`, end `start + #p - 1`.
    /// Number arguments that need a string conversion and real patterns are `Nyi`.
    fn lib_find(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if !(2..=4).contains(&nargs) {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        self.need_ext(top_rel + 3)?;
        let (s, _, _) = self.lib_str_arg(vm, a + 1)?;
        let (p, tp, plen) = self.lib_str_arg(vm, a + 2)?;
        let (init, vinit) = if nargs >= 3 {
            let (r, t) = self.rd(vm, a + 3)?;
            match t {
                Ty::Int => (r, vm.slot(a + 3).as_int().ok_or(AbortReason::Diverge)?),
                Ty::Nil => (self.kint(1), 1),
                _ => return Err(self.nyi()), // a float / string start converts
            }
        } else {
            (self.kint(1), 1)
        };
        let plain = if nargs == 4 {
            let (_, t) = self.rd(vm, a + 4)?;
            !matches!(t, Ty::Nil | Ty::False)
        } else {
            false
        };
        let sv = vm.slot(a + 1);
        let pv = vm.slot(a + 2);
        let (sb, pb) = match (sv.as_strref(), pv.as_strref()) {
            (Some(x), Some(y)) => (x.get().as_bytes(), y.get().as_bytes()),
            _ => return Err(AbortReason::Diverge),
        };
        // T8 (`libcall` bit 10): a real pattern without captures is the `FINDP` op (the matcher runs in the helper, the recorder's own run only decides the
        // outcome the guard expects); anything with a capture, a pattern error or a huge string stays the stitching call
        let pattern = !plain && !rn_std::pattern::nospecials(pb);
        let mut pfound: Option<(i64, i64)> = None;
        if pattern {
            if self.cfg.libcall_mask & 1024 == 0 || sb.len() >= 1 << 31 || pb.len() >= 1 << 31 {
                return Err(self.nyi()); // a real pattern
            }
            let m =
                rn_std::pattern::find_with(sb, pb, vinit, true, false, |ms, s1, end| match ms {
                    Some(ms) => ms
                        .captures(None)
                        .ok()
                        .filter(Vec::is_empty)
                        .map(|_| (s1 as i64 + 1, end as i64)),
                    None => Some((s1 as i64 + 1, end as i64)),
                });
            match m {
                Ok(Some(Some(se))) => pfound = Some(se),
                Ok(None) => {}
                Ok(Some(None)) if self.cfg.libcall_mask & LC_FINDN != 0 && wanted > 0 => {
                    let spans = self.find_spans(sb, pb, vinit)?;
                    return self.lib_findn(
                        vm,
                        idx,
                        a,
                        nargs,
                        wanted,
                        (func_rel, top_rel),
                        [s, p, init],
                        &spans,
                    );
                }
                _ => return Err(self.nyi()), // captures, a malformed pattern
            }
        }
        let pos = if pattern {
            pfound.map(|_| 0)
        } else {
            rn_std::pattern::find_plain_pos(sb, pb, vinit)
        };
        let mut hint = self.lib_hint(vm, a, nargs, wanted);
        // the model reads the packed result from the two result slots when the call has both
        let packed = pattern && pfound.is_some() && wanted != 1 && wanted != 0;
        if packed {
            hint |= FINDP_PACK;
        }
        let kind = if plain {
            lib::FIND
        } else if pattern {
            lib::FINDP
        } else {
            lib::FINDS
        };
        let r = self.lib_op(kind, Ty::Int, s, p, Some(init), hint)?;
        let one = self.kint(1);
        if !mutants::active("find_outcome_guard_skip") && !mutants::active("findp_outcome_skip") {
            self.guard(
                if pos.is_some() { TOp::Ne } else { TOp::Eq },
                Ty::I64,
                r,
                one,
                0,
            )?;
        }
        if pos.is_none() {
            let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
            self.def_abs(top_rel, nil);
            return self.lib_tail(idx, func_rel, top_rel, &[nil], false, wanted);
        }
        if pattern {
            // low half = start + 1, high half = end
            let mask = self.kint(0xFFFF_FFFF);
            let lo = self.ins(TOp::Band, Ty::Int, r, mask)?;
            let start = self.ins(TOp::Sub, Ty::Int, lo, one)?;
            if wanted == 1 {
                let c = self.pushed_copy(func_rel, top_rel, wanted, start);
                self.def_abs(top_rel, c);
                return self.lib_tail(idx, func_rel, top_rel, &[start], false, wanted);
            }
            let sh = self.kint(32);
            let end = self.ins(TOp::Shr, Ty::Int, r, sh)?;
            let (c0, c1) = (
                self.pushed_copy(func_rel, top_rel, wanted, start),
                self.pushed_copy(func_rel, top_rel + 1, wanted, end),
            );
            self.def_abs(top_rel, c0);
            self.def_abs(top_rel + 1, c1);
            return self.lib_tail(idx, func_rel, top_rel, &[start, end], false, wanted);
        }
        let start = self.ins(TOp::Sub, Ty::Int, r, one)?;
        // the length of the pattern (the model's value is the recorded one)
        self.post_val = Some(Value::int(plen as i64));
        let len = self.b.emit_flags(
            TOp::Tlen,
            Ty::Int,
            0,
            p,
            NOREF,
            if tp == Ty::ShrStr { 1 } else { 2 },
        )?;
        // MUTANT `find_end_off`: the end is one too large
        let two = self.kint(if mutants::active("find_end_off") {
            1
        } else {
            2
        });
        let t1 = self.ins(TOp::Sub, Ty::Int, r, two)?;
        let end = self.ins(TOp::Add, Ty::Int, t1, len)?;
        let (c0, c1) = (
            self.pushed_copy(func_rel, top_rel, wanted, start),
            self.pushed_copy(func_rel, top_rel + 1, wanted, end),
        );
        self.def_abs(top_rel, c0);
        self.def_abs(top_rel + 1, c1);
        self.lib_tail(idx, func_rel, top_rel, &[start, end], false, wanted)
    }

    /// The words `FINDN` stashes for this call now, and each string's 1-based span: the whole match, then the captures
    /// (`Nyi`: a malformed pattern, too many captures).
    fn find_spans(&mut self, sb: &[u8], pb: &[u8], init: i64) -> R<Vec<(u64, Option<(i64, i64)>)>> {
        let m = rn_std::pattern::find_with(sb, pb, init, true, false, |ms, s1, end| {
            let caps = ms?.captures(None).ok()?;
            if caps.is_empty() || caps.len() >= lib::MATCH_CAPS {
                return None;
            }
            let span = |st: i64, en: i64| (((en as u64) << 32) | (st as u64 + 1), Some((st, en)));
            let mut out = vec![span(s1 as i64 + 1, end as i64)];
            for c in &caps {
                out.push(match c {
                    rn_std::pattern::Cap::Str(sl) => {
                        let off = (sl.as_ptr() as usize).wrapping_sub(sb.as_ptr() as usize);
                        if off > sb.len() {
                            return None;
                        }
                        span(off as i64 + 1, (off + sl.len()) as i64)
                    }
                    rn_std::pattern::Cap::Pos(pos) => ((1u64 << 63) | (*pos as u64), None),
                });
            }
            Some(out)
        });
        match m {
            Ok(Some(Some(v))) => Ok(v),
            _ => Err(self.nyi()),
        }
    }

    /// `libcall` bit 17: `string.find` with captures that matched: `FINDN` guarded to the number and kinds of the captures seen,
    /// then per result used a `MATCHCAP` and, for a string capture, a `SUB`; the start and the end come from the first word.
    #[allow(clippy::too_many_arguments)]
    fn lib_findn(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        (func_rel, top_rel): (usize, usize),
        [s, p, init]: [Ref; 3],
        spans: &[(u64, Option<(i64, i64)>)],
    ) -> R<usize> {
        let positions = spans
            .iter()
            .enumerate()
            .fold(0u32, |m, (i, c)| m | u32::from(c.1.is_none()) << i);
        let code = lib::matchn_code(spans.len(), positions);
        self.pend_lit.push(code);
        let r = self.lib_op(lib::FINDN, Ty::Int, s, p, Some(init), FINDP_LIT)?;
        let kcode = self.kint(code as i64);
        if !mutants::active("findn_outcome_skip") {
            self.guard(TOp::Eq, Ty::I64, r, kcode, 0)?;
        }
        // the results used: start, end, then the captures
        let used = (spans.len() + 1).min(wanted as usize);
        let caps = used.saturating_sub(2);
        // every capture is taken from the stash before the first string is made
        let mut words = Vec::with_capacity(caps + 1);
        for (i, c) in spans.iter().enumerate().take(caps + 1) {
            self.pend_lit.push(c.0);
            let ki = self.kint(i as i64);
            words.push(self.lib_op(lib::MATCHCAP, Ty::Int, r, ki, None, FINDP_LIT)?);
        }
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let mut res = Vec::with_capacity(used);
        let mask = self.kint(0xFFFF_FFFF);
        let one = self.kint(1);
        let lo = self.ins(TOp::Band, Ty::Int, words[0], mask)?;
        res.push(self.ins(TOp::Sub, Ty::Int, lo, one)?);
        if used > 1 {
            let sh = self.kint(32);
            res.push(self.ins(TOp::Shr, Ty::Int, words[0], sh)?);
        }
        for (i, (c, w)) in spans.iter().zip(words).enumerate().skip(1) {
            res.push(match c.1 {
                None => {
                    let mask = self.kint(0x7FFF_FFFF);
                    self.ins(TOp::Band, Ty::Int, w, mask)?
                }
                Some((st, en)) => self.capture_sub(s, w, (st, en), hint + i + 1)?,
            });
        }
        self.lib_tail(idx, func_rel, top_rel, &res, false, wanted)
    }

    /// The string of the capture word `w` (a `MATCHCAP` result) with the 1-based span `(st, en)` now.
    fn capture_sub(&mut self, s: Ref, w: Ref, (st, en): (i64, i64), hint: usize) -> R<Ref> {
        let mask = self.kint(0xFFFF_FFFF);
        let lo = self.ins(TOp::Band, Ty::Int, w, mask)?;
        let one = self.kint(1);
        let start = self.ins(TOp::Sub, Ty::Int, lo, one)?;
        let sh = self.kint(32);
        let end = self.ins(TOp::Shr, Ty::Int, w, sh)?;
        let rty = if (en - st + 1).max(0) as usize > rn_core::string::MAX_SHORT_LEN {
            Ty::LngStr
        } else {
            Ty::ShrStr
        };
        self.lib_op(lib::SUB, rty, s, start, Some(end), hint)
    }

    /// T8 (`libcall` bit 11): `string.match(s, p [, init])` of two strings and an integer (or nil / absent) `init`, with a pattern that has no capture or exactly one
    /// string capture: `FINDM` (the span of the result: the capture, or the whole match) guarded against the outcome seen, then `SUB(s, start, end)` makes the result string.
    /// Several captures, a position capture and a pattern error stay the stitching call (the recorder's own run of the matcher decides; the helper answers 0 for them at run time).
    fn lib_match(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if !(2..=3).contains(&nargs) {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        self.need_ext(top_rel + 3)?;
        let (s, _, _) = self.lib_str_arg(vm, a + 1)?;
        let (p, _, _) = self.lib_str_arg(vm, a + 2)?;
        let (init, vinit) = if nargs >= 3 {
            let (r, t) = self.rd(vm, a + 3)?;
            match t {
                Ty::Int => (r, vm.slot(a + 3).as_int().ok_or(AbortReason::Diverge)?),
                Ty::Nil => (self.kint(1), 1),
                _ => return Err(self.nyi()),
            }
        } else {
            (self.kint(1), 1)
        };
        let (sv, pv) = (vm.slot(a + 1), vm.slot(a + 2));
        let (sb, pb) = match (sv.as_strref(), pv.as_strref()) {
            (Some(x), Some(y)) => (x.get().as_bytes(), y.get().as_bytes()),
            _ => return Err(AbortReason::Diverge),
        };
        if sb.len() >= 1 << 31 || pb.len() >= 1 << 31 {
            return Err(self.nyi());
        }
        enum MatchCap {
            Str(i64, i64),
            Pos(i64),
            Many(Vec<MatchCap>),
        }
        let many = self.cfg.libcall_mask & LC_MATCHN != 0 && wanted >= 0;
        let m = rn_std::pattern::find_with(sb, pb, vinit, false, false, |ms, s1, end| {
            let caps = ms?.captures(Some((s1, end))).ok()?;
            let one = |c: &rn_std::pattern::Cap<'_>| match c {
                rn_std::pattern::Cap::Str(sl) => {
                    let off = (sl.as_ptr() as usize).wrapping_sub(sb.as_ptr() as usize);
                    (off <= sb.len())
                        .then(|| MatchCap::Str(off as i64 + 1, (off + sl.len()) as i64))
                }
                rn_std::pattern::Cap::Pos(pos) => Some(MatchCap::Pos(*pos)),
            };
            match caps.as_slice() {
                [c] => one(c),
                cs if many && (2..=lib::MATCH_CAPS).contains(&cs.len()) => cs
                    .iter()
                    .map(one)
                    .collect::<Option<Vec<_>>>()
                    .map(MatchCap::Many),
                _ => None,
            }
        });
        let found = match m {
            Ok(Some(Some(c))) => Some(c),
            Ok(None) => None,
            _ => return Err(self.nyi()), // several captures or a malformed pattern
        };
        let found = match found {
            Some(MatchCap::Many(caps)) => {
                let spans: Vec<(u64, Option<(i64, i64)>)> = caps
                    .iter()
                    .map(|c| match c {
                        MatchCap::Str(st, en) => {
                            (((*en as u64) << 32) | (*st as u64 + 1), Some((*st, *en)))
                        }
                        MatchCap::Pos(pos) => ((1u64 << 63) | (*pos as u64), None),
                        MatchCap::Many(_) => (0, None),
                    })
                    .collect();
                return self.lib_matchn(
                    vm,
                    idx,
                    a,
                    nargs,
                    wanted,
                    (func_rel, top_rel),
                    [s, p, init],
                    &spans,
                );
            }
            f => f,
        };
        // the model's value of the helper result (the VM slot holds the matched string or position, not the packed word)
        let lit = match &found {
            None => 1,
            Some(MatchCap::Str(st, en)) => ((*en as u64) << 32) | (*st as u64 + 1),
            Some(MatchCap::Pos(pos)) => (1u64 << 63) | (*pos as u64),
            Some(MatchCap::Many(_)) => return Err(AbortReason::Diverge),
        };
        self.pend_lit.push(lit);
        let r = self.lib_op(lib::FINDM, Ty::Int, s, p, Some(init), FINDP_LIT)?;
        let one = self.kint(1);
        match found {
            Some(MatchCap::Many(_)) => Err(AbortReason::Diverge),
            None => {
                if !mutants::active("findm_outcome_skip") {
                    self.guard(TOp::Eq, Ty::I64, r, one, 0)?;
                }
                let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
                self.def_abs(top_rel, nil);
                self.lib_tail(idx, func_rel, top_rel, &[nil], false, wanted)
            }
            Some(MatchCap::Pos(_)) => {
                let zero = self.kint(0);
                if !mutants::active("findm_outcome_skip") {
                    self.guard(TOp::Lt, Ty::I64, r, zero, 0)?;
                }
                let mask = self.kint(0x7FFF_FFFF);
                let res = self.ins(TOp::Band, Ty::Int, r, mask)?;
                self.lib_tail(idx, func_rel, top_rel, &[res], true, wanted)
            }
            Some(MatchCap::Str(st, en)) => {
                if !mutants::active("findm_outcome_skip") {
                    self.guard(TOp::Gt, Ty::I64, r, one, 0)?;
                }
                let mask = self.kint(0xFFFF_FFFF);
                let lo = self.ins(TOp::Band, Ty::Int, r, mask)?;
                let start = self.ins(TOp::Sub, Ty::Int, lo, one)?;
                let sh = self.kint(32);
                let end = self.ins(TOp::Shr, Ty::Int, r, sh)?;
                let rl = (en - st + 1).max(0) as usize;
                let rty = if rl > rn_core::string::MAX_SHORT_LEN {
                    Ty::LngStr
                } else {
                    Ty::ShrStr
                };
                let hint = self.lib_hint(vm, a, nargs, wanted);
                let res = self.lib_op(lib::SUB, rty, s, start, Some(end), hint)?;
                self.lib_tail(idx, func_rel, top_rel, &[res], true, wanted)
            }
        }
    }

    /// `libcall` bit 15: `string.gsub(s, p, repl)` of three strings whose first result only is used: one `LIB` op of kind `GSUB`.
    /// A function or table replacement (it calls back into Lua), a fourth argument, the count and whatever the helper does not do
    /// (an error, a large result) stay the stitching C call.
    fn lib_gsub(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 3 || wanted != 1 {
            return self.lib_unrecorded(idx);
        }
        let (sv, pv, rv) = (vm.slot(a + 1), vm.slot(a + 2), vm.slot(a + 3));
        let (Some(s), Some(p), Some(repl)) = (sv.as_strref(), pv.as_strref(), rv.as_strref())
        else {
            return self.lib_unrecorded(idx);
        };
        let (s, p, repl) = (s.get(), p.get(), repl.get());
        let mut out = Vec::new();
        let len = match rn_std::lib_string::jit_gsub(
            s.as_bytes(),
            p.as_bytes(),
            repl.as_bytes(),
            s.len() as i64 + 1,
            &mut out,
        ) {
            Some(false) => s.len(),
            Some(true) if out.len() <= lib::REP_MAX => out.len(),
            _ => return self.lib_unrecorded(idx),
        };
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        self.need_ext(top_rel + 3)?;
        let (s, _, _) = self.lib_str_arg(vm, a + 1)?;
        let (p, _, _) = self.lib_str_arg(vm, a + 2)?;
        let (repl, _, _) = self.lib_str_arg(vm, a + 3)?;
        let rty = if len > rn_core::string::MAX_SHORT_LEN {
            Ty::LngStr
        } else {
            Ty::ShrStr
        };
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let r = self.lib_op(lib::GSUB, rty, s, p, Some(repl), hint)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// The rest of [`Rec::lib_match`] for two or more captures (`libcall` bit 16): `MATCHN` guarded to the number and kinds of the
    /// captures seen, then per result used a `MATCHCAP` and, for a string capture, a `SUB`. `spans`: per capture the value
    /// `MATCHCAP` answers now and, for a string capture, its 1-based span.
    #[allow(clippy::too_many_arguments)]
    fn lib_matchn(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        (func_rel, top_rel): (usize, usize),
        [s, p, init]: [Ref; 3],
        spans: &[(u64, Option<(i64, i64)>)],
    ) -> R<usize> {
        let positions = spans
            .iter()
            .enumerate()
            .fold(0u32, |m, (i, c)| m | u32::from(c.1.is_none()) << i);
        let code = lib::matchn_code(spans.len(), positions);
        self.pend_lit.push(code);
        let r = self.lib_op(lib::MATCHN, Ty::Int, s, p, Some(init), FINDP_LIT)?;
        let kcode = self.kint(code as i64);
        if !mutants::active("matchn_outcome_skip") {
            self.guard(TOp::Eq, Ty::I64, r, kcode, 0)?;
        }
        let used = spans.len().min(wanted as usize);
        // every capture is taken from the stash before the first string is made
        let mut words = Vec::with_capacity(used);
        for (i, c) in spans.iter().enumerate().take(used) {
            self.pend_lit.push(c.0);
            let ki = self.kint(i as i64);
            words.push(self.lib_op(lib::MATCHCAP, Ty::Int, r, ki, None, FINDP_LIT)?);
        }
        let hint = self.lib_hint(vm, a, nargs, wanted);
        let mut res = Vec::with_capacity(used);
        for (i, (c, w)) in spans.iter().zip(words).enumerate() {
            res.push(match c.1 {
                None => {
                    let mask = self.kint(0x7FFF_FFFF);
                    self.ins(TOp::Band, Ty::Int, w, mask)?
                }
                Some((st, en)) => self.capture_sub(s, w, (st, en), hint + i)?,
            });
        }
        self.lib_tail(idx, func_rel, top_rel, &res, false, wanted)
    }

    /// BUNDLE-A (`libnext`): the plain call `next(t [, k])` (1 or 2 arguments, a table, a control value the helper can pass or nil): the
    /// `TNEXT` path of the generic `for` (docs/JIT_TRACE_REF.md "BUNDLE-A"). The snapshot is the call's: a failed guard (the key is gone,
    /// another type, the traversal ended / did not end) re-runs the call in the interpreter, which raises its own errors. The helper updates
    /// `heap.next_hint` exactly like `base_next`. Results: key, value (two values), or the single `nil` of the end.
    fn next_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs == 0 || nargs > 2 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        self.need_ext(top_rel + 3)?;
        let st = self.rd(vm, a + 1)?;
        if st.1 != Ty::Tab {
            return Err(self.nyi()); // `next` raises
        }
        let nil_k = self.b.ir.konst(KVal::Pri(Ty::Nil));
        let (cv, ct) = if nargs == 2 {
            (vm.slot(a + 2), self.rd(vm, a + 2)?)
        } else {
            (Value::NIL, (nil_k, Ty::Nil))
        };
        let supported = |t: Ty| {
            matches!(
                t,
                Ty::Int
                    | Ty::Num
                    | Ty::ShrStr
                    | Ty::LngStr
                    | Ty::Tab
                    | Ty::True
                    | Ty::False
                    | Ty::Nil
            )
        };
        if !supported(ct.1) {
            return Err(self.nyi());
        }
        let tbl = vm.slot(a + 1).as_table().ok_or(AbortReason::Diverge)?;
        let (k, v) = match tbl.next(&cv) {
            Ok(Some(kv)) => kv,
            Ok(None) => (Value::NIL, Value::NIL),
            Err(_) => return Err(AbortReason::Error), // "invalid key to 'next'": the interpreter raises
        };
        let ended = k.is_nil();
        let (tk, tv) = match (ty_of_value(&k), ty_of_value(&v)) {
            (Some(tk), Some(tv)) if (supported(tk) || ended) && (supported(tv) || ended) => {
                (tk, tv)
            }
            _ => return Err(self.nyi()),
        };
        self.touch(&k)?;
        self.touch(&v)?;
        let mv = if self.light {
            (Val::NIL, Val::NIL)
        } else {
            (self.val_of(&k), self.val_of(&v))
        };
        let z = self.kint(0);
        // MUTANT `next_ctl_nil`: the traversal always restarts (the control is passed as nil)
        let ctl = if mutants::active("next_ctl_nil") {
            nil_k
        } else {
            ct.0
        };
        let p = self.ins(TOp::Tnext, Ty::P64, st.0, ctl)?;
        if !mutants::active("tnext_ne_guard_skip") {
            self.guard(TOp::Ne, Ty::I64, p, z, 0)?;
        }
        self.pending_next = Some(mv);
        let kbits = if mutants::active("tnext_key_type_skip") {
            0
        } else {
            1
        };
        let kr = self.guard(TOp::Hload, tk, p, NOREF, kbits | 2)?;
        if ended {
            let c = self.pushed_copy(func_rel, top_rel, wanted, kr);
            self.def_abs(top_rel, c);
            return self.lib_tail(idx, func_rel, top_rel, &[kr], false, wanted);
        }
        let vr = self.guard(TOp::Hload, tv, p, NOREF, 1)?;
        let (c0, c1) = (
            self.pushed_copy(func_rel, top_rel, wanted, kr),
            self.pushed_copy(func_rel, top_rel + 1, wanted, vr),
        );
        self.def_abs(top_rel, c0);
        self.def_abs(top_rel + 1, c1);
        self.lib_tail(idx, func_rel, top_rel, &[kr, vr], false, wanted)
    }

    /// `math.fmod(x, y)`: floats via C `fmod`, mixed int/float via float conversion + `fmod`,
    /// and integers (with positive divisor) via guarded `TOp::Mod` (truncated remainder matches
    /// floored modulo when `x >= 0`, and `-((-x) % y)` when `x < 0 && x != i64::MIN`).
    fn lib_fmod(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if nargs != 2 {
            return Err(self.nyi());
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (x, tx) = self.rd(vm, a + 1)?;
        let (y, ty) = self.rd(vm, a + 2)?;
        if tx == Ty::Int && ty == Ty::Int {
            let (Some(vx), Some(vy)) = (vm.slot(a + 1).as_int(), vm.slot(a + 2).as_int()) else {
                return Err(AbortReason::Diverge);
            };
            if vy <= 0 {
                return Err(self.nyi());
            }
            let z = self.kint(0);
            self.guard(TOp::Gt, Ty::I64, y, z, 0)?;
            let r = if vx >= 0 {
                self.guard(TOp::Ge, Ty::I64, x, z, 0)?;
                self.guard(TOp::Mod, Ty::Int, x, y, 0)?
            } else if vx != i64::MIN {
                let min_k = self.kint(i64::MIN);
                self.guard(TOp::Lt, Ty::I64, x, z, 0)?;
                self.guard(TOp::Ne, Ty::I64, x, min_k, 0)?;
                let nx = self.ins(TOp::Neg, Ty::Int, x, NOREF)?;
                let m = self.guard(TOp::Mod, Ty::Int, nx, y, 0)?;
                self.ins(TOp::Neg, Ty::Int, m, NOREF)?
            } else {
                return Err(self.nyi());
            };
            return self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted);
        }
        if !matches!(tx, Ty::Int | Ty::Num) || !matches!(ty, Ty::Int | Ty::Num) {
            return Err(self.nyi());
        }
        let fx = if tx == Ty::Int {
            self.ins(TOp::ConvNumInt, Ty::Num, x, NOREF)?
        } else {
            x
        };
        let fy = if ty == Ty::Int {
            self.ins(TOp::ConvNumInt, Ty::Num, y, NOREF)?
        } else {
            y
        };
        let r = self
            .b
            .emit(TOp::Calln, Ty::Num, fx, fy, interp::CALLN_CFMOD)?;
        self.lib_tail(idx, func_rel, top_rel, &[r], true, wanted)
    }

    /// `io.write(s)` with one string argument and `wanted == 0`: writes directly to the default
    /// output stream; returns 0 (guard exits to interpreter) if default output is closed or fails.
    fn lib_iowrite(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        addr: usize,
    ) -> R<usize> {
        if self.fused_iowrite.take() == Some((self.cur_depth, idx, a)) {
            let base = self.frames[self.cur_depth].base_off;
            let func_rel = base + a;
            let top_rel = func_rel + 1 + nargs;
            return self.lib_tail(idx, func_rel, top_rel, &[], false, wanted);
        }
        let (func_rel, top_rel) = self.lib_head(vm, a, nargs, addr)?;
        let (s, ts) = self.rd(vm, a + 1)?;
        if !matches!(ts, Ty::ShrStr | Ty::LngStr) {
            return Err(self.nyi());
        }
        let z = self.kint(0);
        self.lib_op(lib::IOWRITE, Ty::Int, s, z, None, usize::MAX)?;
        self.lib_tail(idx, func_rel, top_rel, &[], false, wanted)
    }
}

// ---- N3: metamethods that are Lua closures, run in place by the interpreter (`mm_frame`), recorded as inlined frames ----------------

impl Rec {
    /// Does the `MMBIN*` behind the arithmetic instruction at `idx` have a table operand? (Then the interpreter, finding no number
    /// arithmetic to do, falls through to it and calls the table's metamethod.)
    fn mm_pair_has_table(vm: &Vm<'_>, idx: usize) -> bool {
        let Some(&w) = vm.code.get(idx + 1) else {
            return false;
        };
        let m = Instruction(w);
        match m.opcode() {
            Some(OpCode::Mmbin) => {
                vm.slot(m.a() as usize).is_table() || vm.slot(m.b() as usize).is_table()
            }
            Some(OpCode::Mmbini | OpCode::Mmbink) => vm.slot(m.a() as usize).is_table(),
            _ => false,
        }
    }

    /// The guards of the metamethod `ev` provided by the table operand `o` (the operand `get_tm_by_obj` finds it in): its
    /// metatable is not nil, the metatable's node for the event name is the recorded one (`HREFK`), holds a Lua closure (`HLOAD`
    /// typecheck) of the recorded prototype (`EQREF`). Returns the closure and its ref. A metamethod that is not a Lua closure is
    /// called by the interpreter through `ccall` (no frame to inline): `Metamethod`.
    fn mm_provider(
        &mut self,
        vm: &Vm<'_>,
        o: MmOpd,
        ev: Tm,
    ) -> R<(rn_core::value::Gc<LClosure>, Ref)> {
        if o.t != Ty::Tab {
            return Err(AbortReason::Metamethod);
        }
        let tbl = o.v.as_table().ok_or(AbortReason::Diverge)?;
        let m = tbl.metatable().ok_or(AbortReason::Metamethod)?;
        let name = vm.st.g().heap.tm_name(ev);
        let ix = m.short_str_node(name).ok_or(AbortReason::Metamethod)?;
        if ix >= 1 << 15 {
            return Err(AbortReason::TableHash);
        }
        let tmv = m.node_value(ix);
        let cl = tmv.as_lclosure().ok_or(AbortReason::Metamethod)?;
        let mr = self.fload(o.r, Field::Metatable, Ty::P64)?;
        let z = self.kint(0);
        if !mutants::active("mm_mt_null_skip") {
            self.guard(TOp::Ne, Ty::I64, mr, z, 0)?;
        }
        self.touch(&Value::table(m))?;
        self.touch(&tmv)?;
        let kname = self.b.ir.konst(KVal::Ptr(
            payload_bits(&Value::string(name), Ty::ShrStr),
            PtrKind::Raw,
        ));
        let hr = self.hash_ref(mr, m, kname, ix)?;
        let bit = u32::from(!mutants::active("mm_tm_typecheck_skip"));
        let cref = self.guard(TOp::Hload, Ty::Lcf, hr, NOREF, bit)?;
        let p = cl.proto();
        let key = &*p as *const Proto as usize;
        let kp = self.b.ir.konst(KVal::Ptr(key as u64, PtrKind::Proto));
        if !mutants::active("mm_callee_guard_skip") {
            self.guard(TOp::Eqref, Ty::I64, cref, kp, 0)?;
        }
        Ok((cl, cref))
    }

    /// The proof that operand `o` provides no metamethod `ev` (`get_tm_by_obj` finds nil, the interpreter goes on to the next
    /// operand): a number whose type has no metatable (assignments to a type metatable flush the traces, `type_mt_changed`), a
    /// table without a metatable or whose metatable has no such key (an `HMISS` walk, or a nil-valued node).
    fn mm_absent(&mut self, vm: &Vm<'_>, o: MmOpd, ev: Tm) -> R<()> {
        match o.t {
            Ty::Int | Ty::Num => {
                if vm
                    .st
                    .type_metatable(rn_core::value::LuaType::Number)
                    .is_some()
                    && !mutants::active("mm_num_mt_skip")
                {
                    return Err(AbortReason::Metamethod);
                }
                Ok(())
            }
            Ty::Tab => {
                let tbl = o.v.as_table().ok_or(AbortReason::Diverge)?;
                let mr = self.fload(o.r, Field::Metatable, Ty::P64)?;
                let z = self.kint(0);
                let Some(m) = tbl.metatable() else {
                    if !mutants::active("mm_absent_skip") {
                        self.guard(TOp::Eq, Ty::I64, mr, z, 0)?;
                    }
                    return Ok(());
                };
                if !mutants::active("mm_absent_skip") {
                    self.guard(TOp::Ne, Ty::I64, mr, z, 0)?;
                }
                let name = vm.st.g().heap.tm_name(ev);
                let kname = self.b.ir.konst(KVal::Ptr(
                    payload_bits(&Value::string(name), Ty::ShrStr),
                    PtrKind::Raw,
                ));
                match m.short_str_node(name) {
                    Some(ix) => {
                        if !m.node_value(ix).is_nil() || ix >= 1 << 15 {
                            return Err(AbortReason::Diverge);
                        }
                        if !mutants::active("mm_absent_skip") {
                            let hr = self.hash_ref(mr, m, kname, ix)?;
                            self.guard(TOp::Hload, Ty::Nil, hr, NOREF, 1)?;
                        }
                    }
                    None => {
                        if !mutants::active("mm_absent_skip") {
                            self.hash_absent(mr, m, (kname, name))?;
                        }
                    }
                }
                Ok(())
            }
            _ => Err(AbortReason::Metamethod),
        }
    }

    /// `mm_bin`: the event `ev` of the first operand, else of the second (`get_tm_by_obj` order). Guards the provider
    /// ([`Rec::mm_provider`]) and, when it is the second operand, the absence in the first ([`Rec::mm_absent`]).
    fn mm_binary(
        &mut self,
        vm: &Vm<'_>,
        ev: Tm,
        o1: MmOpd,
        o2: MmOpd,
    ) -> R<(rn_core::value::Gc<LClosure>, Ref)> {
        if !vm.st.get_tm_by_obj(&o1.v, ev).is_nil() {
            return self.mm_provider(vm, o1, ev);
        }
        if vm.st.get_tm_by_obj(&o2.v, ev).is_nil() {
            return Err(AbortReason::Metamethod); // an error
        }
        self.mm_absent(vm, o1, ev)?;
        self.mm_provider(vm, o2, ev)
    }

    /// The C-stack depth the in-place metamethod frames add to the interpreter's `nCcalls` must stay in reach of the limit (the
    /// interpreter falls back to `ccall`, which raises "C stack overflow", beyond it): the same helper guard as an inlined `pcall`.
    fn mm_ccalls(&mut self) -> R<()> {
        if mutants::active("mm_ccalls_skip") {
            return Ok(());
        }
        let n = 1 + self
            .frames
            .iter()
            .filter(|f| f.mm.is_some() || f.pc_shift != 0)
            .count();
        // N3b: `nCcalls` is the same at every point of the trace that is not inside a deeper in-place frame, and a check for `n`
        // levels implies the checks for fewer: one helper call per depth is enough
        if n as u32 <= self.ccalls_done {
            return Ok(());
        }
        self.ccalls_done = self.ccalls_done.max(n as u32);
        let k = self.kint(n as i64);
        self.lib_op(lib::CCALLS, Ty::Int, k, k, None, usize::MAX)?;
        Ok(())
    }

    /// An arithmetic instruction (at `idx`) with a table operand: the guards of the metamethod call are emitted now (their
    /// snapshots are the state before the arithmetic instruction, which tier 1 can land on), the frame is pushed by the `MMBIN*`
    /// step the interpreter executes next ([`Rec::mm_bridge`]).
    fn mm_arith(&mut self, vm: &Vm<'_>, idx: usize) -> R<usize> {
        let prev = Instruction(vm.code[idx]);
        let m = Instruction(*vm.code.get(idx + 1).ok_or(AbortReason::Diverge)?);
        let ev = Tm::from_u8(m.c() as u8);
        let reg = |s: &mut Rec, n: usize| -> R<MmOpd> {
            let (r, t) = s.rd(vm, n)?;
            Ok(MmOpd {
                r,
                t,
                v: vm.slot(n),
            })
        };
        let (o1, o2) = match m.opcode() {
            Some(OpCode::Mmbin) => (reg(self, m.a() as usize)?, reg(self, m.b() as usize)?),
            Some(OpCode::Mmbini) => {
                let x = reg(self, m.a() as usize)?;
                let (r, t, v) = self.imm(i64::from(m.sb()));
                let k = MmOpd { r, t, v };
                if m.k() != 0 {
                    (k, x)
                } else {
                    (x, k)
                }
            }
            Some(OpCode::Mmbink) => {
                let x = reg(self, m.a() as usize)?;
                let (r, t, v) = self.kconst(vm, m.b() as usize)?;
                let k = MmOpd { r, t, v };
                if m.k() != 0 {
                    (k, x)
                } else {
                    (x, k)
                }
            }
            _ => return Err(self.nyi()),
        };
        self.mm_ccalls()?;
        let (cl, cref) = self.mm_binary(vm, ev, o1, o2)?;
        self.mm_bridge = Some(MmCall {
            cl,
            cref,
            args: [o1.r, o2.r, NOREF],
            nargs: 2,
            fin: MmFin::Reg(prev.a() as u16),
        });
        Ok(idx + 1)
    }

    /// `UNM` / `BNOT` / `LEN` of a table: the metamethod gets the operand twice (`mm_bin(.., rb, rb, ev)`); its first result goes to `R[a]`.
    fn mm_unary(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        ev: Tm,
        x: Ref,
        a: usize,
        b: usize,
    ) -> R<usize> {
        let o = MmOpd {
            r: x,
            t: Ty::Tab,
            v: vm.slot(b),
        };
        self.mm_ccalls()?;
        let (cl, cref) = self.mm_binary(vm, ev, o, o)?;
        let func_local = self.frames[self.cur_depth].nslots;
        let c = MmCall {
            cl,
            cref,
            args: [x, x, NOREF],
            nargs: 2,
            fin: MmFin::Reg(a as u16),
        };
        self.mm_push(vm, idx, func_local, c, 1)
    }

    /// `CONCAT` of two operands, one of them a table (`luaV_concat` -> `luaT_tryconcatTM`; the interpreter runs the metamethod in
    /// place at `R[a + 2]` and `finish_op` stores the result in `R[a]`).
    fn mm_concat(&mut self, vm: &Vm<'_>, idx: usize, a: usize) -> R<usize> {
        let (r1, t1) = self.rd(vm, a)?;
        let (r2, t2) = self.rd(vm, a + 1)?;
        let o1 = MmOpd {
            r: r1,
            t: t1,
            v: vm.slot(a),
        };
        let o2 = MmOpd {
            r: r2,
            t: t2,
            v: vm.slot(a + 1),
        };
        self.mm_ccalls()?;
        let (cl, cref) = self.mm_binary(vm, Tm::Concat, o1, o2)?;
        let c = MmCall {
            cl,
            cref,
            args: [r1, r2, NOREF],
            nargs: 2,
            fin: MmFin::Reg(a as u16),
        };
        self.mm_push(vm, idx, a + 2, c, 1)
    }

    /// Pushes the frame of the metamethod `c.cl` as `mm_frame` + `pre_call_lua_fast` build it: the function slot `func_local`
    /// registers above the caller's base holds the closure, the arguments follow, missing parameters are nil. The caller resumes
    /// at `call_pc + 1`; the result goes where `c.fin` says (see [`Rec::ret_from`]).
    fn mm_push(
        &mut self,
        vm: &Vm<'_>,
        call_pc: usize,
        func_local: usize,
        c: MmCall,
        wanted: i32,
    ) -> R<usize> {
        let p = c.cl.proto();
        if p.is_vararg() {
            return Err(AbortReason::Vararg);
        }
        let key = &*p as *const Proto as usize;
        let d = self.cur_depth;
        let uses = self.frames.iter().filter(|f| f.proto == key).count();
        // BUNDLE-N: the same prototype on the frame stack again (middleclass's `__index` function of a subclass calls `super.static[k]`,
        // the parent's closure of the same prototype) is unrolled up to the recursion limit like a `CALL` (the closures may differ: the
        // callee guard compares the prototype, its upvalues are read through the closure ref)
        if uses > 0
            && (self.cfg.idxdeep & 4 == 0
                || self.cfg.unroll == 0
                || uses >= (self.cfg.unroll as usize).max(3))
        {
            return Err(AbortReason::Recursion);
        }
        let max_depth = if self.cfg.max_depth == 0 {
            MAX_DEPTH
        } else {
            (self.cfg.max_depth as usize).min(super::exit::MAX_FRAMES)
        };
        if d >= max_depth && !self.leaf_extra(d, max_depth, &p, 2) {
            return Err(AbortReason::Depth);
        }
        let func_rel = self.frames[d].base_off + func_local;
        let base_rel = func_rel + 1;
        let top_rel = base_rel + c.nargs;
        let nslots = usize::from(p.maxstacksize);
        self.need_ext(base_rel + nslots.max(c.nargs))?;
        let low = self.low_for(&p)?;
        if !self.deps.iter().any(|k| k.0 == key) {
            self.deps.push(ProtoKey(key));
            self.want_dep.push(p.clone());
        }
        let nil = self.b.ir.konst(KVal::Pri(Ty::Nil));
        if self.cfg.mm && self.pcall.is_none() && !self.sm.journal_on() {
            // (the slot map was replaced since the step began, which only a `RETURN` / `TAILCALL` step does, and those call no metamethod)
            return self.diverge(|| "mm_push: no slot-map journal of this step".to_string());
        }
        // N3b: the state before the triggering instruction, for the allocation guards of the body
        let ectx = (self.cfg.mm && self.pcall.is_none()).then(|| {
            std::rc::Rc::new(EntryCtx {
                sm: {
                    let m = self.sm.at_start();
                    debug_assert!(
                        m.same_state(&self.st_sm),
                        "slot-map journal differs from the copy"
                    );
                    m
                },
                frames: self.frame_recs(),
                top: self.st_top,
                pc: self.st_pc,
                step: self.st_step,
                low: self.st_low,
                ins_at: self.b.ir.ins.len(),
            })
        });
        self.def_abs(func_rel, c.cref);
        for (j, &r) in c.args[..c.nargs].iter().enumerate() {
            self.def_abs(base_rel + j, r);
        }
        for j in c.nargs..usize::from(p.numparams) {
            self.def_abs(base_rel + j, nil);
        }
        self.room = self.room.max((top_rel + nslots) as u32);
        self.max_ci = self.max_ci.max((self.ci_depth(d) + 1) as u8);
        self.frames.push(RecFrame {
            ci: 0,
            func_abs: vm.base + func_local,
            proto: key,
            closure: c.cl.as_ptr() as usize,
            base_off: base_rel,
            nslots,
            call_pc: call_pc as u32,
            nresults: wanted as i16,
            low,
            cref: c.cref,
            tail: false,
            vpending: None,
            vdelta: 0,
            nextra: 0,
            pc_shift: 0,
            pc_wanted: 0,
            mm: Some(c.fin),
            ectx,
            tfor: None,
            unr: false,
        });
        self.next_depth = d + 1;
        Ok(0)
    }
}

impl Rec {
    /// `EQ` of two tables (N3; the plain path refuses table equality): raw equality is a pointer guard; two different tables call
    /// the `__eq` of the first operand's metatable, else of the second's (`mm_eq`), converted to a condition; without one the answer is
    /// false and both tables are proven to have none.
    fn mm_eq(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        i: Instruction,
        x: (Ref, Ty),
        y: (Ref, Ty),
    ) -> R<usize> {
        let (a, b) = (i.a() as usize, i.b() as usize);
        let (vx, vy) = (vm.slot(a), vm.slot(b));
        let (tx, ty) = (
            vx.as_table().ok_or(AbortReason::Diverge)?,
            vy.as_table().ok_or(AbortReason::Diverge)?,
        );
        if tx.as_ptr() == ty.as_ptr() {
            if !mutants::active("mm_eq_raw_skip") {
                self.guard(TOp::Eq, Ty::I64, x.0, y.0, 0)?;
            }
            return self.cond_next(vm, idx, i, true);
        }
        if !mutants::active("mm_eq_raw_skip") {
            self.guard(TOp::Ne, Ty::I64, x.0, y.0, 0)?;
        }
        let (o1, o2) = (
            MmOpd {
                r: x.0,
                t: x.1,
                v: vx,
            },
            MmOpd {
                r: y.0,
                t: y.1,
                v: vy,
            },
        );
        if vm.st.get_tm_by_obj(&vx, Tm::Eq).is_nil() && vm.st.get_tm_by_obj(&vy, Tm::Eq).is_nil() {
            if !mutants::active("mm_eq_absent_skip") {
                self.mm_absent(vm, o1, Tm::Eq)?;
                self.mm_absent(vm, o2, Tm::Eq)?;
            }
            return self.cond_next(vm, idx, i, false);
        }
        self.mm_order(vm, idx, i, Tm::Eq, o1, o2)
    }

    /// A comparison (`EQ`, `LT`, `LE`, `LTI` ...) that calls a metamethod with the operands `o1`, `o2` (in the order `mm_bin` gets
    /// them); its result decides the condition ([`MmFin::Cond`]).
    fn mm_order(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        i: Instruction,
        ev: Tm,
        o1: MmOpd,
        o2: MmOpd,
    ) -> R<usize> {
        self.mm_ccalls()?;
        let (cl, cref) = self.mm_binary(vm, ev, o1, o2)?;
        let func_local = self.frames[self.cur_depth].nslots;
        let c = MmCall {
            cl,
            cref,
            args: [o1.r, o2.r, NOREF],
            nargs: 2,
            fin: MmFin::Cond(i.k() != 0),
        };
        self.mm_push(vm, idx, func_local, c, 1)
    }
}

impl Rec {
    /// The guards of the closure `cl` stored under `ev` in the metatable `m` of the table `tr` (node `ix`): `mt != 0`, `HREFK`, the
    /// typechecked `HLOAD` of a Lua closure, the `EQREF` of its prototype. Returns the closure's ref.
    fn mm_field_closure(
        &mut self,
        vm: &Vm<'_>,
        tr: Ref,
        m: TableRef,
        ix: usize,
        ev: Tm,
        cl: rn_core::value::Gc<LClosure>,
    ) -> R<Ref> {
        if ix >= 1 << 15 {
            return Err(AbortReason::TableHash);
        }
        let mr = self.fload(tr, Field::Metatable, Ty::P64)?;
        let z = self.kint(0);
        if !mutants::active("mm_mt_null_skip") {
            self.guard(TOp::Ne, Ty::I64, mr, z, 0)?;
        }
        let tmv = m.node_value(ix);
        self.touch(&Value::table(m))?;
        self.touch(&tmv)?;
        let name = vm.st.g().heap.tm_name(ev);
        let kname = self.b.ir.konst(KVal::Ptr(
            payload_bits(&Value::string(name), Ty::ShrStr),
            PtrKind::Raw,
        ));
        let hr = self.hash_ref(mr, m, kname, ix)?;
        let bit = u32::from(!mutants::active("mm_tm_typecheck_skip"));
        let cref = self.guard(TOp::Hload, Ty::Lcf, hr, NOREF, bit)?;
        let p = cl.proto();
        let kp = self
            .b
            .ir
            .konst(KVal::Ptr(&*p as *const Proto as u64, PtrKind::Proto));
        if !mutants::active("mm_callee_guard_skip") {
            self.guard(TOp::Eqref, Ty::I64, cref, kp, 0)?;
        }
        Ok(cref)
    }

    /// The key of a lookup as a value (a string-typed ref): a dynamic key is its register's ref, a constant one a `KPTR` of the string.
    fn mm_str_key(&mut self, key: (Ref, StrRef)) -> R<Ref> {
        if TraceIr::is_ins(key.0) {
            return Ok(key.0);
        }
        let id = (usize::MAX, key.1.as_ptr() as usize);
        if let Some(&r) = self.kstr.get(&id) {
            return Ok(r);
        }
        let r = self.b.emit_raw(Ins {
            op: TOp::Kptr,
            t: Ty::ShrStr,
            flags: 0,
            a: key.0,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        })?;
        self.kstr.insert(id, r);
        Ok(r)
    }

    /// `__index` function of the metatable `m` (node `ix`) of the table `tr`, found by a lookup of `key` that missed: the call
    /// `__index(t, key)` (`mm_index`) is left in [`Rec::mm_pending`].
    fn mm_index_fn(
        &mut self,
        vm: &Vm<'_>,
        tr: Ref,
        m: TableRef,
        ix: usize,
        cl: rn_core::value::Gc<LClosure>,
        key: Ref,
    ) -> R<()> {
        self.mm_ccalls()?;
        let cref = self.mm_field_closure(vm, tr, m, ix, Tm::Index, cl)?;
        self.mm_pending = Some(MmCall {
            cl,
            cref,
            args: [tr, key, NOREF],
            nargs: 2,
            fin: MmFin::Reg(0),
        });
        Ok(())
    }

    /// `t[k]` for an integer key outside the array part of a table with a metatable whose `__index` is a Lua closure (5.4: `luaH_getint` touches `alimit` only for keys inside the real array): the raw
    /// lookup misses when the key is outside the array part (guarded) and the hash part is the shared dummy node (flag bit, guarded).
    fn mm_index_int(&mut self, vm: &Vm<'_>, tr: Ref, tbl: TableRef, key: Ref, orig: Ref) -> R<()> {
        let m = tbl.metatable().ok_or(AbortReason::Diverge)?;
        let name = vm.st.g().heap.tm_name(Tm::Index);
        let ix = m.short_str_node(name).ok_or(AbortReason::MetaTable)?;
        let cl = m
            .node_value(ix)
            .as_lclosure()
            .ok_or(AbortReason::MetaTable)?;
        if tbl.flags() & rn_core::table::BITDUMMY == 0 {
            // (section 81.6: a miss of THIS key; another key of the same access can be a raw hit (a key of the hash part, which the recording
            // handles): a property of the data, not of the code, so not the unchangeable `TableHash` that blacklists at the second occurrence.
            // msgpack_pure's `unpackers[byte]` (the tagged bytes in the table, `__index` for the rest) recorded at a tagged byte or not by luck,
            // and two misses in a row blacklisted `unpack_array`'s loop whenever another knob moved the moment of its recordings)
            // (no mutant: only formation changes)
            return Err(AbortReason::IntMiss);
        }
        let h = self.handle(tbl);
        let _ = h;
        let asize = self.fload(tr, Field::Asize, Ty::U32)?;
        let one = self.kint(1);
        let idx0 = self.ins(TOp::Sub, Ty::Int, key, one)?;
        if !mutants::active("mm_index_range_skip") {
            self.guard(TOp::Uge, Ty::I64, idx0, asize, 0)?;
        }
        let fl = self.fload(tr, Field::Flags, Ty::U32)?;
        let bit = self.kint(i64::from(rn_core::table::BITDUMMY));
        let masked = self.ins(TOp::Band, Ty::I64, fl, bit)?;
        let z = self.kint(0);
        if !mutants::active("mm_index_dummy_skip") {
            self.guard(TOp::Ne, Ty::I64, masked, z, 0)?;
        }
        self.mm_index_fn(vm, tr, m, ix, cl, orig)
    }

    /// `t[k] = val` for an integer key absent from a table whose metatable has a Lua closure `__newindex`
    /// (currently handles the `BITDUMMY` outside-array case, matching `mm_index_int`).
    fn mm_newindex_int_fn(
        &mut self,
        vm: &Vm<'_>,
        tbl: TableRef,
        t: (Ref, Ty),
        key: (Ref, i64),
        val: (Ref, Ty),
    ) -> R<bool> {
        let Some(m) = tbl.metatable() else {
            return Ok(false);
        };
        let name = vm.st.g().heap.tm_name(Tm::NewIndex);
        let Some(ix) = m.short_str_node(name) else {
            return Ok(false);
        };
        let Some(cl) = m.node_value(ix).as_lclosure() else {
            return Ok(false);
        };
        if tbl.flags() & rn_core::table::BITDUMMY == 0 {
            return Ok(false);
        }
        let _ = key.1;
        self.mm_ccalls()?;
        let asize = self.fload(t.0, Field::Asize, Ty::U32)?;
        let one = self.kint(1);
        let idx0 = self.ins(TOp::Sub, Ty::Int, key.0, one)?;
        self.guard(TOp::Uge, Ty::I64, idx0, asize, 0)?;
        let fl = self.fload(t.0, Field::Flags, Ty::U32)?;
        let bit = self.kint(i64::from(rn_core::table::BITDUMMY));
        let masked = self.ins(TOp::Band, Ty::I64, fl, bit)?;
        let z = self.kint(0);
        self.guard(TOp::Ne, Ty::I64, masked, z, 0)?;
        let cref = self.mm_field_closure(vm, t.0, m, ix, Tm::NewIndex, cl)?;
        self.mm_pending = Some(MmCall {
            cl,
            cref,
            args: [t.0, key.0, val.0],
            nargs: 3,
            fin: MmFin::Drop,
        });
        Ok(true)
    }

    /// `t[key] = val` for a short-string key that has no non-nil value in the table whose metatable has a Lua closure `__newindex`: the
    /// call `__newindex(t, key, val)` (`mm_newindex`, results discarded) is left in [`Rec::mm_pending`]; the key is proven absent (or
    /// nil-valued) first. `false`: not this case (the plain store paths apply).
    fn mm_newindex_fn(
        &mut self,
        vm: &Vm<'_>,
        tbl: TableRef,
        t: (Ref, Ty),
        key: (Ref, StrRef),
        val: (Ref, Ty),
    ) -> R<bool> {
        let Some(m) = tbl.metatable() else {
            return Ok(false);
        };
        let nv = tbl.short_str_node(key.1);
        if nv.is_some_and(|ix| tbl.node_value(ix).tag() & 0x0F != LUA_TNIL) {
            return Ok(false); // an existing key: a raw store
        }
        let name = vm.st.g().heap.tm_name(Tm::NewIndex);
        let Some(ix) = m.short_str_node(name) else {
            return Ok(false);
        };
        let Some(cl) = m.node_value(ix).as_lclosure() else {
            return Ok(false);
        };
        if val.1 == Ty::Nil && nv.is_none() {
            // (the plain path refuses a nil value too; the metamethod is called with it all the same)
        }
        self.mm_ccalls()?;
        match nv {
            Some(ix) => {
                let hr = self.hash_ref(t.0, tbl, key.0, ix)?;
                self.guard(TOp::Hload, Ty::Nil, hr, NOREF, 1)?;
            }
            None => {
                if !mutants::active("mm_newindex_absent_skip") {
                    self.hash_absent(t.0, tbl, key)?;
                }
            }
        }
        let cref = self.mm_field_closure(vm, t.0, m, ix, Tm::NewIndex, cl)?;
        let kr = self.mm_str_key(key)?;
        self.mm_pending = Some(MmCall {
            cl,
            cref,
            args: [t.0, kr, val.0],
            nargs: 3,
            fin: MmFin::Drop,
        });
        Ok(true)
    }

    /// Pushes the call [`Rec::mm_pending`] left, for the instruction at `idx`; `wanted_result`: the result goes to register `a`.
    fn mm_push_pending(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        wanted_result: bool,
    ) -> R<usize> {
        let mut c = self.mm_pending.take().ok_or(AbortReason::Diverge)?;
        if wanted_result {
            c.fin = MmFin::Reg(a as u16);
        }
        let func_local = self.frames[self.cur_depth].nslots;
        self.mm_push(vm, idx, func_local, c, i32::from(wanted_result))
    }

    /// `CALL` of a table with a Lua closure `__call` (`luaD_tryfuncTM`): the object moves to the first argument, the arguments one slot
    /// up, the closure into the function slot; then an ordinary call of the closure.
    fn mm_call(
        &mut self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        nargs: usize,
        wanted: i32,
        tail: bool,
    ) -> R<usize> {
        let (r0, t0) = self.rd(vm, a)?;
        let o = MmOpd {
            r: r0,
            t: t0,
            v: vm.slot(a),
        };
        let mut refs = Vec::with_capacity(nargs + 1);
        refs.push(r0);
        for j in 1..=nargs {
            refs.push(self.rd(vm, a + j)?.0);
        }
        let (cl, cref) = self.mm_provider(vm, o, Tm::Call)?;
        // Section 75 (`oframe`): the shifted arguments may lie above the frame's top; the snapshots of this `CALL` keep them
        self.oframe_floor = Some((
            self.cur_pc,
            self.cur_depth,
            self.frames[self.cur_depth].base_off + a + 2 + nargs,
        ));
        self.def(a, cref);
        // (`luaD_tryfuncTM` writes the shifted arguments into the frame's registers also for a tail call: they stay behind as stale
        // values above the moved frame)
        for (j, &r) in refs.iter().enumerate() {
            let slot = a + 1 + j + usize::from(mutants::active("mm_call_shift_off"));
            self.def(slot, r);
        }
        if tail {
            // the shifted slots can lie beyond the frame's registers (`rd` refuses them): the tail path takes the refs directly
            self.tail_args = Some(refs);
        }
        self.call_lua(vm, idx, a, nargs + 1, wanted, cl, tail)
    }
}

impl Rec {
    /// Section 102.2 (`gmtid`): the register `o` the instruction after `getmetatable`'s `CALL` (one result into `R[a]`) compares the result with
    /// (`EQ`, either operand order), when `o` lies below the call's frame (the call does not change it) and holds the table `m` now.
    fn gmtid_reg(
        &self,
        vm: &Vm<'_>,
        idx: usize,
        a: usize,
        wanted: i32,
        m: TableRef,
    ) -> Option<usize> {
        if !self.cfg.gmtid || wanted != 1 || mutants::active("gmtid_never") {
            return None;
        }
        let n = Instruction(*vm.code.get(idx + 1)?);
        if n.opcode() != Some(OpCode::Eq) {
            return None;
        }
        let (x, y) = (n.a() as usize, n.b() as usize);
        let o = if x == a {
            y
        } else if y == a {
            x
        } else {
            return None;
        };
        (o < a
            && vm
                .slot(o)
                .as_table()
                .is_some_and(|t| t.as_ptr() == m.as_ptr()))
        .then_some(o)
    }

    /// Section 75.8: bit 6 of `dynunroll` (a policy bit: no semantic effect).
    fn dynunroll_norec(&self) -> bool {
        self.cfg.dynunroll & 64 != 0
    }
}

/// Section 89.1 (`lzretf` bit 3): does the continuation after the `CALL` at `call_pc` (linear scan up to the next call of the same producer,
/// a `RETURN`, a loop instruction or 32 instructions) call another method of register 0 (`SELF A 0 K` into a `CALL`) without reaching a loop
/// instruction first? That is towers' shape (`moveTopDisk` between the two recursive calls): the popped side trace would inline the method chain
/// that the continuation trace of the site holds already, and the steady state gains nothing for the compile it costs (section 89.1).
fn cont_methods(code: &[u32], call_pc: usize) -> bool {
    let a0 = Instruction(code[call_pc]).a();
    let mut meth = false;
    for j in call_pc + 1..code.len().min(call_pc + 33) {
        let i = Instruction(code[j]);
        match i.opcode() {
            Some(OpCode::Return | OpCode::Return0 | OpCode::Return1) => return meth,
            Some(OpCode::Jmp) if i.sj() < 0 => return false,
            Some(
                OpCode::Forloop
                | OpCode::Forprep
                | OpCode::Tforprep
                | OpCode::Tforloop
                | OpCode::Tforcall,
            ) => return false,
            Some(OpCode::Call | OpCode::Tailcall) if method_call_shape(code, j as u32) => {
                {
                    // (the same call site shape as the recursive call: the next self-call ends the continuation)
                    let k = (j.saturating_sub(10)..j).rev().find_map(|q| {
                        let w = Instruction(code[q]);
                        (w.opcode() == Some(OpCode::SelfOp) && w.a() == i.a()).then(|| w.c())
                    });
                    let k0 = (call_pc.saturating_sub(10)..call_pc).rev().find_map(|q| {
                        let w = Instruction(code[q]);
                        (w.opcode() == Some(OpCode::SelfOp) && w.a() == a0).then(|| w.c())
                    });
                    if k.is_some() && k == k0 {
                        return meth;
                    }
                    meth = true;
                }
            }
            _ => {}
        }
    }
    meth
}

/// Section 89.1 (`lzretf` bit 1): is the continuation after the `CALL` at `call_pc` short? Linear scan from `call_pc + 1` (at most 32
/// instructions, no backward jump): the first `RETURN` makes it short; the first `CALL` / `TAILCALL` makes it short when its function register
/// was produced like the one of the `CALL` at `call_pc` (the same opcode and operands but `A`: the same callee, another self-call), not when it
/// calls something else (towers' `moveTopDisk` between its two recursive calls: the popped side trace would inline a call chain that the
/// continuation trace holds already).
fn cont_short(code: &[u32], call_pc: usize) -> bool {
    fn producer(code: &[u32], c: usize) -> Option<(u8, u32, u32, u32)> {
        let a = Instruction(code[c]).a();
        (0..c).rev().take(16).find_map(|j| {
            let i = Instruction(code[j]);
            (i.a() == a
                && matches!(
                    i.opcode(),
                    Some(
                        OpCode::Getupval
                            | OpCode::SelfOp
                            | OpCode::Gettabup
                            | OpCode::Getfield
                            | OpCode::Move
                    )
                ))
            .then(|| (i.opcode_raw(), i.b(), i.c(), i.k()))
        })
    }
    let me = producer(code, call_pc);
    if me.is_none() {
        return false;
    }
    for j in call_pc + 1..code.len().min(call_pc + 33) {
        let i = Instruction(code[j]);
        match i.opcode() {
            Some(OpCode::Return | OpCode::Return0 | OpCode::Return1) => return true,
            Some(OpCode::Call | OpCode::Tailcall) => return producer(code, j) == me,
            Some(OpCode::Jmp) if i.sj() < 0 => return false,
            Some(
                OpCode::Forloop
                | OpCode::Forprep
                | OpCode::Tforprep
                | OpCode::Tforloop
                | OpCode::Tforcall,
            ) => return false,
            _ => {}
        }
    }
    false
}

/// Section 89.1 (`cont_methods`): the `CALL` at `call_pc` calls a method fetched by `SELF` on register 0 into its function register.
fn method_call_shape(code: &[u32], call_pc: u32) -> bool {
    let Some(&cw) = code.get(call_pc as usize) else {
        return false;
    };
    let c = Instruction(cw);
    if c.opcode_raw() != OpCode::Call as u8 {
        return false;
    }
    let lo = (call_pc as usize).saturating_sub(c.b() as usize + 1);
    code[lo..call_pc as usize].iter().any(|&w| {
        let i = Instruction(w);
        i.opcode_raw() == OpCode::SelfOp as u8 && i.a() == c.a() && i.b() == 0
    })
}

/// Section 75.9 / 75.10: does the prototype's code have a counted loop?
fn has_forprep(code: &[u32]) -> bool {
    code.iter()
        .any(|&w| Instruction(w).opcode_raw() == OpCode::Forprep as u8)
}

/// Section 75.10 (`sidepush`): the shape `recinl` builds chains for: the prototype has a counted loop and the `CALL` at `call_pc` calls a method
/// fetched by `SELF` into its function register (method recursion; recursion through an upvalue is E1's).
fn recinl_shape(code: &[u32], call_pc: u32) -> bool {
    let Some(&cw) = code.get(call_pc as usize) else {
        return false;
    };
    let c = Instruction(cw);
    if c.opcode_raw() != OpCode::Call as u8 || !has_forprep(code) {
        return false;
    }
    let lo = (call_pc as usize).saturating_sub(c.b() as usize + 1);
    code[lo..call_pc as usize].iter().any(|&w| {
        let i = Instruction(w);
        i.opcode_raw() == OpCode::SelfOp as u8 && i.a() == c.a()
    })
}

impl RecFrame {
    /// Section 75.10: the frame's prototype has a counted loop.
    fn proto_loops(&self) -> bool {
        // SAFETY: a recorded frame's prototype is a dependency of the recording, alive while it runs.
        has_forprep(unsafe { (*(self.proto as *const Proto)).code() })
    }
}

/// Section 75.7 (`dynunroll`): the trip count of `for i = vi, vl, vs` (`u64::MAX`: a zero step or a span beyond the signed range, never unrolled).
fn dyn_trips(vi: i64, vl: i64, vs: i64) -> u64 {
    if vs == 0 || vs == i64::MIN {
        return u64::MAX;
    }
    if (vs > 0 && vi > vl) || (vs < 0 && vi < vl) {
        return 0;
    }
    let d = if vs > 0 {
        vl.wrapping_sub(vi)
    } else {
        vi.wrapping_sub(vl)
    };
    if d < 0 {
        u64::MAX
    } else {
        d as u64 / vs.unsigned_abs() + 1
    }
}

thread_local! {
    /// `loopany` guard: the sites the last closed recording unrolled (read by the pipeline right after `close`).
    static LA_LAST: std::cell::RefCell<Vec<(usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `loopany` guard: the sites (callee prototype address, loop head pc) the last closed recording unrolled.
pub fn last_la_sites() -> Vec<(usize, usize)> {
    LA_LAST.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

/// E5 (`midfold`): does the lookup of the short string `key` on `recv` (raw gets, `__index` links of tables only, at most
/// `cache::MIDFOLD_DEPTH` tables) give `want`? The record-time twin of `cache::jit_tr_midfold_check`.
pub fn method_lookup_is(st: &State, recv: Value, key: StrRef, want: &Value) -> bool {
    let idx = st.g().heap.tm_name(rn_core::meta::Tm::Index);
    let Some(mut t) = recv.as_table() else {
        return false;
    };
    for _ in 0..super::cache::MIDFOLD_DEPTH {
        let v = t.get_short_str(key);
        if !v.is_nil() {
            return v.raw_equal(want);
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

/// `loopany` guard: the site is never unrolled again (its unrolled traces exit too often).
pub fn la_block(site: (usize, usize)) {
    LOOP_ANY.with(|m| {
        m.borrow_mut().insert(site);
    });
}

thread_local! {
    /// `loopany` guard: the blocked sites (callee prototype address, loop head pc).
    static LOOP_ANY: std::cell::RefCell<std::collections::HashSet<(usize, usize)>> = std::cell::RefCell::new(Default::default());
}

thread_local! {
    /// BUNDLE-E (`contok` test knob): prototypes (addresses) in which a recording observed a self-call.
    static CONT_OK: std::cell::RefCell<std::collections::HashSet<usize>> = std::cell::RefCell::new(Default::default());
}

/// BUNDLE-E (`contok`): did a recording observe a self-call of the prototype at `key`?
pub fn cont_ok(key: usize) -> bool {
    CONT_OK.with(|c| c.borrow().contains(&key))
}

/// Section 86.3: the target of the backward edge the instruction at `idx` may take: a `JMP` with a negative offset, or a comparison / test whose
/// follower is one (a `while` / `repeat` loop); `None` otherwise (counted and generic `for` loops have their own rules).
/// Section 136Q: `v` with room for [`PATH_ROOM`] elements.
fn with_room<T>(mut v: Vec<T>) -> Vec<T> {
    v.reserve(PATH_ROOM);
    v
}

/// Section 136Q: the room a recording's path vectors start with (cd's recordings are about 20 steps long, raytrace's 60).
const PATH_ROOM: usize = 64;

/// Section 114C: [`step_info`] bit: the pc has no tier-1 label (`LabelKind::Dead`).
pub(crate) const SI_DEAD: u8 = 1;
/// Section 114C: [`step_info`] bit: an instruction some per-step question of [`Rec::on_step`] can be true at (a numeric or generic `for` prep, a
/// `CALL` right before a `TFORPREP`, a return or tail call, a backward jump).
pub(super) const SI_ASK: u8 = 8;
/// Section 128V (S1): [`step_info`] bit: the pc has a tier-1 block-head label (`LabelKind::Head`). A loop head of the head table is always one
/// (a trace is entered at a block head; checked with debug assertions over the eight programs), so the head questions of [`Rec::on_step`] (`head_traced` through the side, nest and frame-head
/// queries, `None` at any pc that is no head) are asked only where the bit is set.
pub(super) const SI_HEAD: u8 = 16;
/// Section 136Q (stage 1): [`step_info`] bit: a pc where some formation question of [`Rec::on_step`] can be true: no tier-1 label
/// ([`SI_DEAD`]), a block head ([`SI_HEAD`]) where the prototype's trace table has a head, an [`SI_ASK`] instruction, or a backward edge
/// (`FORLOOP`, `TFORLOOP`, a backward `JMP`: `back_edge_head`). A step at any other pc is quiet when the recorder's state is
/// ([`Rec::step_quiet`]).
pub(super) const SI_LOUD: u8 = 32;

/// Section 114C (`rec2`): per pc of a prototype, what every step of the recorder asks about its instruction: [`SI_DEAD`], [`SI_ASK`] and
/// [`snap::step_cost`] in bits 1-2. Computed once per `Lowered` (it is the same for every recording of the prototype). `heads`: per pc, does the
/// prototype's trace table have a head there ([`super::cache::head_pcs`]; `None`: unknown, every block head is loud).
pub(super) fn step_info(low: &Lowered, code: &[u32], heads: Option<&[bool]>) -> Box<[u8]> {
    let quiet_heads = mutants::active("quiet_heads");
    (0..code.len())
        .map(|pc| {
            let mut b = 0u8;
            match low.label_kind(pc as u32) {
                LabelKind::Dead => b |= SI_DEAD,
                LabelKind::Head => b |= SI_HEAD,
                LabelKind::Mid => {}
            }
            b |= (snap::step_cost(low, code, pc as u32).min(3) as u8) << 1;
            let op = Instruction(code[pc]).opcode();
            let ask = matches!(
                op,
                Some(
                    OpCode::Forprep
                        | OpCode::Tforprep
                        | OpCode::Return
                        | OpCode::Return0
                        | OpCode::Return1
                        | OpCode::Tailcall
                )
            ) || (op == Some(OpCode::Call)
                && pc + 2 < code.len()
                && Instruction(code[pc + 1]).opcode() == Some(OpCode::Tforprep))
                || back_edge_target(code, pc).is_some();
            if ask {
                b |= SI_ASK;
            }
            // (a block head is loud where the trace table has a head: every head query of the recorder (`head_traced`, `head_traced_any`,
            // `cont_head_traced`) answers `None` at a pc without one; MUTANT `quiet_heads`: no block head is loud, the head questions are
            // skipped everywhere and no recording links)
            let head_loud = b & SI_HEAD != 0
                && heads.is_none_or(|h| h.get(pc).copied().unwrap_or(true))
                && !quiet_heads;
            if b & (SI_DEAD | SI_ASK) != 0 || head_loud || back_edge_head(code, pc).is_some() {
                b |= SI_LOUD;
            }
            b
        })
        .collect()
}

fn back_edge_target(code: &[u32], idx: usize) -> Option<usize> {
    let i = Instruction(*code.get(idx)?);
    let jmp_at = |j: usize| -> Option<usize> {
        let n = Instruction(*code.get(j)?);
        if n.opcode() != Some(OpCode::Jmp) || n.sj() >= 0 {
            return None;
        }
        usize::try_from(j as isize + 1 + n.sj() as isize).ok()
    };
    match i.opcode()? {
        OpCode::Jmp => jmp_at(idx),
        OpCode::Eq
        | OpCode::Lt
        | OpCode::Le
        | OpCode::Eqk
        | OpCode::Eqi
        | OpCode::Lti
        | OpCode::Lei
        | OpCode::Gti
        | OpCode::Gei
        | OpCode::Test
        | OpCode::Testset => jmp_at(idx + 1),
        _ => None,
    }
}

/// Could the prototype be lazy-aware (`TrProto::lazy`: loop-free, non-vararg; the rest of the rule is dynamic)? A conservative superset, for
/// `Rec::retf`. `loops`: ignore the loop rule (E4: the candidates with loops, whose decision is dynamic, `cache::retf_into_loop_proto`).
fn maybe_lazy_proto(p: &Proto, any_c: bool, loops: bool) -> bool {
    if p.is_vararg() {
        return false;
    }
    // (`lazyci` 1: only prototypes whose `CALL`s all want the same result count are lazy-aware)
    if !any_c {
        let mut cs = p
            .code()
            .iter()
            .map(|&w| Instruction(w))
            .filter(|i| i.opcode() == Some(OpCode::Call))
            .map(|i| i.c());
        let first = cs.next();
        if !cs.all(|x| Some(x) == first) {
            return false;
        }
    }
    loops
        || !p.code().iter().any(|&w| {
            let i = Instruction(w);
            match i.opcode() {
                Some(OpCode::Forloop | OpCode::Tforloop) => true,
                Some(OpCode::Jmp) => i.sj() < 0,
                _ => false,
            }
        })
}

/// Section 111B.6 (`recx` bit 0): does the `k` flag of the `RETURN` / `TAILCALL` at `pc` close nothing? `k` is set on every return of a
/// function that has an upvalue-capturing block or a to-be-closed variable (`needclose`: a generic `for` marks its closing value). The frame has
/// no open upvalue when the prototype creates no closure (`CLOSURE` is the only instruction that opens an upvalue on the frame's slots), and no
/// pending to-be-closed variable when the prototype has no `TBC` and `pc` is outside every generic `for` (`TFORPREP` up to the `CLOSE` behind
/// its `TFORLOOP`: the loop's closing value is marked by `TFORPREP` and closed where the block is left). Then `luaF_close` at the return finds
/// nothing at or above the base and the instruction is its plain form.
/// MUTANT `recx_retk_in_for`: the generic `for` ranges are not excluded.
pub(super) fn ret_k_noop(code: &[u32], pc: usize) -> bool {
    let mut inside = false;
    for (t, &w) in code.iter().enumerate() {
        let i = Instruction(w);
        match i.opcode() {
            Some(OpCode::Closure | OpCode::Tbc) => return false,
            Some(OpCode::Tforprep) => {
                // (`TFORPREP` jumps to the `TFORCALL`; the `TFORLOOP` follows it and the block's `CLOSE` follows that)
                let call = t + 1 + i.bx() as usize;
                if (t..=call + 2).contains(&pc) {
                    inside = true;
                }
            }
            _ => {}
        }
    }
    !inside || mutants::active("recx_retk_in_for")
}

/// Section 111B.6 (`recx` bit 4): is the instruction at `pc` a consumer of a multiple-result sequence (`B = 0`) whose producer is the `CALL`
/// with `C = 0` right before it? Then the interpreter's `top` on arrival at `pc` (from that call's return, or from any jump: none can target
/// the instruction between an open call and its consumer) is the end of the call's results.
pub(super) fn top_consumer_after_call(code: &[u32], pc: usize) -> bool {
    let (i, p) = (Instruction(code[pc]), Instruction(code[pc - 1]));
    matches!(
        i.opcode(),
        Some(OpCode::Call | OpCode::Tailcall | OpCode::Return | OpCode::Setlist)
    ) && i.b() == 0
        && p.opcode() == Some(OpCode::Call)
        && p.c() == 0
}

/// Section 111B.6 (`recx` bit 2): the static half of the pure set: a callee of at most 24 instructions, each a load, a move, number
/// arithmetic (with its `MMBIN` follower, which only runs when the operands are not numbers: [`tinl_step_ok`] refuses that step), a
/// comparison or test with a forward jump, or a return. No table, upvalue or global access, no call, no loop, no closure, no concatenation.
fn tinl_callee_ok(code: &[u32]) -> bool {
    use OpCode as O;
    code.len() <= 24
        && code.iter().all(|&w| {
            let i = Instruction(w);
            match i.opcode() {
                Some(
                    O::Move
                    | O::Loadi
                    | O::Loadf
                    | O::Loadk
                    | O::Loadfalse
                    | O::Lfalseskip
                    | O::Loadtrue
                    | O::Loadnil
                    | O::Addi
                    | O::Addk
                    | O::Subk
                    | O::Mulk
                    | O::Modk
                    | O::Powk
                    | O::Divk
                    | O::Idivk
                    | O::Bandk
                    | O::Bork
                    | O::Bxork
                    | O::Shli
                    | O::Shri
                    | O::Add
                    | O::Sub
                    | O::Mul
                    | O::Mod
                    | O::Pow
                    | O::Div
                    | O::Idiv
                    | O::Band
                    | O::Bor
                    | O::Bxor
                    | O::Shl
                    | O::Shr
                    | O::Mmbin
                    | O::Mmbini
                    | O::Mmbink
                    | O::Unm
                    | O::Bnot
                    | O::Not
                    | O::Eq
                    | O::Lt
                    | O::Le
                    | O::Eqk
                    | O::Eqi
                    | O::Lti
                    | O::Lei
                    | O::Gti
                    | O::Gei
                    | O::Test
                    | O::Testset
                    | O::Return0
                    | O::Return1,
                ) => true,
                Some(O::Jmp) => i.sj() >= 0,
                Some(O::Return) => i.c() == 0 && i.b() <= 2,
                _ => false,
            }
        })
}

/// Section 111B.6 (`recx` bit 2): the dynamic half: the instruction at `idx` of the tail-called body, with the operands the frame holds now,
/// runs no metamethod and raises nothing but what its guards exit for: arithmetic and ordered comparisons on numbers only, equality on
/// values that have no `__eq` (neither a table nor a full userdata). A step on an `MMBIN*` means the arithmetic before it failed.
/// (No mutant: a metamethod's frame also fails the frame test of `on_step`; this test is the second line for natives.)
fn tinl_step_ok(vm: &Vm<'_>, idx: usize) -> bool {
    use OpCode as O;
    let i = Instruction(vm.code[idx]);
    let num = |r: u32| {
        let t = vm.slot(r as usize).tag();
        t == LUA_VNUMINT || t == LUA_VNUMFLT
    };
    let plain = |r: u32| {
        let v = vm.slot(r as usize);
        !v.is_table() && ty_of_value(&v).is_some_and(|t| t != Ty::Udata)
    };
    match i.opcode() {
        Some(
            O::Add
            | O::Sub
            | O::Mul
            | O::Mod
            | O::Pow
            | O::Div
            | O::Idiv
            | O::Band
            | O::Bor
            | O::Bxor
            | O::Shl
            | O::Shr,
        ) => num(i.b()) && num(i.c()),
        Some(
            O::Addi
            | O::Addk
            | O::Subk
            | O::Mulk
            | O::Modk
            | O::Powk
            | O::Divk
            | O::Idivk
            | O::Bandk
            | O::Bork
            | O::Bxork
            | O::Shli
            | O::Shri
            | O::Unm
            | O::Bnot,
        ) => num(i.b()),
        Some(O::Lt | O::Le) => num(i.a()) && num(i.b()),
        Some(O::Lti | O::Lei | O::Gti | O::Gei) => num(i.a()),
        Some(O::Eq) => plain(i.a()) && plain(i.b()),
        Some(O::Mmbin | O::Mmbini | O::Mmbink) => false,
        Some(_) => tinl_callee_ok(&vm.code[idx..=idx]),
        None => false,
    }
}

thread_local! {
    /// Section 111B.6: uses of the `recx` rules by the recordings of this thread (0 long returns taken as plain, 1 tail stitches, 2 inlined
    /// tail calls, 3 nil-filled native returns, 4 roots recorded for one `top`), for the statistics and the tests.
    pub(crate) static RECX_N: [Cell<u64>; 5] = const { [const { Cell::new(0) }; 5] };
}

/// Section 101.1 (`tailf0` bit 1): is the callee of the `TAILCALL` at `pc` loaded by `GETUPVAL` / `GETTABUP` (an upvalue or a global, the
/// nearest of the 16 instructions before it that has the call register as its `A`)? A method (`SELF`) or a table dispatch is not: richards'
/// `return self.task:run(m)` and lua_interp's handler tables, whose replacements re-record per receiver.
fn tail_callee_static(code: &[u32], pc: usize) -> bool {
    let a = Instruction(code[pc]).a();
    (pc.saturating_sub(16)..pc)
        .rev()
        .map(|j| Instruction(code[j]))
        .find(|i| i.a() == a)
        .is_some_and(|i| matches!(i.opcode(), Some(OpCode::Getupval | OpCode::Gettabup)))
}

pub(super) fn q_caller_loop_traced(q: Option<&FrameHeadQuery>, st: &mut State, ci: Ci) -> bool {
    let Some(q) = q else {
        return false;
    };
    let Some(c_ci) = ci.previous() else {
        return false;
    };
    if c_ci.r().callstatus & CIST_C != 0 {
        return false;
    }
    let Some(ccl) = st.ci_lclosure(c_ci) else {
        return false;
    };
    let cp = ccl.proto();
    let ccode = cp.code();
    let sp = c_ci.r().savedpc as usize;
    let Some(call_pc) = (sp.wrapping_sub(ccode.as_ptr() as usize) / 4).checked_sub(1) else {
        return false;
    };
    if call_pc >= ccode.len() {
        return false;
    }
    super::cache::enclosing_loop_head(ccode, call_pc).and_then(|h| q(st, &cp, h)) == Some(true)
}

pub(super) fn q_caller_cont_traced(q: Option<&FrameHeadQuery>, st: &mut State, ci: Ci) -> bool {
    let Some(q) = q else {
        return false;
    };
    let Some(c_ci) = ci.previous() else {
        return false;
    };
    if c_ci.r().callstatus & CIST_C != 0 {
        return false;
    }
    let Some(ccl) = st.ci_lclosure(c_ci) else {
        return false;
    };
    let cp = ccl.proto();
    let ccode = cp.code();
    let sp = c_ci.r().savedpc as usize;
    let Some(after) = sp.wrapping_sub(ccode.as_ptr() as usize).checked_div(4) else {
        return false;
    };
    if after == 0 || after >= ccode.len() {
        return false;
    }
    q(st, &cp, after as u32) == Some(true)
}

pub(super) fn q_caller_loop_state(
    q: Option<&FrameHeadQuery>,
    st: &mut State,
    ci: Ci,
) -> Option<bool> {
    let q = q?;
    let c_ci = ci.previous()?;
    if c_ci.r().callstatus & CIST_C != 0 {
        return None;
    }
    let ccl = st.ci_lclosure(c_ci)?;
    let cp = ccl.proto();
    let ccode = cp.code();
    let sp = c_ci.r().savedpc as usize;
    let call_pc = (sp.wrapping_sub(ccode.as_ptr() as usize) / 4).checked_sub(1)?;
    if call_pc >= ccode.len() {
        return None;
    }
    super::cache::enclosing_loop_head(ccode, call_pc).and_then(|h| q(st, &cp, h))
}

pub(super) fn q_retf_sel_check(
    q: Option<&FrameHeadQuery>,
    st: &mut State,
    ci: Ci,
    entry_proto: usize,
) -> bool {
    let Some(q) = q else {
        return false;
    };
    let Some(c_ci) = ci.previous() else {
        return false;
    };
    if c_ci.r().callstatus & CIST_C != 0 {
        return false;
    }
    let Some(ccl) = st.ci_lclosure(c_ci) else {
        return false;
    };
    let cp = ccl.proto();
    let ccode = cp.code();
    let sp = c_ci.r().savedpc as usize;
    let Some(call_pc) = (sp.wrapping_sub(ccode.as_ptr() as usize) / 4).checked_sub(1) else {
        return false;
    };
    if call_pc >= ccode.len() {
        return false;
    }
    let head = super::cache::enclosing_loop_head(ccode, call_pc);
    let traced = head.and_then(|h| q(st, &cp, h));
    let mut recursive = false;
    let mut x = Some(c_ci);
    for _ in 0..super::cache::RETFSEL_DEPTH {
        let Some(xc) = x else { break };
        if let Some(xl) = st.ci_lclosure(xc) {
            if &*xl.proto() as *const Proto as usize == entry_proto {
                recursive = true;
                break;
            }
        }
        x = xc.previous();
    }
    super::cache::retf_sel_rule(traced, recursive)
}

/// Section 131B.1 (`retf` bit 14, `Rec::pop_cont_ok`; a free function since section 133 so that the v2 recorder asks the same question): the
/// caller continuation of a root `RETURN` is a loop or a short loop-free tail.
pub(super) fn q_pop_cont_ok(st: &mut State, ci: Ci) -> bool {
    let Some(c_ci) = ci.previous() else {
        return false;
    };
    if c_ci.r().callstatus & CIST_C != 0 {
        return false;
    }
    let Some(ccl) = st.ci_lclosure(c_ci) else {
        return false;
    };
    let cp = ccl.proto();
    let ccode = cp.code();
    let sp = c_ci.r().savedpc as usize;
    let Some(call_pc) = (sp.wrapping_sub(ccode.as_ptr() as usize) / 4).checked_sub(1) else {
        return false;
    };
    if call_pc >= ccode.len() {
        return false;
    }
    if super::cache::enclosing_loop_head(ccode, call_pc).is_some()
        || mutants::active("retf_popcont_any")
    {
        return true;
    }
    for &w in ccode.iter().skip(call_pc + 1).take(32) {
        let i = Instruction(w);
        match i.opcode() {
            Some(OpCode::Return | OpCode::Return0 | OpCode::Return1 | OpCode::Tailcall) => {
                return true
            }
            Some(
                OpCode::Call
                | OpCode::Forprep
                | OpCode::Tforprep
                | OpCode::Forloop
                | OpCode::Tforloop
                | OpCode::Tforcall,
            ) => return false,
            Some(OpCode::Jmp) if i.sj() < 0 => return false,
            _ => {}
        }
    }
    false
}

pub(super) fn q_ret_in_recursion(st: &mut State, ci: Ci) -> bool {
    let Some(cl) = st.ci_lclosure(ci) else {
        return false;
    };
    let p = cl.proto();
    if super::cache::proto_ref(&p).is_some_and(|pr| super::cache::proto_recursive(st, pr)) {
        return true;
    }
    let me = &*p as *const Proto;
    let mut cur = ci.previous();
    for _ in 0..8 {
        let Some(c) = cur else {
            return false;
        };
        if st
            .ci_lclosure(c)
            .is_some_and(|o| std::ptr::eq(&*o.proto(), me))
        {
            return true;
        }
        cur = c.previous();
    }
    false
}
