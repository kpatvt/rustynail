//! J5 P4: exits of a trace (docs/JIT_TRACE.md 5.4-5.6, 7.6; decisions in docs/JIT_TRACE_REF.md "P4 decisions").
//!
//! Three parts, from pure to unsafe:
//!
//! 1. **Resolved exit descriptors** ([`ExitSnap`], [`ExitMeta`]) and the pure builder [`build_exits`] that derives them
//!    from a [`TraceIr`] and P5a's [`Allocation`] (`snap_locs`): per snapshot the slots to restore (slot, tag, where the
//!    value is), the inlined frames (0..N), the pc, the refund of the budget (TR5.4), the landing address and the site
//!    class of the exit. The inline stub (frameless snapshots, 7.6), the generic stub and the Rust restore are all
//!    generated from this one descriptor (5.5: no second source of truth).
//! 2. **Machine-code contracts** (micro-ops, safe code): [`append_shared_exit`] (the per-arena shared exit routine,
//!    5.6), [`generic_stub_ops`] / [`GENERIC_STUB_STORES`] (what a generic stub stores before it jumps to the shared
//!    routine) and [`inline_stub_ops`] (the frameless stub).
//! 3. **The Rust exit handler**: [`restore`] (slots, then `CallInfo`s of inlined frames, `thread.ci`, `thread.top`,
//!    budget word: 5.5) over raw pointers, [`exit_entry`] / [`jit_tr_exit`] (the `CallH` target: finds the trace
//!    metadata, restores, counts the exit, reports hot exits through `cache::exit_hot`, writes the landing address).
//!
//! # The shared exit routine (5.6)
//!
//! A generic stub stores `trace_id` and `exitno` into the [`ExitArea`] and jumps to the routine with `Mov V7, addr;
//! JmpR V7`. The routine stores every allocatable register (`V0..V6, V8`, `X0..X15`; `V7` holds no value, 7.1) into the
//! area, calls `jit_tr_exit(thread, ci, 0, 0)` (`r12`, `r13` = the root frame), and then re-establishes the pinned
//! registers for the frame the handler left in `thread.ci` (`SetCi`, `ReloadFrame`, `SetK` from `ci.kcache`) and
//! `JmpR`s to the landing address, which the handler left in `ExitArea.args[0]` (no extra continuation cell: at an exit
//! no bracketed helper call is active and TR2 gives one activation per state). The budget needs no stub code: the
//! handler computes `vb + refund` from the saved register file ([`ExitMeta::vb`]) and stores it into the budget word.
//!
//! # Failure policy (fail-stop)
//!
//! [`jit_tr_exit`] is an `extern "C"` function called from generated code. A panic that reaches its boundary does not
//! unwind into the trace: an unwind out of an `extern "C"` function aborts the process (Rust 1.81+; the workspace
//! profile says `panic = "unwind"`, but generated frames have no unwind info, so unwinding must never enter them). Every `assert!` / `expect` in
//! [`restore`], [`exit_core`] and [`exit_entry`] (a bad slot, a missing spare `CallInfo`, an unusable snapshot, a
//! budget location that is not G/Spill/None, a trace without metadata) therefore means **fail-stop**: the process
//! aborts with the message. That is deliberate (a half-restored frame chain cannot be resumed or reported as a Lua
//! error), and the conditions are unreachable by construction (entry checks TR6b, `build_exits` validation).
//!
//! # Interpreter fields the restore does not set
//!
//! `pre_call_lua_fast` also sets `ci.hot` (feature `jit_counter_c` of rn-core) and `CIST_JIT` / calls
//! `jit_try_enter` (feature `jit_check_d`). The J5 trace compiler is incompatible with both (it is built on counter B
//! and check E, which the `jit` feature selects): `jit_counter_c` changes the layout of `CallInfo` and is rejected at
//! compile time below; `jit_check_d` is rejected by the `compile_error!` on the rn-jit feature of the same name (a
//! build that enables the rn-core feature behind rn-jit's back is not detectable from here: P4c decisions).
//!
//! # Unsafe
//!
//! Confined to [`restore`] (raw stores into the Lua stack and `CallInfo` nodes of the running thread), [`exit_entry`] /
//! [`jit_tr_exit`] (the C entry points) and two `Send`/`Sync` impls for the metadata that holds raw pointers to
//! prototype data. See the contracts on each item.

use super::cache::{self, ExitSite, TrId};
use super::ir::*;
use super::mutants;
use super::ra::{Allocation, Loc, NGPR, NXMM};
use super::{exit_area, ExitArea};
use crate::ir::{Base, Cc, Op, Program, Src, L, M, W};
use rn_core::jit_hooks::{self, thread as thr, JitExit};
use rn_core::jit_layout::callinfo as ci;
use rn_core::state::{CallInfo, Ci, State, StkId, Thread, CIST_MMRET, CIST_TAIL};
use rn_core::value::*;
use std::cell::{Cell, RefCell};

// `CallInfo.hot` (rn-core feature `jit_counter_c`) is the only field after `callstatus`: `restore` does not set it,
// so a build that has it is rejected (the layout is the only thing rn-jit can observe of a rn-core feature).
const _: () = assert!(
    ci::CALLSTATUS + std::mem::size_of::<u32>() == ci::SIZE,
    "CallInfo has a field after callstatus (feature jit_counter_c?): the J5 exit restore does not set it (P4c)"
);
#[cfg(feature = "jit_check_d")]
compile_error!("the J5 trace compiler (`trace`) does not support the interpreter hook `jit_check_d` (CIST_JIT): P4c");

/// Most inlined frames an exit can rebuild (`maxdepth` 4 in the prototype, 8 in the full build).
pub const MAX_FRAMES: usize = 8;

// ---- resolved descriptors ---------------------------------------------------------------------------------------

/// Where the value of a snapshot slot is at the exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValSrc {
    /// General register `V<n>` (`ExitArea.gpr[n]`; never 7).
    Reg(u8),
    /// Double register `X<n>` (`ExitArea.xmm[n]`, bit pattern).
    Xmm(u8),
    /// Spill slot (`ExitArea.spill[n]`).
    Spill(u16),
    /// A constant payload (the tag is in [`SlotRestore::tag`]).
    Imm(u64),
    /// Section 77.6 (`sloadhome`, bit 1): the payload of root-relative stack slot `n` (the home of an `SLOAD` that no entry of any snapshot
    /// of the trace writes back, so it still holds the entry value while the exit restores the others). Stack-slot entries only.
    Stack(u16),
}

/// N5: [`SlotRestore::tag`] of a string whose short / long variant is not static (`ir::F_ANYSTR`): the restore reads the tag
/// from the object header (`tt | collectable bit`). Not a tag any value has (the variant 15 of type 15).
pub const TAG_DYN_STR: u8 = 0xFF;
/// Section 108.1 (`numwiden`): [`SlotRestore::tag`] / [`SunkField::tag`] of a dynamic number: the payload source holds the float, [`SlotRestore::k`]
/// the kind; the restore writes the integer (exact conversion) for kind 1, the float otherwise. Not a tag any value has.
pub const TAG_DYN_NUM: u8 = 0xFE;
/// Section 154G (`ivreduce`): [`SlotRestore::tag`] of the *negated integer*: the payload source (a register or a spill slot) holds `ne`, the restore
/// writes the integer `0 - ne` (tag `LUA_VNUMINT`). Not a tag any value has; every consumer of the tag or the payload source either handles it
/// or refuses the snapshot (like the dynamic numbers).
pub const TAG_NEG_INT: u8 = 0xFC;

/// Section 108.1: the Lua value `(tag, payload)` of a dynamic number whose float has the bits `f` and whose kind is `k`.
pub fn dyn_num_value(f: u64, k: u64) -> (u64, u64) {
    if k != 0 && !mutants::active("numw_restore_float") {
        (u64::from(LUA_VNUMINT), f64::from_bits(f) as i64 as u64)
    } else {
        (u64::from(LUA_VNUMFLT), f)
    }
}

/// One slot to write at an exit: root-relative slot, the tag byte of the value and where the payload is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotRestore {
    /// Root-relative slot (`rbx[slot]`).
    pub slot: u16,
    /// Tag byte of the Lua value (collectable bit included).
    pub tag: u8,
    /// Payload location.
    pub src: ValSrc,
    /// The slot is a function slot of an inlined frame (informational: it is restored like any other).
    pub func: bool,
    /// R1 (`regcarry`): a dense (`SNAP_CARRY`) entry: the stack holds this slot's value unless a register-carrying link entered the root (its
    /// `HeadData::stale` flag is set): the inline stub of a root stores it only behind that flag test.
    pub dense: bool,
    /// Section 108.1: the kind source of a [`TAG_DYN_NUM`] entry (`Imm(0)` otherwise).
    pub k: ValSrc,
}

/// What an inlined frame needs to be rebuilt as `pre_call_lua_fast` / the tier-1 flat call would have built it (5.5).
#[derive(Clone, Copy, Debug)]
pub struct FrameRestore {
    /// Root-relative slot of the callee's function slot.
    pub func_slot: u16,
    /// Results wanted by the call (`CALL`'s `C - 1`); `callstatus = nresults + 1`.
    pub nresults: i16,
    /// The caller's `CALL` instruction (the caller's `savedpc` becomes `call_pc + 1`).
    pub call_pc: u32,
    /// The callee's `Proto.code`.
    pub code: *const u32,
    /// The callee's constants (`Proto.k`), stored in `ci.kcache`.
    pub k: *const u8,
    /// The callee's `maxstacksize` (`ci.top = func + 1 + maxstack`).
    pub maxstack: u16,
    /// F4: entered by a `TAILCALL`: `callstatus` carries `CIST_TAIL`.
    pub tail: bool,
    /// P-E: a vararg callee: `ci.nextraargs` (`-1`: not a vararg frame, the field is left alone).
    pub nextra: i32,
    /// N3: a metamethod frame run in place: `callstatus` carries `CIST_MMRET`, `ctx` the `nCcalls` before its call, and the
    /// thread's `nCcalls` counts it (as `mm_frame` does).
    pub mm: bool,
}

/// One field of a sunk table: the interned short-string key and the value (tag + payload source).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SunkField {
    /// Address of the key (an interned short string, kept alive by the trace's constants).
    pub key: u64,
    /// Tag byte of the value.
    pub tag: u8,
    /// Payload location of the value.
    pub src: ValSrc,
    /// Section 108.1: the kind source of a [`TAG_DYN_NUM`] field (`Imm(0)` otherwise).
    pub k: ValSrc,
}

/// A table the trace never allocated (S0, TR26c): created at the exit with the `NEWTABLE`'s sizes and filled in insertion order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SunkTable {
    /// The slot that holds it.
    pub slot: u16,
    /// `NEWTABLE` operand `B` (hash size `1 << (B - 1)`, 0: none).
    pub b: u32,
    /// `NEWTABLE` array size (always 0 in S0).
    pub c: u32,
    /// The fields, in insertion order.
    pub fields: Vec<SunkField>,
    /// Further slots that hold the same table.
    pub aliases: Vec<u16>,
    /// BUNDLE-2 (`sinkmt`): the metatable the table gets after its fields (tag and location of the metatable value).
    pub mt: Option<(u8, ValSrc)>,
    /// H5: the keys of `fields` are distinct and at most as many as the hash part has nodes (`NEWTABLE`'s size): the fields can be
    /// inserted as absent keys without a lookup and without a rehash ([`TableRef::insert_absent_shortstr`]). Set once the fields are known
    /// ([`SunkTable::seal`]). (The recorder never produces repeated keys or nil fields, and `fast` rules out a full part: the checks are
    /// defences, the generic `set_str` is the fallback, so no mutant can show them.)
    pub fast: bool,
    /// Section 111A-T (`mattpl`): the template of the table's node vector, made at its first materialisation (`None` inside: no template
    /// for this key set).
    pub tpl: TplCell,
}

/// Section 111A-T (`mattpl`): sunk tables rebuilt from their template (process-wide, for `RUSTYNAIL_JIT_VERBOSE` and the tests).
pub static MAT_STAMPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Section 111A-T: the lazily made [`rn_core::table::TableTemplate`] of a [`SunkTable`]: a cache, so it takes no part in comparisons and a
/// copy starts empty.
#[derive(Default)]
pub struct TplCell(std::sync::OnceLock<Option<Box<rn_core::table::TableTemplate>>>);

impl Clone for TplCell {
    fn clone(&self) -> Self {
        TplCell::default()
    }
}
impl PartialEq for TplCell {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for TplCell {}
impl std::fmt::Debug for TplCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TplCell")
    }
}

impl SunkTable {
    /// Computes [`SunkTable::fast`] from the fields.
    fn seal(&mut self) {
        let hsize = if self.b > 0 {
            1usize << (self.b - 1)
        } else {
            0
        };
        let distinct = self
            .fields
            .iter()
            .enumerate()
            .all(|(i, f)| self.fields[..i].iter().all(|g| g.key != f.key));
        self.fast = self.c == 0 && self.fields.len() <= hsize && distinct;
    }
}

/// A fully resolved snapshot (one exit).
#[derive(Clone, Debug)]
pub struct ExitSnap {
    /// The instruction of the innermost frame that tier 1 re-executes.
    pub pc: u32,
    /// Slots to write (all frames, root-relative).
    pub slots: Vec<SlotRestore>,
    /// The inlined frames, outermost first; empty for a frameless snapshot.
    pub frames: Vec<FrameRestore>,
    /// TR5.4: the budget word becomes `vb + refund`.
    pub refund: i32,
    /// Landing label kind (informational; the refund already includes `land`).
    pub land: Land,
    /// Absolute address of the tier-1 label of `pc` in the innermost prototype.
    pub land_addr: u64,
    /// `false` for a snapshot no guard uses (the allocator gave its refs no location): it must never be restored.
    pub usable: bool,
    /// S0: the sunk tables to create at this exit (empty for nearly every snapshot; such a snapshot always uses the
    /// generic stub).
    pub sunk: Vec<SunkTable>,
    /// F2b: address of `cell[H]` (a `Cell<usize>` in the callee prototype's `TrProto`, address-stable) of the loop head
    /// this snapshot's exit links to: after the frames are materialised the exit continues at that cell's value (the
    /// head's trace entry, or whatever tier 1 would reach), not at `land_addr`. 0: an ordinary exit.
    pub link_cell: u64,
    /// F4 (TR22b relaxed): `Some(slot)`: `thread.top` becomes `base + slot` (root-relative) instead of the innermost
    /// frame's `ci.top`; the exit is restored by the Rust handler (no inline stub).
    pub top: Option<u16>,
    /// N2a (RETF): `Proto.code` of the root frame of this snapshot's segment; null for segment 0 (then `ExitMeta::root_code`).
    pub root_code: *const u32,
    /// N2a: slots between this snapshot's root frame and the entry root, and frames popped since the entry (0 for segment 0).
    pub seg_shift: u16,
    /// See `seg_shift`.
    pub seg_pops: u8,
    /// A1: the slots the exit does not restore whose stack tag is provably the type of an unmodified `SLOAD` of the trace that
    /// executed before every guard of this snapshot (see [`stack_ents`]): a side trace attached here inherits the types (no entry
    /// check for them, unless the exit restores them itself) and a stub store of the same static tag is redundant. Empty for traces with native frames or segments.
    pub ents: std::sync::Arc<[(u16, Ty)]>,
    /// Precomputed max `slot` across `slots` for a single upfront bounds check in `restore()`.
    pub max_slot: u16,
    /// True when no entry in `slots` uses `ValSrc::Stack` or a special tag (`TAG_DYN_STR`,
    /// `TAG_DYN_NUM`, `TAG_NEG_INT`), allowing a branch-minimal copy loop in `restore()`.
    pub simple_slots: bool,
    /// Pre-resolved `simple_slots` entries backed by [`ExitArea`] (empty when `!simple_slots`):
    /// compact 6-byte stride, branchless, precomputed byte offset into [`ExitArea`].
    pub fast_regs: Vec<FastReg>,
    /// Pre-resolved immediate `simple_slots` entries (empty when `!simple_slots` or none).
    pub fast_imms: Vec<FastImm>,
}

/// Pre-resolved register/xmm/spill `simple_slots` entry (6 bytes, branchless copy loop).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FastReg {
    /// Root-relative slot (`rbx[slot]`).
    pub slot: u16,
    /// Byte offset inside [`ExitArea`] (`gpr`/`xmm`/`spill`).
    pub byte_off: u16,
    /// Tag byte of the Lua value.
    pub tag: u8,
    _pad: u8,
}

/// Pre-resolved immediate `simple_slots` entry (branchless copy loop).
#[derive(Clone, Copy, Debug)]
pub struct FastImm {
    /// Root-relative slot (`rbx[slot]`).
    pub slot: u16,
    /// Tag byte of the Lua value.
    pub tag: u8,
    /// Immediate payload value.
    pub val: u64,
}

const _: () = assert!(
    std::mem::size_of::<ExitArea>() <= u16::MAX as usize,
    "ExitArea must fit in u16 byte offsets for FastReg"
);

/// Builds pre-resolved `(fast_regs, fast_imms)` for `slots` when `simple` is true.
pub fn build_fast_slots(slots: &[SlotRestore], simple: bool) -> (Vec<FastReg>, Vec<FastImm>) {
    if !simple || slots.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut regs = Vec::new();
    let mut imms = Vec::new();
    for e in slots {
        match e.src {
            ValSrc::Reg(n) => regs.push(FastReg {
                slot: e.slot,
                byte_off: (exit_area::GPR + usize::from(n) * 8) as u16,
                tag: e.tag,
                _pad: 0,
            }),
            ValSrc::Xmm(n) => regs.push(FastReg {
                slot: e.slot,
                byte_off: (exit_area::XMM + usize::from(n) * 8) as u16,
                tag: e.tag,
                _pad: 0,
            }),
            ValSrc::Spill(n) => regs.push(FastReg {
                slot: e.slot,
                byte_off: (exit_area::SPILL + usize::from(n) * 8) as u16,
                tag: e.tag,
                _pad: 0,
            }),
            ValSrc::Imm(val) => imms.push(FastImm {
                slot: e.slot,
                tag: e.tag,
                val,
            }),
            ValSrc::Stack(_) => unreachable!("simple_slots excludes ValSrc::Stack"),
        }
    }
    (regs, imms)
}

/// Computes `(max_slot, simple_slots)` for an `ExitSnap::slots` slice.
#[inline]
pub fn slot_restore_summary(slots: &[SlotRestore]) -> (u16, bool) {
    let mut max_slot = 0u16;
    let mut simple = true;
    for e in slots {
        if e.slot > max_slot {
            max_slot = e.slot;
        }
        if matches!(e.src, ValSrc::Stack(_))
            || e.tag == TAG_DYN_STR
            || e.tag == TAG_DYN_NUM
            || e.tag == TAG_NEG_INT
        {
            simple = false;
        }
    }
    (max_slot, simple)
}

/// One exit of a trace: the snapshot it restores and the class of the site (for the hot-exit policy, 3.3 / 7.9).
#[derive(Clone, Copy, Debug)]
pub struct ExitDesc {
    /// Index into [`ExitMeta::snaps`].
    pub snap: u32,
    /// `TypeGuard` exits that get hot flush the trace and re-record; `Other` ones are only counted.
    pub site: ExitSite,
    /// Every guard that uses the snapshot lies in the pre-roll (the entry segment, before `LOOP`) of a peeled trace:
    /// taking this exit means the trace left before completing one loop iteration (Q2 ineffective-trace rule,
    /// [`INEFF_EXITS`]). Entry-check exits are never `pre`.
    pub pre: bool,
}

/// Everything the exit handler needs about one installed trace.
pub struct ExitMeta {
    /// Section 122B.1 (`gcdefer` bit 2): per snapshot of a poll, the address right behind the poll's branch (0: two polls share the snapshot), where
    /// the handler of a poll exit that only had a deferred collector step to take resumes the trace.
    pub poll_back: Vec<(u32, usize)>,
    /// Section 122B.1: per snapshot of a shape guard's handler exit, the address of the cold path's key compares (0: two guards share the snapshot),
    /// where the handler resumes the trace after it filled a zero layout id (no exit to tier 1: whether a table's id was cleared by a collection does
    /// not change what runs).
    pub shape_back: Vec<(u32, usize)>,
    /// `Proto.code` of the root prototype (the root frame's code, for `savedpc`).
    pub root_code: *const u32,
    /// Resolved snapshots.
    pub snaps: Snaps,
    /// Exit numbers (`ExitArea.exitno`) -> snapshot and site class. [`build_exits`] numbers exits like snapshots.
    pub exits: Vec<ExitDesc>,
    /// Where the budget register `vb` is at an exit (`Loc::None`: the budget word itself holds `vb`).
    pub vb: Loc,
    /// The exit counters of the trace (`cache::alloc_exit_counters`, `exits.len()` words), or null for no counting.
    pub counters: *const Cell<u32>,
    /// F2a (TR8): the exit cells (`cache::alloc_exit_cells`, `snaps.len()` words), or null for none. `cells[k]` is where
    /// an exit through snapshot `k` continues once the state is restored: initially `snaps[k].land_addr` (tier 1), the
    /// entry of a side trace after one is attached. Only frameless snapshots use their cell.
    pub cells: *const Cell<usize>,
    /// F2a: the trace has a pre-roll (a peeled root): a persistently failing type guard is caught by the ineffective-trace
    /// rule (Q2), so a side trace may be recorded for it. Rolled roots and side traces keep the prototype's re-record rule.
    pub peeled: bool,
    /// Section 88.9: memo of [`root_frame_in_loop`] for this trace's allocation exits, keyed by the root frame's `savedpc` (0 = empty): read from
    /// the metadata the handler holds anyway instead of the per-state memo of section 84.1 (programs/json: 180 k allocation exits).
    pub root_loop_memo: Cell<(usize, bool)>,
    /// S1: the trace's stack extent (`TraceIr::extent`) and spare-`CallInfo` count (`TraceIr::depth`): what its entry checks
    /// guarantee. A side trace entered with virtual frames (see [`ExitSnap::frame_side_ok`]) runs without entry checks and
    /// may not need more than its parent's.
    pub extent: u16,
    /// See `extent`: the spare-`CallInfo` count.
    pub depth: u8,
    /// S1: the frame-cell exits of this trace start at 0 (see `AsmEnv::frame_cells`); only then does a cell of a frameful exit
    /// hold the entry of a side trace with virtual frames.
    pub frame_cells: bool,
    /// BUNDLE-K L1: the trace is lazy-aware (`AsmEnv::lazy`): its exits complete a lazy chain first (`lazy_leave`).
    pub lazy: bool,
    /// N2c (`+verify`): extension slot + 1 of the exit area that holds the trace's entry `CallInfo` (0: no segment oracle). The handler checks
    /// that an exit after `k` `RETF`s runs in the entry frame popped `k` times, `seg_shift` slots lower.
    pub seg_oracle: u16,
    /// S1 (`lazystub`): the deferred stubs of the trace (`None`: every stub was assembled with the trace).
    pub defer: Option<Box<DeferInfo>>,
    /// Section 140I: a v3 trace (rolled, no pre-roll): a hot type-guard exit re-records the family (`Rerec`) instead of growing a side trace
    /// (`typesides`): the v3 recorder types an integer and a float differently, and the re-record sees the type the loop settled on.
    pub v3_rerec: bool,
}

/// Section 136X.2: how the deferred stub of a snapshot counts its exits and when it calls the handler (the counter code of `asm::Cx::inline_stub`,
/// `mat_stub`, `sunk_frame_stub`, `link_mat_stub`). Before the stub is assembled (`TrLimits::stubn`) the handler restores the exits and keeps this
/// counting ([`stub_step`]): the counts, the hot reports and the links are the same whenever the stub is assembled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StubCount {
    /// The plain inline stub (frameless, or with a frame cell; sunk tables of a frameless exit go through `jit_tr_mat` after it).
    Inline {
        /// The trace counts its exits.
        counting: bool,
        /// A pre-roll site (Q2).
        pre: bool,
        /// A frameless callee-guard exit (P3).
        chain: bool,
        /// R1: the carry path at the divert.
        carry: bool,
        /// S1: the exit continues through its frame cell only once a side trace is attached.
        frame_cell: bool,
    },
    /// H2: the frame-cell stub that rebuilds the frames itself (counts two per exit).
    Mat {
        /// A type-guard site.
        type_guard: bool,
        /// A callee-guard exit (P3).
        chain: bool,
    },
    /// J1-2: the frameful stub that materialises sunk tables.
    SunkFrames {
        /// A type-guard site.
        type_guard: bool,
        /// SINK-F: with a frame cell.
        cell: bool,
        /// Section 52: metamethod frames.
        mm: bool,
        /// A pre-roll site (Q2).
        pre: bool,
    },
    /// N3b: the frame-linking exit of a side trace.
    LinkMat,
}

/// Section 136X.2: what the stub of [`StubCount`] does with one exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StubStep {
    /// It calls the handler (which counts the exit once more and runs the policy).
    Handler,
    /// It restores the exit itself (no report).
    Quiet,
    /// R1: it enters the carrying side trace attached to the exit (not counted).
    Carry,
}

/// Section 136X.2: the counter word after the stub of `k` took one exit with counter word `w` (`hot`: `hot_exit`; `cell` / `carry`: the values of the
/// exit's cell and carry cell; `hooked`: the thread has a hook), and whether it called the handler. Mirrors the stubs' code (equality tests on the whole
/// word, so a blacklisted counter never matches; 32-bit wrapping adds).
pub fn stub_step(
    k: StubCount,
    w: u32,
    hot: u32,
    cell: usize,
    carry: usize,
    hooked: bool,
) -> (u32, StubStep) {
    let hot1 = (hot.clamp(1, i32::MAX as u32) - 1) as i32;
    let ineff = INEFF_EXITS - 1;
    match k {
        StubCount::Inline {
            counting,
            pre,
            chain,
            carry: carry_ok,
            frame_cell,
        } => {
            let mut w = w;
            if counting {
                let divert = w as i32 == hot1;
                if divert {
                    if carry_ok && carry != 0 {
                        return (w, StubStep::Carry);
                    }
                    return (w, StubStep::Handler);
                }
                if pre && w & ineff == ineff {
                    return (w, StubStep::Handler);
                }
                if !pre && chain && w == CHAIN_EXITS - 1 {
                    return (w, StubStep::Handler);
                }
                w = w.wrapping_add(1);
            }
            if frame_cell && cell == 0 {
                return (w, StubStep::Handler);
            }
            (w, StubStep::Quiet)
        }
        StubCount::Mat { type_guard, chain } => {
            if cell != 0 {
                if chain && w == CHAIN_EXITS - 2 {
                    return (w.wrapping_add(1), StubStep::Handler);
                }
                return (w.wrapping_add(2), StubStep::Quiet);
            }
            if hooked {
                return (w, StubStep::Handler);
            }
            let fix = if type_guard {
                w as i32 >= hot1 - 1
            } else {
                (w & ((hot.wrapping_sub(1)) | super::cache::EXIT_BLACK_BIT)) as i32
                    == hot as i32 - 2
            };
            if fix {
                return (w.wrapping_add(1), StubStep::Handler);
            }
            (w.wrapping_add(2), StubStep::Quiet)
        }
        StubCount::SunkFrames {
            type_guard,
            cell: has_cell,
            mm,
            pre,
        } => {
            if has_cell {
                if cell != 0 {
                    if pre && w & ineff == ineff {
                        return (w, StubStep::Handler);
                    }
                    return (w.wrapping_add(1), StubStep::Quiet);
                }
                if mm {
                    return (w, StubStep::Handler);
                }
            }
            if hooked {
                return (w, StubStep::Handler);
            }
            let report = if type_guard {
                w as i32 >= hot1
            } else {
                (w & ((hot.wrapping_sub(1)) | super::cache::EXIT_BLACK_BIT)) as i32 == hot1
            };
            if report || (pre && w & ineff == ineff) {
                return (w, StubStep::Handler);
            }
            (w.wrapping_add(1), StubStep::Quiet)
        }
        StubCount::LinkMat => {
            if hooked {
                return (w, StubStep::Handler);
            }
            // (like `link_mat_stub`, which does not count: no side trace or hot policy reads the count)
            (w, StubStep::Quiet)
        }
    }
}

/// S1 (`lazystub`): what [`jit_tr_exit`] needs to assemble the deferred stub of an exit at its first exit.
pub struct DeferInfo {
    /// The assembler inputs ([`asm::assemble_deferred`](super::asm::assemble_deferred)).
    pub ctx: super::asm::DeferCtx,
    /// Per snapshot: the address of its patchable `nop` (0: the snapshot is not deferred).
    pub patch_at: Vec<usize>,
    /// Per snapshot: the `jmp` / `jcc rel32` instructions of the trace that branch to the `nop`, as `(address of the rel32 field, address of the end of the
    /// instruction)`: patched to branch to the stub directly (a hot exit pays no extra jump).
    pub sites: Vec<Vec<(usize, usize)>>,
    /// The address of the trace's embedded shared exit routine (the generic twins of the deferred stubs jump to it).
    pub shared_exit: usize,
    /// Per snapshot: the address of its assembled stub (0: not yet).
    pub built: Vec<Cell<usize>>,
    /// Per snapshot: the stub could not be assembled or placed (the exit stays with the handler, which restores it as an untagged exit).
    pub failed: Vec<Cell<bool>>,
    /// Section 135C.2 (`TrLimits::stubn`): per snapshot, the exits restored by the handler before its stub is assembled (the stub is assembled at the
    /// `stubn`-th exit; an exit taken fewer times never pays for one).
    pub seen: Vec<Cell<u8>>,
    /// Section 135C.2: `TrLimits::stubn` when the trace was installed.
    pub stubn: u8,
    /// Section 136X.2: per snapshot, the counting of its stub once decided (at its first exit), which the handler keeps until the stub is assembled.
    pub count: Vec<Cell<Option<StubCount>>>,
    /// The blocks the deferred stubs share (frame rebuilds, lazy leave blocks), placed with the first stub that needed each.
    pub shared: RefCell<super::asm::DeferShared>,
    /// E6 (`dlink`): per snapshot: a side trace attached to this exit may take a direct link (`cache::dlink_attach`): a frameless inline stub of a lazy-aware
    /// trace that continues through its cell, without pre-roll or chain counting, sunk tables, frames or `top`.
    pub dl_ok: Vec<Cell<bool>>,
}

impl ExitSnap {
    /// N2a: the code pointer the root frame of this snapshot's segment runs (`meta_root` for segment 0).
    #[inline]
    pub fn code_or(&self, meta_root: *const u32) -> *const u32 {
        // (segment 0 is the hot case; section 101.1: a TAILF segment before any pop has `seg_pops == 0` but its own code, so the test is on
        // `root_code`, null exactly for segment 0)
        if self.root_code.is_null()
            || mutants::active("seg_root_code_stale")
            || (self.seg_pops == 0 && mutants::active("tailf0_code_by_pops"))
        {
            meta_root
        } else {
            self.root_code
        }
    }

    /// S1: may a side trace hang off an exit through this snapshot although it has inlined frames? The frames stay virtual
    /// in the side trace (its own snapshots carry the whole chain); only non-vararg Lua frames (plain, tail or metamethod frames),
    /// no multiple-result `top` and no linking exit. Sunk tables are allowed (SINK-F): the exit's restore materialises them into
    /// their slots before it continues in the side trace (the handler does, and the sunk frame stub calls `jit_tr_mat` first), so the
    /// side trace sees ordinary tables in its slots; only the allocation-free `fmat` stub (`frame_mat_ok`) stays out.
    pub fn frame_side_ok(&self) -> bool {
        self.frames_plain() && self.link_cell == 0
    }

    /// [`ExitSnap::frame_side_ok`] without the "no link" condition: plain or tail Lua frames, no vararg frame, no `top`.
    pub fn frames_plain(&self) -> bool {
        self.usable
            && !self.frames.is_empty()
            && self.frames.iter().all(|f| f.nextra < 0)
            && self.top.is_none()
    }
}

// SAFETY: the metadata is immutable after construction. The raw pointers refer to prototype data (code, constants) that
// outlives the trace (TR32 dependency edges: the trace is flushed before a prototype is freed) and to the trace's exit
// counters (owned by the trace); they are dereferenced only by the thread that runs the state (the handler runs on the
// trace's activation, TR2). The `Arc` is handed out only to that thread.
unsafe impl Send for ExitMeta {}
// SAFETY: see above; no `&self` method mutates anything but the `Cell` counters, and those are only touched by the
// state's own thread.
unsafe impl Sync for ExitMeta {}

/// The Lua tag byte of a value of type `t`, if `t` is a Lua type (not a raw machine type).
pub fn tag_of(t: Ty) -> Option<u8> {
    Some(match t {
        Ty::Nil => LUA_VNIL,
        Ty::False => LUA_VFALSE,
        Ty::True => LUA_VTRUE,
        Ty::Int => LUA_VNUMINT,
        Ty::Num => LUA_VNUMFLT,
        Ty::ShrStr => ctb(LUA_VSHRSTR),
        Ty::LngStr => ctb(LUA_VLNGSTR),
        Ty::Tab => ctb(LUA_VTABLE),
        Ty::Lfn => LUA_VLCF,
        Ty::Lcf => ctb(LUA_VLCL),
        Ty::Ccl => ctb(LUA_VCCL),
        Ty::Udata => ctb(LUA_VUSERDATA),
        Ty::LUdata => LUA_VLIGHTUSERDATA,
        Ty::Thread => ctb(LUA_VTHREAD),
        Ty::I64 | Ty::P64 | Ty::U32 => return None,
    })
}

/// The IR type of a Lua tag byte as [`tag_of`] produced it (`None`: not a tag of a type the traces model).
pub fn ty_of_tag(tag: u8) -> Option<Ty> {
    Some(match tag {
        LUA_VNIL => Ty::Nil,
        LUA_VFALSE => Ty::False,
        LUA_VTRUE => Ty::True,
        LUA_VNUMINT => Ty::Int,
        LUA_VNUMFLT => Ty::Num,
        LUA_VLCF => Ty::Lfn,
        LUA_VLIGHTUSERDATA => Ty::LUdata,
        t if t == ctb(LUA_VSHRSTR) => Ty::ShrStr,
        t if t == ctb(LUA_VLNGSTR) => Ty::LngStr,
        t if t == ctb(LUA_VTABLE) => Ty::Tab,
        t if t == ctb(LUA_VLCL) => Ty::Lcf,
        t if t == ctb(LUA_VCCL) => Ty::Ccl,
        t if t == ctb(LUA_VUSERDATA) => Ty::Udata,
        t if t == ctb(LUA_VTHREAD) => Ty::Thread,
        _ => return None,
    })
}

/// The window of `ir.frames` that snapshot `snap` owns. **Convention (P4, for P3b):** every snapshot with
/// `nframes > 0` owns its own consecutive run of `FrameLink`s, outermost first, in snapshot order; a snapshot's run
/// starts after the runs of all earlier snapshots. (`Snap` has no start index and is frozen.)
pub fn frame_window(ir: &TraceIr, snap: usize) -> std::ops::Range<usize> {
    let start: usize = ir.snaps[..snap]
        .iter()
        .map(|s| usize::from(s.nframes))
        .sum();
    start..start + usize::from(ir.snaps[snap].nframes)
}

/// The site class of every snapshot: `TypeGuard` when every guard that uses the snapshot is a typecheck load
/// (`Sload` / `Aload` / `Uload` with bit 0 of the op bits), `Other` otherwise (a snapshot shared with a bounds or
/// branch guard is not flushed on its own count). A snapshot no guard uses is `Other`.
pub fn site_classes(ir: &TraceIr) -> Vec<ExitSite> {
    if let Some(v) = facts_get(ir, |f| &mut f.sites) {
        return v;
    }
    let v = site_classes_raw(ir);
    facts_put(ir, |f| &mut f.sites, &v);
    v
}

/// Section 112 (`BE2`): the facts of the trace a pipeline is compiling that more than one of its stages asks for (the site
/// classes: exits and assembler; the pre-roll snapshots: both; the inherited entry tags: the stack-tag lists of the exits and the
/// writeback's): computed at the first question, copied out at the next. Valid while the pipeline's [`FactsScope`] lives (the IR is not
/// changed behind the front passes); a question about another trace, or outside a scope, is answered by the walk itself.
#[derive(Default)]
struct Facts {
    /// The trace: address, instruction count, snapshot count.
    key: (usize, usize, usize),
    sites: Option<Vec<ExitSite>>,
    pre: Option<Vec<bool>>,
    /// Section 115D: the guard classes per snapshot (the assembler's chain list and the installed trace's diagnostic copy).
    gk: Option<Vec<u16>>,
    /// The entry tags the list was made from, and the list.
    inherited: Option<(Box<[u8; 256]>, Vec<(u16, Ty)>)>,
}

thread_local! {
    static FACTS: RefCell<Option<Facts>> = const { RefCell::new(None) };
}

/// See [`Facts`]: the scope of one pipeline's back end (dropped: the facts are forgotten).
pub struct FactsScope(());

impl Drop for FactsScope {
    fn drop(&mut self) {
        FACTS.with(|f| *f.borrow_mut() = None);
    }
}

/// Opens the facts of `ir` for the back end of the running pipeline.
pub fn facts_scope(ir: &TraceIr) -> Option<FactsScope> {
    FACTS.with(|f| {
        *f.borrow_mut() = Some(Facts {
            key: facts_key(ir),
            ..Facts::default()
        })
    });
    Some(FactsScope(()))
}

fn facts_key(ir: &TraceIr) -> (usize, usize, usize) {
    (
        std::ptr::from_ref(ir) as usize,
        ir.ins.len(),
        ir.snaps.len(),
    )
}

/// A fact of `ir` kept by the open scope, if it is there.
fn facts_get<T: Clone>(ir: &TraceIr, sel: impl FnOnce(&mut Facts) -> &mut Option<T>) -> Option<T> {
    FACTS.with(|f| {
        let mut f = f.borrow_mut();
        let f = f.as_mut().filter(|f| f.key == facts_key(ir))?;
        sel(f).clone()
    })
}

/// Keeps a fact of `ir` in the open scope.
fn facts_put<T: Clone>(ir: &TraceIr, sel: impl FnOnce(&mut Facts) -> &mut Option<T>, v: &T) {
    FACTS.with(|f| {
        let mut f = f.borrow_mut();
        if let Some(f) = f.as_mut().filter(|f| f.key == facts_key(ir)) {
            *sel(f) = Some(v.clone());
        }
    });
}

fn site_classes_raw(ir: &TraceIr) -> Vec<ExitSite> {
    let mut any = vec![false; ir.snaps.len()];
    let mut all_type = vec![true; ir.snaps.len()];
    let mut all_alloc = vec![true; ir.snaps.len()];
    for i in &ir.ins {
        if i.flags & F_GUARD == 0 {
            continue;
        }
        let s = aux_snap(i.aux) as usize;
        if s >= any.len() {
            continue;
        }
        any[s] = true;
        // N7: the key guard of a `TNEXT` (`HLOAD` bit 2) fails at the end of every traversal: not a type instability (a re-record would
        // build the same trace), the exit gets a side trace that continues behind the loop
        let ty_check = matches!(i.op, TOp::Sload | TOp::Aload | TOp::Uload | TOp::Hload)
            && aux_bits(i.aux) & 1 != 0
            && !(i.op == TOp::Hload
                && aux_bits(i.aux) & 2 != 0
                && !mutants::active("tnext_key_site_type"));
        if !ty_check {
            all_type[s] = false;
        }
        // P-B: the guard `NE %alloc, 0` behind a class-A allocation
        let alloc_guard = i.op == TOp::Ne
            && TraceIr::is_ins(i.a)
            && matches!(
                ir.at(i.a).op,
                TOp::Tnew | TOp::Snew | TOp::Concat | TOp::Lib
            )
            // (section 92.2: only the guard against 0; the outcome guards of a `LIB` helper, `NE %find, 1` "found" and the like, are branches of the
            // program: their exits want side traces)
            && (ir.at(i.a).op != TOp::Lib
                || !ir.lib_site
                || (i.b != NOREF
                    && i.b < super::ir::REF_BIAS
                    && matches!(ir.kval(i.b), super::ir::KVal::Int(0))))
            // (section 78.1: the end guard `NE %gm, 1` of a `GMATCH` step is a site of its own: its side trace records the end of the iteration)
            && !(ir.gm_end_site
                && ir.at(i.a).op == TOp::Lib
                && ir.at(i.a).aux & 0xFF == super::ir::lib::GMATCH
                && i.b != NOREF
                && i.b < super::ir::REF_BIAS
                && matches!(ir.kval(i.b), super::ir::KVal::Int(1)));
        if !alloc_guard {
            all_alloc[s] = false;
        }
    }
    (0..any.len())
        .map(|s| {
            if any[s] && all_type[s] {
                ExitSite::TypeGuard
            } else if any[s] && all_alloc[s] && !mutants::active("storm_site_skip") {
                ExitSite::Alloc
            } else {
                ExitSite::Other
            }
        })
        .collect()
}

/// A1: per snapshot, the slots whose stack value (tag included) is the one an `SLOAD` of the trace read: `(slot, type)` of every
/// `SLOAD` that precedes every guard that uses the snapshot, unless the trace writes the slot to the stack itself (`SSTORE`).
/// The stack is written only by exit stubs / the writeback / `SSTORE` (never between an entry check and the exit), so a slot
/// the snapshot does not restore still holds the type its `SLOAD` saw. Entry checks run in IR order: a guard exits having
/// executed only the earlier `SLOAD`s (the failing one is not its own predecessor). Traces with native frames or `RETF` segments
/// get none (their frames move the base; a slot number is not stable). Slots of sunk tables are removed by the caller.
pub fn stack_ents(ir: &TraceIr) -> Vec<std::sync::Arc<[(u16, Ty)]>> {
    stack_ents_ex(ir, None)
}

/// G1 (`guarddiet`): the exact static tags the parent chain of a side trace guarantees at its entry (`SideInfo::entry_tags`), as `(slot, type)`
/// for the slots the trace never writes with `SSTORE`: the stack still holds them at every guard of the trace and before its writeback (nothing
/// but `SSTORE`, the writeback and exit stubs writes the stack; native frames and `RETF` segments, where slot numbers move, are excluded by
/// the callers). `nil` (variants) and dynamic string tags are left out. Mutants `entry2_transitive_stale` (inherits across an `SSTORE`) and
/// `entry_inherit_wrong_slot` (the slot of the neighbour).
pub fn entry_ents(ir: &TraceIr, entry: &[u8; 256]) -> Vec<(u16, Ty)> {
    if let Some((tags, v)) = facts_get(ir, |f| &mut f.inherited) {
        if *tags == *entry {
            return v;
        }
    }
    let v = entry_ents_raw(ir, entry);
    facts_put(ir, |f| &mut f.inherited, &(Box::new(*entry), v.clone()));
    v
}

fn entry_ents_raw(ir: &TraceIr, entry: &[u8; 256]) -> Vec<(u16, Ty)> {
    if ir.rec_call.is_some() || ir.rec_ret.is_some() || !ir.segs.is_empty() {
        return Vec::new();
    }
    let mut stored_bits = [0u64; 4];
    let mut stored_hi: Vec<bool> = Vec::new();
    for i in ir.ins.iter().filter(|i| i.op == TOp::Sstore) {
        let at = usize::from(i.aux as u16);
        if at < 256 {
            stored_bits[at >> 6] |= 1u64 << (at & 63);
        } else {
            let hi = at - 256;
            if stored_hi.len() <= hi {
                stored_hi.resize(hi + 1, false);
            }
            stored_hi[hi] = true;
        }
    }
    entry_ents_raw_with(ir, entry, &stored_bits, &stored_hi)
}

fn entry_ents_raw_with(
    ir: &TraceIr,
    entry: &[u8; 256],
    stored_bits: &[u64; 4],
    stored_hi: &[bool],
) -> Vec<(u16, Ty)> {
    if ir.rec_call.is_some() || ir.rec_ret.is_some() || !ir.segs.is_empty() {
        return Vec::new();
    }
    let stale = mutants::active("entry2_transitive_stale");
    let mut out = Vec::new();
    for (slot, &tag) in entry.iter().enumerate() {
        if tag == UNKNOWN_TAG || tag == NIL_ANY || tag == LUA_VNIL {
            continue;
        }
        let Some(ty) = ty_of_tag(tag).filter(|&t| t != Ty::Nil && tag_of(t) == Some(tag)) else {
            continue;
        };
        let is_st = if slot < 256 {
            (stored_bits[slot >> 6] & (1u64 << (slot & 63))) != 0
        } else {
            stored_hi.get(slot - 256).copied().unwrap_or(false)
        };
        if !stale && is_st {
            continue;
        }
        let slot = slot as u16;
        let slot = if mutants::active("entry_inherit_wrong_slot") {
            slot ^ 1
        } else {
            slot
        };
        out.push((slot, ty));
    }
    out
}

/// [`stack_ents`] with the entry state of a side trace's chain (see [`entry_ents`]) added for the slots the trace's own `SLOAD`s do not cover.
pub fn stack_ents_ex(ir: &TraceIr, entry: Option<&[u8; 256]>) -> Vec<std::sync::Arc<[(u16, Ty)]>> {
    let src = EntsSrc::new(ir, entry);
    (0..ir.snaps.len()).map(|s| src.list(s)).collect()
}

/// Section 111B-P (`lazyexit`): what the lists of [`stack_ents_ex`] are made of, kept with the exit container: the list of a snapshot is built
/// when its description is.
#[derive(Default)]
pub struct EntsSrc {
    /// The candidate `SLOAD`s in IR order, the first one of every slot.
    uniq: Vec<(u16, Ty)>,
    /// Per slot: its index in `uniq` (`u32::MAX`: none).
    pos: Vec<u32>,
    /// The inherited slots of a side trace's chain ([`entry_ents`]).
    inherited: Option<Vec<(u16, Ty)>>,
    /// Per snapshot: the length of its prefix of `uniq` (`u32::MAX`: no guard uses the snapshot, the list is empty).
    p: Vec<u32>,
    /// The list of a snapshot depends on the length of the prefix only: snapshots with the same prefix share one list.
    memo: RefCell<Vec<Option<std::sync::Arc<[(u16, Ty)]>>>>,
}

impl EntsSrc {
    /// The sources of the lists of `ir` (see [`stack_ents_ex`]).
    pub fn new(ir: &TraceIr, entry: Option<&[u8; 256]>) -> EntsSrc {
        let n = ir.snaps.len();
        if ir.rec_call.is_some() || ir.rec_ret.is_some() || !ir.segs.is_empty() {
            return EntsSrc::default();
        }
        let all = mutants::active("side_known_unmod_all");
        let entry_fail = mutants::active("tagskip_entry_fail");
        // Single pass: find each snapshot's first guard AND mark slots written by `SSTORE`
        // (inline 256-bit bitset avoids allocating a `Vec<bool>` in the common case).
        let mut first = vec![usize::MAX; n];
        let mut stored_bits = [0u64; 4];
        let mut stored_hi: Vec<bool> = Vec::new();
        for (k, i) in ir.ins.iter().enumerate() {
            if i.flags & F_GUARD != 0 {
                let s = aux_snap(i.aux) as usize;
                if s < n && first[s] == usize::MAX {
                    first[s] = k;
                }
            }
            if i.op == TOp::Sstore {
                let at = usize::from(i.aux as u16);
                if at < 256 {
                    stored_bits[at >> 6] |= 1u64 << (at & 63);
                } else {
                    let hi = at - 256;
                    if stored_hi.len() <= hi {
                        stored_hi.resize(hi + 1, false);
                    }
                    stored_hi[hi] = true;
                }
            }
        }
        let is_stored = |slot: usize| -> bool {
            if slot < 256 {
                (stored_bits[slot >> 6] & (1u64 << (slot & 63))) != 0
            } else {
                stored_hi.get(slot - 256).copied().unwrap_or(false)
            }
        };
        // the candidate `SLOAD`s once, in IR order, the first one of every slot: a snapshot takes the prefix of them that precedes its first
        // guard (the type of a slot is the one its first `SLOAD` saw), then the inherited slots it does not hold yet
        let mut at_ins: Vec<usize> = Vec::new();
        let mut uniq: Vec<(u16, Ty)> = Vec::new();
        let mut pos_lo = [u32::MAX; 256];
        let mut pos_hi: Vec<u32> = Vec::new();
        for (k, i) in ir.ins.iter().enumerate() {
            if i.op != TOp::Sload || i.a == u16::MAX || tag_of(i.t).is_none() {
                continue;
            }
            let at = usize::from(i.a);
            if is_stored(at) {
                continue;
            }
            let slot_pos = if at < 256 {
                &mut pos_lo[at]
            } else {
                let hi = at - 256;
                if pos_hi.len() <= hi {
                    pos_hi.resize(hi + 1, u32::MAX);
                }
                &mut pos_hi[hi]
            };
            if *slot_pos == u32::MAX {
                *slot_pos = uniq.len() as u32;
                uniq.push((i.a, i.t));
                at_ins.push(k);
            }
        }
        let mut pos = if !pos_hi.is_empty() {
            let mut v = Vec::with_capacity(256 + pos_hi.len());
            v.extend_from_slice(&pos_lo);
            v.extend_from_slice(&pos_hi);
            v
        } else {
            let max_at = uniq
                .iter()
                .map(|&(s, _)| usize::from(s) + 1)
                .max()
                .unwrap_or(0);
            pos_lo[..max_at].to_vec()
        };
        pos.shrink_to_fit();
        let p = first
            .iter()
            .map(|&f| {
                if f == usize::MAX {
                    return u32::MAX;
                }
                // (mutant `tagskip_entry_fail`: an entry-check exit counts every `SLOAD`, also those behind the failing one, and a prelude inherits them)
                let all_here = all || (entry_fail && ir.ins[f].op == TOp::Sload);
                if all_here {
                    uniq.len() as u32
                } else {
                    at_ins.partition_point(|&e| e < f) as u32
                }
            })
            .collect();
        let inherited = entry.map(|e| {
            if let Some((tags, v)) = facts_get(ir, |f| &mut f.inherited) {
                if *tags == *e {
                    return v;
                }
            }
            let v = entry_ents_raw_with(ir, e, &stored_bits, &stored_hi);
            facts_put(ir, |f| &mut f.inherited, &(Box::new(*e), v.clone()));
            v
        });
        EntsSrc {
            memo: RefCell::new(vec![None; uniq.len() + 1]),
            uniq,
            pos,
            inherited,
            p,
        }
    }

    /// The list of snapshot `s`.
    pub fn list(&self, s: usize) -> std::sync::Arc<[(u16, Ty)]> {
        let p = match self.p.get(s) {
            Some(&p) if p != u32::MAX => p as usize,
            _ => return std::sync::Arc::default(),
        };
        self.memo.borrow_mut()[p]
            .get_or_insert_with(|| {
                let mut v: Vec<(u16, Ty)> =
                    Vec::with_capacity(p + self.inherited.as_ref().map_or(0, Vec::len));
                v.extend_from_slice(&self.uniq[..p]);
                if let Some(inh) = &self.inherited {
                    for &(sl, t) in inh {
                        let held = self
                            .pos
                            .get(usize::from(sl))
                            .is_some_and(|&q| (q as usize) < p);
                        if !held {
                            v.push((sl, t));
                        }
                    }
                }
                v.into()
            })
            .clone()
    }
}

/// BUNDLE-O O0 (diagnostic): per snapshot, the bit set of guard classes that use it. Bits: 1 callee / identity (`EQREF`), 2 hash node
/// (`HREFK` / `HREFV` / `HMISS`), 4 hash load typecheck, 8 metatable / flags / node-size field compare, 16 slot / array / upvalue
/// typecheck, 32 anything else (branches, bounds, loop exit, budget, poll).
pub fn guard_kinds(ir: &TraceIr) -> Vec<u16> {
    if let Some(v) = facts_get(ir, |f| &mut f.gk) {
        return v;
    }
    let v = guard_kinds_raw(ir);
    facts_put(ir, |f| &mut f.gk, &v);
    v
}

fn guard_kinds_raw(ir: &TraceIr) -> Vec<u16> {
    let mut out = vec![0u16; ir.snaps.len()];
    for i in &ir.ins {
        if i.flags & F_GUARD == 0 {
            continue;
        }
        let s = aux_snap(i.aux) as usize;
        if s >= out.len() {
            continue;
        }
        let fld = |r: Ref| TraceIr::is_ins(r) && matches!(ir.at(r).op, TOp::Fload | TOp::Band);
        out[s] |= match i.op {
            TOp::Eqref => 1,
            TOp::Hrefk | TOp::Hrefv | TOp::Hmiss | TOp::Hshape => 2,
            // (section 108.1: 64 / 128 mark the number-subtype checks, an integer / float `HLOAD` that a widened load would accept)
            TOp::Hload
                if aux_bits(i.aux) & 1 != 0
                    && aux_bits(i.aux) & HLOAD_WIDEN == 0
                    && i.t == Ty::Int =>
            {
                4 | 64
            }
            TOp::Hload
                if aux_bits(i.aux) & 1 != 0
                    && aux_bits(i.aux) & HLOAD_WIDEN == 0
                    && i.t == Ty::Num =>
            {
                4 | 128
            }
            TOp::Hload if aux_bits(i.aux) & 1 != 0 => 4,
            TOp::Eq | TOp::Ne if fld(i.a) => 8,
            TOp::Sload | TOp::Aload | TOp::Uload if aux_bits(i.aux) & 1 != 0 => 16,
            _ => 32,
        };
    }
    out
}

/// Exits of one pre-roll site after which the ineffective-trace rule is evaluated (every multiple of this count, Q2).
pub const INEFF_EXITS: u32 = 1024;

/// P3 (`chainre`): exits of one callee-guard site (with a side trace attached) after which the chain re-order rule is evaluated (every multiple of this count; a power of two).
pub const CHAIN_EXITS: u32 = 4096;

/// Which snapshots are used only by guards of the pre-roll of a peeled trace (index below `LOOP`; all `false` for the
/// rolled layout). A snapshot no guard uses is `false`.
pub fn pre_roll_snaps(ir: &TraceIr) -> Vec<bool> {
    if let Some(v) = facts_get(ir, |f| &mut f.pre) {
        return v;
    }
    let v = pre_roll_snaps_raw(ir);
    facts_put(ir, |f| &mut f.pre, &v);
    v
}

fn pre_roll_snaps_raw(ir: &TraceIr) -> Vec<bool> {
    let mut pre = vec![false; ir.snaps.len()];
    if ir.fn_root && ir.loop_at.is_none() && !mutants::active("fn_exits_not_pre") {
        // P-E2: a function-entry root: every guard but the last (the always-taken final exit) is an early exit
        let last = ir.ins.iter().rposition(|i| i.flags & F_GUARD != 0);
        for (k, i) in ir.ins.iter().enumerate() {
            if i.flags & F_GUARD != 0 && Some(k) != last {
                let s = aux_snap(i.aux) as usize;
                if s < pre.len() {
                    pre[s] = true;
                }
            }
        }
        // (the final exit's snapshot is not shared with an earlier guard: it is the snapshot before the `RETURN`)
        if let Some(k) = last {
            let s = aux_snap(ir.ins[k].aux) as usize;
            if s < pre.len() {
                pre[s] = false;
            }
        }
        return pre;
    }
    let Some(l) = ir.loop_at else {
        return pre;
    };
    let lp = (l - REF_BIAS) as usize;
    let mut post = vec![false; ir.snaps.len()];
    for (k, i) in ir.ins.iter().enumerate() {
        if i.flags & F_GUARD == 0 {
            continue;
        }
        let s = aux_snap(i.aux) as usize;
        if s >= pre.len() {
            continue;
        }
        if k < lp {
            pre[s] = true;
        } else {
            post[s] = true;
        }
    }
    for (p, q) in pre.iter_mut().zip(&post) {
        *p = *p && !*q;
    }
    pre
}

/// What the builder needs from the runtime: prototype data and tier-1 landing addresses.
pub trait Resolver {
    /// Code, constants and frame size of the prototype `key` (a member of the trace's `deps` or its root).
    fn proto(&self, key: ProtoKey) -> Option<ProtoInfoR>;
    /// Absolute address of the tier-1 label of `pc` in prototype `key` (`Pre`: the pre-count label of a head,
    /// `Mid`: the mid-block label), in the code version recorded in the trace (TR4).
    fn land_addr(&self, key: ProtoKey, pc: u32, land: Land) -> Option<u64>;
}

/// Prototype data for [`Resolver`].
#[derive(Clone, Copy, Debug)]
pub struct ProtoInfoR {
    /// `Proto.code`.
    pub code: *const u32,
    /// `Proto.k`.
    pub k: *const u8,
    /// `maxstacksize`.
    pub maxstack: u16,
}

fn src_of(loc: Loc) -> Option<ValSrc> {
    Some(match loc {
        Loc::G(n) if n != 7 && usize::from(n) < NGPR => ValSrc::Reg(n),
        Loc::X(n) if usize::from(n) < NXMM => ValSrc::Xmm(n),
        Loc::Spill(s) if usize::from(s) < super::NSPILL => ValSrc::Spill(s),
        _ => return None,
    })
}

/// Section 111B-P (`lazyexit`): what the per-entry builders read of a value ref: the IR itself at compile time, the compact copy kept with
/// the installed trace ([`LazySrc`]) at the first exit.
pub trait RefSrc {
    /// The value of a constant ref.
    fn kv(&self, r: Ref) -> KVal;
    /// Type and flags of an instruction ref.
    fn it(&self, r: Ref) -> (Ty, u8);
}

impl RefSrc for TraceIr {
    #[inline]
    fn kv(&self, r: Ref) -> KVal {
        self.kval(r)
    }
    #[inline]
    fn it(&self, r: Ref) -> (Ty, u8) {
        let i = self.at(r);
        (i.t, i.flags)
    }
}

#[inline]
fn ref_ty<R: RefSrc>(ir: &R, r: Ref) -> Ty {
    if TraceIr::is_ins(r) {
        ir.it(r).0
    } else {
        ir.kv(r).ty()
    }
}

/// Tag byte and payload location of the value `r` of a snapshot entry placed at `loc` (shared by stack slots and sunk
/// fields). `usable` becomes false for a value no guard of the snapshot uses (the allocator left it unplaced).
fn slot_value<R: RefSrc>(
    ir: &R,
    si: usize,
    r: Ref,
    loc: Loc,
    usable: &mut bool,
) -> Result<(u8, ValSrc), String> {
    if TraceIr::is_const(r) {
        return match ir.kv(r) {
            KVal::Int(v) => Ok((LUA_VNUMINT, ValSrc::Imm(v as u64))),
            KVal::Num(b) => Ok((LUA_VNUMFLT, ValSrc::Imm(b))),
            // payload 0 is only a valid value for nil / false / true; a collectable type here would be a
            // null GC pointer (P4c: the recorder must not emit it)
            KVal::Pri(t @ (Ty::Nil | Ty::False | Ty::True)) => {
                Ok((tag_of(t).expect("a Lua type"), ValSrc::Imm(0)))
            }
            KVal::Pri(t) => Err(format!("snapshot {si}: primitive constant of type {t:?}")),
            KVal::Ptr(a, PtrKind::LClosure) => Ok((ctb(LUA_VLCL), ValSrc::Imm(a))),
            KVal::Ptr(a, PtrKind::Builtin) => Ok((LUA_VLCF, ValSrc::Imm(a))),
            KVal::Ptr(..) => Err(format!("snapshot {si}: pointer constant in a slot")),
        };
    }
    let (t, fl) = ir.it(r);
    let mut tag = tag_of(t).ok_or_else(|| format!("snapshot {si}: raw type {t:?} in a slot"))?;
    if fl & super::ir::F_ANYSTR != 0 {
        if !matches!(t, Ty::ShrStr | Ty::LngStr)
            || src_of(loc).is_none_or(|s| !matches!(s, ValSrc::Reg(_) | ValSrc::Spill(_)))
        {
            // (an unplaced value is "never used by a guard": the `usable` rule below)
            if loc != Loc::None {
                return Err(format!("snapshot {si}: dynamic string tag at {loc:?}"));
            }
        } else {
            tag = TAG_DYN_STR;
        }
    }
    match (src_of(loc), loc, t) {
        (Some(src), _, _) => Ok((tag, src)),
        (None, Loc::Const(c), _) => match ir.kv(c) {
            KVal::Int(v) => Ok((tag, ValSrc::Imm(v as u64))),
            KVal::Num(b) => Ok((tag, ValSrc::Imm(b))),
            _ => Err(format!("snapshot {si}: bad constant location")),
        },
        (None, Loc::None, Ty::Nil | Ty::False | Ty::True) => Ok((tag, ValSrc::Imm(0))),
        (None, Loc::None, _) => {
            *usable = false; // never used by a guard: the allocator left it unplaced
            Ok((tag, ValSrc::Imm(0)))
        }
        _ => Err(format!("snapshot {si}: bad location {loc:?}")),
    }
}

/// [`SnapHead::flags`]: the snapshot has sunk tables.
pub const HEAD_SUNK: u8 = 1;
/// [`SnapHead::flags`]: some slot is a dynamic number ([`TAG_DYN_NUM`]).
pub const HEAD_DYN: u8 = 2;
/// [`SnapHead::flags`]: some dynamic-number slot cannot be stored by an inline stub ([`dyn_slot_inline_ok`]).
pub const HEAD_DYN_GEN: u8 = 4;
/// [`SnapHead::flags`]: the snapshot restores no stack slot ([`ExitSnap::slots`] is empty).
pub const HEAD_NOSLOTS: u8 = 8;
/// Section 114D (stage X, `xdefer`): the head was resolved without the light scan: `gprs` and the other flags are not known (`usable` is):
/// [`Snaps::shape`] builds the description for them, [`Snaps::frame_side_ok`] needs only the head.
pub const HEAD_UNSCANNED: u8 = 16;

/// Section 111B-P (`lazyexit`): the part of an exit description that exists from the compile on: what the trace's code, its cells and
/// the stub decision need. The slot list and the sunk tables ([`ExitSnap`]) are built the first time something reads them
/// ([`Snaps::get`]).
#[derive(Clone, Debug)]
pub struct SnapHead {
    /// See [`ExitSnap::pc`].
    pub pc: u32,
    /// See [`ExitSnap::refund`].
    pub refund: i32,
    /// See [`ExitSnap::land`].
    pub land: Land,
    /// See [`ExitSnap::land_addr`].
    pub land_addr: u64,
    /// See [`ExitSnap::usable`].
    pub usable: bool,
    /// See [`ExitSnap::link_cell`].
    pub link_cell: u64,
    /// See [`ExitSnap::top`].
    pub top: Option<u16>,
    /// See [`ExitSnap::root_code`].
    pub root_code: *const u32,
    /// See [`ExitSnap::seg_shift`].
    pub seg_shift: u16,
    /// See [`ExitSnap::seg_pops`].
    pub seg_pops: u8,
    /// The frames of the snapshot: `(start, len)` in [`Snaps::frames`].
    fr: (u32, u8),
    /// The general registers the restore reads (slot payloads and kinds, sunk field values, sunk metatables).
    pub gprs: u16,
    /// `HEAD_*`.
    pub flags: u8,
}

/// The facts of a snapshot the stub decision and the link rules read, from a [`SnapHead`] or from a built [`ExitSnap`].
#[derive(Clone, Copy, Debug)]
pub struct SnapShape<'a> {
    /// See [`ExitSnap::usable`].
    pub usable: bool,
    /// See [`ExitSnap::frames`].
    pub frames: &'a [FrameRestore],
    /// See [`ExitSnap::top`].
    pub top: Option<u16>,
    /// See [`ExitSnap::link_cell`].
    pub link_cell: u64,
    /// See [`ExitSnap::seg_pops`].
    pub seg_pops: u8,
    /// See [`SnapHead::gprs`].
    pub gprs: u16,
    /// `HEAD_*`.
    pub flags: u8,
}

impl SnapHead {
    /// The snapshot restores no stack slot.
    pub fn no_slots(&self) -> bool {
        self.flags & HEAD_NOSLOTS != 0
    }

    /// Number of inlined frames.
    pub fn nframes(&self) -> usize {
        usize::from(self.fr.1)
    }

    /// [`ExitSnap::code_or`].
    pub fn code_or(&self, meta_root: *const u32) -> *const u32 {
        if self.root_code.is_null()
            || mutants::active("seg_root_code_stale")
            || (self.seg_pops == 0 && mutants::active("tailf0_code_by_pops"))
        {
            meta_root
        } else {
            self.root_code
        }
    }
}

impl SnapShape<'_> {
    /// The snapshot has sunk tables.
    pub fn sunk(&self) -> bool {
        self.flags & HEAD_SUNK != 0
    }

    /// [`ExitSnap::frames_plain`].
    pub fn frames_plain(&self) -> bool {
        self.usable
            && !self.frames.is_empty()
            && self.frames.iter().all(|f| f.nextra < 0)
            && self.top.is_none()
    }

    /// [`ExitSnap::frame_side_ok`].
    pub fn frame_side_ok(&self) -> bool {
        self.frames_plain() && self.link_cell == 0
    }

    /// [`frame_mat_ok`].
    pub fn frame_mat_ok(&self) -> bool {
        self.frame_side_ok() && !self.sunk() && self.frames.iter().all(|f| !f.mm)
    }

    /// [`frame_link_mat_ok`].
    pub fn frame_link_mat_ok(&self) -> bool {
        self.link_cell != 0
            && self.frames_plain()
            && !self.sunk()
            && self.frames.iter().all(|f| !f.mm)
    }

    /// [`sunk_stub_ok`].
    pub fn sunk_stub_ok(&self) -> bool {
        self.sunk()
            && self.frames.is_empty()
            && self.top.is_none()
            && self.usable
            && self.link_cell == 0
    }

    /// [`sunk_frame_stub_ok`].
    pub fn sunk_frame_stub_ok(&self) -> bool {
        self.sunk()
            && !self.frames.is_empty()
            && self.frames.iter().all(|f| f.nextra < 0 && !f.mm)
            && self.top.is_none()
            && self.usable
            && self.link_cell == 0
    }

    /// [`sunk_frame_stub_mm_ok`].
    pub fn sunk_frame_stub_mm_ok(&self) -> bool {
        self.sunk()
            && !self.frames.is_empty()
            && self.frames.iter().all(|f| f.nextra < 0)
            && self.frames.iter().any(|f| f.mm)
            && self.top.is_none()
            && self.usable
            && self.link_cell == 0
    }
}

/// The registers and flags of [`SnapHead`] of a built snapshot.
fn full_summary(s: &ExitSnap) -> (u16, u8) {
    let mut gprs = 0u16;
    let mut note = |src: ValSrc| {
        if let ValSrc::Reg(r) = src {
            gprs |= 1 << r;
        }
    };
    let mut flags = 0u8;
    for e in &s.slots {
        note(e.src);
        note(e.k);
        if e.tag == TAG_DYN_NUM {
            flags |= HEAD_DYN;
        }
        if !dyn_slot_inline_ok(e) {
            flags |= HEAD_DYN_GEN;
        }
    }
    for t in &s.sunk {
        for f in &t.fields {
            note(f.src);
        }
        if let Some((_, src)) = t.mt {
            note(src);
        }
    }
    if !s.sunk.is_empty() {
        flags |= HEAD_SUNK;
    }
    if s.slots.is_empty() {
        flags |= HEAD_NOSLOTS;
    }
    (gprs, flags)
}

impl ExitSnap {
    /// The facts the stub decision reads.
    pub fn shape(&self) -> SnapShape<'_> {
        let (gprs, flags) = full_summary(self);
        SnapShape {
            usable: self.usable,
            frames: &self.frames,
            top: self.top,
            link_cell: self.link_cell,
            seg_pops: self.seg_pops,
            gprs,
            flags,
        }
    }
}

/// Section 111B-P (`lazyexit`): the compact copy of what [`full_of`] reads of the IR and the allocation, kept with the installed trace: the
/// snapshot maps, their locations, the constants and the type / flags of every instruction.
pub struct LazySrc {
    k: Vec<KVal>,
    it: Vec<(Ty, u8)>,
    ents: Vec<SnapEntry>,
    locs: Vec<Loc>,
    /// Per snapshot: start in `ents`, start in `locs`, length.
    maps: Vec<(u32, u32, u16)>,
    homes: Vec<(u16, u16)>,
}

impl RefSrc for LazySrc {
    #[inline]
    fn kv(&self, r: Ref) -> KVal {
        self.k[usize::from(r) - 1]
    }
    #[inline]
    fn it(&self, r: Ref) -> (Ty, u8) {
        self.it[usize::from(r - REF_BIAS)]
    }
}

impl LazySrc {
    fn new(ir: &TraceIr, al: &Allocation) -> LazySrc {
        // (section 114D: the maps are one flat array already)
        let locs: Vec<Loc> = al.snap_locs.flat().to_vec();
        let maps = ir
            .snaps
            .iter()
            .enumerate()
            // (MUTANT `snaplocs_start_prev`: a map starts where the one before it starts: the descriptions built later read other locations)
            .map(|(k, s)| {
                let at = if k > 0 && mutants::active("snaplocs_start_prev") {
                    al.snap_locs.start(k - 1)
                } else {
                    al.snap_locs.start(k)
                };
                (s.map.0, at, s.map.1)
            })
            .collect();
        LazySrc {
            k: ir.k.clone(),
            it: ir.ins.iter().map(|i| (i.t, i.flags)).collect(),
            ents: ir.snapmap.clone(),
            locs,
            maps,
            homes: al.homes.clone(),
        }
    }

    fn of(&self, k: usize) -> (&[SnapEntry], &[Loc]) {
        let (e, l, n) = self.maps[k];
        let n = usize::from(n);
        (
            &self.ents[e as usize..e as usize + n],
            &self.locs[l as usize..l as usize + n],
        )
    }

    /// Bytes held.
    fn bytes(&self) -> usize {
        use std::mem::size_of;
        self.k.len() * size_of::<KVal>()
            + self.it.len() * size_of::<(Ty, u8)>()
            + self.ents.len() * size_of::<SnapEntry>()
            + self.locs.len() * size_of::<Loc>()
            + self.maps.len() * size_of::<(u32, u32, u16)>()
            + self.homes.len() * 4
    }
}

/// Section 136X.3: the data of a compile kept with the installed trace, as LuaJIT keeps the IR and the snapshots of every trace: the exit heads,
/// the exit descriptions, the stack-tag lists and the shape hash are made from it when something first needs them (not per snapshot at compile time).
pub struct TraceData {
    /// The compiled IR.
    pub ir: TraceIr,
    /// Its allocation.
    pub al: Allocation,
}

/// Section 136X.3: the lazy part of [`Snaps`] over [`TraceData`]: what the compile resolves for every snapshot is its landing address and its frames
/// (one lookup each); the head facts that need the entries (`usable`, the registers read, the flags), the descriptions and the stack-tag lists are
/// made at their first question.
struct Lazy3 {
    td: std::rc::Rc<TraceData>,
    /// Per snapshot: its landing address and its frames `(start, len)` in [`Snaps::frames`].
    lands: Vec<(u64, u32, u8)>,
    heads: Vec<std::cell::OnceCell<SnapHead>>,
    ents: std::cell::OnceCell<EntsSrc>,
    entry: Option<Box<[u8; 256]>>,
    lazy: bool,
    xdefer: bool,
    /// F2b: link cells set before the head was made.
    links: Vec<(u32, u64)>,
}

/// Section 111B-P (`lazyexit`): the exit descriptions of a trace. Every snapshot has its [`SnapHead`] from the compile on; its
/// [`ExitSnap`] (slot list, sunk tables) is built at the first [`Snaps::get`] / index from the compact source, or was built with the trace
/// (`lazyexit=0`, and the snapshots the light scan does not vouch for).
#[derive(Default)]
pub struct Snaps {
    heads: Vec<SnapHead>,
    /// The frames of every snapshot, in snapshot order (`SnapHead::fr`).
    frames: Vec<FrameRestore>,
    full: Vec<std::cell::OnceCell<Box<ExitSnap>>>,
    src: Option<Box<LazySrc>>,
    /// The sources of [`ExitSnap::ents`] (read when a description is built).
    ents: EntsSrc,
    /// Section 136X.3: the heads, descriptions and lists made from the kept compile data (`heads` is empty then).
    l3: Option<Box<Lazy3>>,
    /// Section 143F: the heads and descriptions of a v3 trace made from its kept snapshots (`heads` is empty then).
    v3: Option<Box<LazyV3>>,
}

/// Section 143F: what a v3 trace keeps for its exits (LuaJIT keeps the snapshots and the IR's register assignment, `snap_restoreval`): the
/// snapshot entries, the location and type of every instruction and the constants' bits; [`Snaps`] builds a snapshot's [`ExitSnap`] with
/// `build` at its first question (the exit handler's, a side trace's), not every one at compile time.
pub struct V3Exits {
    /// Per snapshot: the facts resolved at compile time.
    pub snaps: Vec<V3SnapX>,
    /// The v3 snapshot entries (`slot << 24 | flags | ref`), all snapshots in one array.
    pub ents: Vec<u32>,
    /// Per instruction (`ref - BIAS`): register (`0xFF` none), spill slot + 1 (0 none).
    pub reg: Vec<u8>,
    pub spill: Vec<u8>,
    /// The lowest constant ref; per ref from it (`ref - kbase`, constants and instructions): the type byte.
    pub kbase: u32,
    pub ty: Vec<u8>,
    /// Per constant (`ref - kbase`): its bits as the back end materialises them.
    pub kbits: Vec<u64>,
    /// Makes the description of snapshot `k` (link cell, frames).
    pub build: fn(&V3Exits, usize, u64, &[FrameRestore]) -> ExitSnap,
}

/// Section 143F: one snapshot of [`V3Exits`]: its entries `ents[ent .. ent + nent]`, pc, refund, landing and frames `(start, len)` in
/// [`Snaps::frames`].
#[derive(Clone, Copy, Debug)]
pub struct V3SnapX {
    pub ent: u32,
    pub nent: u16,
    pub pc: u32,
    pub refund: i32,
    pub land: Land,
    pub land_addr: u64,
    pub fr: (u32, u8),
    /// 143I: the `top` the exit sets (142C: a `B == 0` consumer) and the root frame's code behind a `RETF` / `TAILF` (0: the trace's root).
    pub top: Option<u16>,
    pub root_code: usize,
}

struct LazyV3 {
    x: V3Exits,
    heads: Vec<std::cell::OnceCell<SnapHead>>,
    /// F2b: link cells set before the description was made.
    links: Vec<(u32, u64)>,
}

/// Section 111B-P (`lazyexit`, diagnostics of `RUSTYNAIL_JIT_PHASECTR`): exit descriptions built with their trace (the light scan refused
/// them), exit descriptions of lazy containers, bytes of the compact sources, descriptions built later, bytes of the heads and the built
/// descriptions (both modes).
pub static LAZY_STATS: [std::sync::atomic::AtomicUsize; 5] = [
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
];

/// The bytes a built description holds (diagnostics: `LAZY_STATS[4]`).
fn full_bytes(s: &ExitSnap) -> usize {
    use std::mem::size_of;
    size_of::<ExitSnap>()
        + s.slots.capacity() * size_of::<SlotRestore>()
        + s.frames.capacity() * size_of::<FrameRestore>()
        + s.sunk
            .iter()
            .map(|t| size_of::<SunkTable>() + t.fields.capacity() * size_of::<SunkField>())
            .sum::<usize>()
}

/// Identifies a table at side-trace entry either by root-relative stack slot or by `KPTR` raw table address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SideTab {
    /// Table held in root-relative stack slot `slot` at side-trace entry.
    Slot(u16),
    /// Constant table address (`TOp::Kptr` of `Ty::Tab`).
    Kptr(u64),
    /// Wave 34: table loaded via `HLOAD(HREFK(FLOAD(Slot(parent), Node), #Raw:key_ptr))` with no intervening `HSTORE`.
    Field { parent: u16, key_ptr: u64 },
}

/// Sound parent-proven table facts holding at a side-trace entry snapshot (no intervening mutations).
#[derive(Clone, Debug, Default)]
pub struct SideMemFacts {
    /// Tables proven to have `metatable == NULL`.
    pub nomt: Vec<SideTab>,
    /// Tables proven to have `asize > max_idx` (`(tab, max_idx)`).
    pub asize: Vec<(SideTab, u32)>,
    /// Tables proven to have `lsizenode == ls` (`(tab, ls)`).
    pub lsizenode: Vec<(SideTab, u8)>,
    /// Tables proven to hold short-string key `key_ptr` at hash node `idx` (`(tab, key_ptr, idx)`).
    pub hrefk: Vec<(SideTab, u64, u32)>,
    /// Proven `ASTORE(KPTR(tab_ptr), idx, const)` with no intervening array mutation (`(tab_ptr, idx, ty, bits)`).
    pub astores: Vec<(u64, u32, Ty, u64)>,
    /// Proven absent-in-table + `mt[mt_key_ptr][key_ptr] == #LClosure:lcf_ptr` (`(tab, mt_key_ptr, key_ptr, lcf_ptr)`).
    pub mt_lcf: Vec<(SideTab, u64, u64, u64)>,
}

impl SideMemFacts {
    /// True when no parent table facts are present.
    pub fn is_empty(&self) -> bool {
        self.nomt.is_empty()
            && self.asize.is_empty()
            && self.lsizenode.is_empty()
            && self.hrefk.is_empty()
            && self.astores.is_empty()
            && self.mt_lcf.is_empty()
    }

    /// True when any fact targets a [`SideTab::Field`] (requires no intervening `HSTORE`).
    pub fn has_field_tab(&self) -> bool {
        let is_f = |st: &SideTab| matches!(st, SideTab::Field { .. });
        self.nomt.iter().any(is_f)
            || self.asize.iter().any(|(st, _)| is_f(st))
            || self.lsizenode.iter().any(|(st, _)| is_f(st))
            || self.hrefk.iter().any(|(st, _, _)| is_f(st))
            || self.mt_lcf.iter().any(|(st, _, _, _)| is_f(st))
    }
}

impl Snaps {
    /// Number of snapshots.
    pub fn len(&self) -> usize {
        if let Some(v) = &self.v3 {
            return v.x.snaps.len();
        }
        match &self.l3 {
            Some(l) => l.lands.len(),
            None => self.heads.len(),
        }
    }

    /// No snapshot.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The compile-time part of snapshot `k` (section 136X.3: made at its first question from the kept compile data).
    pub fn head(&self, k: usize) -> &SnapHead {
        if let Some(v) = &self.v3 {
            return v.heads[k].get_or_init(|| {
                let es = self.get(k).expect("v3 snapshot");
                head_of_full(es, v.x.snaps[k].fr)
            });
        }
        match &self.l3 {
            Some(l) => l.heads[k].get_or_init(|| self.make_head(l, k)),
            None => &self.heads[k],
        }
    }

    /// Section 136X.3: the landing address of snapshot `k` (no head made).
    pub fn land(&self, k: usize) -> u64 {
        if let Some(v) = &self.v3 {
            return v.x.snaps[k].land_addr;
        }
        match &self.l3 {
            Some(l) => l.lands[k].0,
            None => self.heads[k].land_addr,
        }
    }

    /// Section 136X.3: the inlined frame count of snapshot `k` (no head made).
    pub fn nframes(&self, k: usize) -> usize {
        if let Some(v) = &self.v3 {
            return usize::from(v.x.snaps[k].fr.1);
        }
        match &self.l3 {
            Some(l) => usize::from(l.lands[k].2),
            None => self.heads[k].nframes(),
        }
    }

    /// Section 136X.3: the pc of snapshot `k` (no head made).
    pub fn pc(&self, k: usize) -> u32 {
        if let Some(v) = &self.v3 {
            return v.x.snaps[k].pc;
        }
        match &self.l3 {
            Some(l) => l.td.ir.snaps[k].pc,
            None => self.heads[k].pc,
        }
    }

    /// Section 136X.3: the kept compile data (`None`: the descriptions were made from a copy or with the trace).
    pub fn data(&self) -> Option<&std::rc::Rc<TraceData>> {
        self.l3.as_ref().map(|l| &l.td)
    }

    /// The inlined frames of snapshot `k`, outermost first.
    pub fn frames_of(&self, k: usize) -> &[FrameRestore] {
        let (s, n) = match (&self.l3, &self.v3) {
            (Some(l), _) => (l.lands[k].1, l.lands[k].2),
            (None, Some(v)) => v.x.snaps[k].fr,
            (None, None) => self.heads[k].fr,
        };
        &self.frames[s as usize..s as usize + usize::from(n)]
    }

    /// The stub-decision facts of snapshot `k` (no build, except for a head resolved without the scan: section 114D, `xdefer`).
    pub fn shape(&self, k: usize) -> SnapShape<'_> {
        let h = self.head(k);
        if h.flags & HEAD_UNSCANNED != 0 {
            if let Some(es) = self.get(k) {
                let (gprs, flags) = full_summary(es);
                return SnapShape {
                    usable: es.usable,
                    frames: self.frames_of(k),
                    top: h.top,
                    link_cell: h.link_cell,
                    seg_pops: h.seg_pops,
                    gprs,
                    flags,
                };
            }
        }
        SnapShape {
            usable: h.usable,
            frames: self.frames_of(k),
            top: h.top,
            link_cell: h.link_cell,
            seg_pops: h.seg_pops,
            gprs: h.gprs,
            flags: h.flags,
        }
    }

    /// [`SnapShape::frame_side_ok`] of snapshot `k` from its head alone (section 114D: no description is built for it).
    pub fn frame_side_ok(&self, k: usize) -> bool {
        let fr = self.frames_of(k);
        if fr.is_empty() || !fr.iter().all(|f| f.nextra < 0) {
            return false;
        }
        if let Some(l) = &self.l3 {
            if l.td.ir.snaps[k].top != 0
                || l.links.iter().any(|&(sk, c)| sk as usize == k && c != 0)
            {
                return false;
            }
        }
        let h = self.head(k);
        h.usable && h.top.is_none() && h.link_cell == 0
    }

    /// Snapshot `k` restores no stack slot ([`SnapHead::no_slots`]; a head resolved without the scan builds the description).
    pub fn no_slots(&self, k: usize) -> bool {
        let h = self.head(k);
        if h.flags & HEAD_UNSCANNED != 0 {
            return self.get(k).is_some_and(|es| es.slots.is_empty());
        }
        h.no_slots()
    }

    /// Is the description of snapshot `k` built?
    pub fn built(&self, k: usize) -> bool {
        self.full.get(k).is_some_and(|c| c.get().is_some())
    }

    /// The description of snapshot `k`, built now if it was not.
    pub fn get(&self, k: usize) -> Option<&ExitSnap> {
        let cell = self.full.get(k)?;
        Some(cell.get_or_init(|| {
            if let Some(l) = self.l3.as_deref() {
                return Box::new(self.make_full(l, k));
            }
            if let Some(v) = self.v3.as_deref() {
                let link = v
                    .links
                    .iter()
                    .find(|e| e.0 as usize == k)
                    .map_or(0, |e| e.1);
                LAZY_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Box::new((v.x.build)(&v.x, k, link, self.frames_of(k)));
            }
            let src = self
                .src
                .as_deref()
                .expect("an unbuilt exit description has its source");
            let (ents, mut locs) = src.of(k);
            // (MUTANT `lzexit_stale_loc`: the description is built with the locations of the snapshot before it)
            if k > 0 && mutants::active("lzexit_stale_loc") {
                let prev = src.of(k - 1).1;
                if prev.len() == locs.len() {
                    locs = prev;
                }
            }
            let s = full_of(
                src,
                k,
                ents,
                locs,
                &src.homes,
                &self.heads[k],
                self.frames_of(k),
                self.ents.list(k),
            )
            // (the light scan vouched for every entry: `scan` refuses what `full_of` can refuse)
            .unwrap_or_else(|e| panic!("lazy exit description: {e}"));
            LAZY_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            LAZY_STATS[4].fetch_add(full_bytes(&s), std::sync::atomic::Ordering::Relaxed);
            Box::new(s)
        }))
    }

    /// F2b: the frame-link cell of snapshot `k`.
    pub fn set_link_cell(&mut self, k: usize, c: u64) {
        if let Some(v) = self.v3.as_deref_mut() {
            if let Some(h) = v.heads[k].get_mut() {
                h.link_cell = c;
            }
            v.links.retain(|e| e.0 as usize != k);
            v.links.push((k as u32, c));
        } else {
            self.set_link_cell_l3(k, c);
        }
        if let Some(s) = self.full[k].get_mut() {
            s.link_cell = c;
        }
    }

    fn set_link_cell_l3(&mut self, k: usize, c: u64) {
        match self.l3.as_deref_mut() {
            Some(l) => {
                if let Some(h) = l.heads[k].get_mut() {
                    h.link_cell = c;
                }
                l.links.retain(|e| e.0 as usize != k);
                l.links.push((k as u32, c));
            }
            None => self.heads[k].link_cell = c,
        }
    }

    /// Every description, built.
    pub fn into_full(self) -> Vec<ExitSnap> {
        for k in 0..self.len() {
            let _ = self.get(k);
        }
        self.full
            .into_iter()
            .map(|c| *c.into_inner().expect("built"))
            .collect()
    }

    /// The heads and the frames as text (`ccheck`; section 136X.3: every lazy head made).
    pub fn head_text(&self) -> String {
        if self.l3.is_some() || self.v3.is_some() {
            let hs: Vec<SnapHead> = (0..self.len()).map(|k| self.head(k).clone()).collect();
            return format!("{:?}{:?}", hs, self.frames);
        }
        format!("{:?}{:?}", self.heads, self.frames)
    }

    /// Section 136X.3: the head of snapshot `k` from the kept compile data (as [`build_snaps_x`] makes it: the light check or scan of the entries,
    /// or the description itself when neither vouches for them).
    fn make_head(&self, l: &Lazy3, k: usize) -> SnapHead {
        let (ir, al) = (&l.td.ir, &l.td.al);
        let s = &ir.snaps[k];
        let seg = ir.segs.get(usize::from(s.seg)).filter(|_| s.seg != 0);
        let mut h = SnapHead {
            pc: s.pc,
            refund: s.refund,
            land: s.land,
            land_addr: l.lands[k].0,
            usable: true,
            link_cell: l
                .links
                .iter()
                .find(|e| e.0 as usize == k)
                .map_or(0, |e| e.1),
            top: (s.top != 0).then(|| s.top - 1),
            root_code: seg.map_or(std::ptr::null(), |g| g.code as usize as *const u32),
            seg_shift: seg.map_or(0, |g| g.shift),
            seg_pops: seg.map_or(0, |g| g.pops),
            fr: (l.lands[k].1, l.lands[k].2),
            gprs: 0,
            flags: 0,
        };
        let entries = ir.snap_entries(k as u32);
        let locs = &al.snap_locs[k][..];
        if l.lazy && l.xdefer {
            let x = if mutants::active("xdefer_check_skip") {
                Some(true)
            } else if al.vouch.get(k) == Some(&1) {
                // (section 139: a map the fused pass vouched for is not checked again; debug builds check it, as `build_snaps_x` does:
                // the detector of MUTANT `xvouch_all` on the kept-data path)
                debug_assert_eq!(
                    xcheck(ir, entries, locs),
                    Some(true),
                    "vouched-for snapshot {k}"
                );
                Some(true)
            } else {
                xcheck(ir, entries, locs)
            };
            if let Some(usable) = x {
                h.usable = usable;
                h.flags = HEAD_UNSCANNED;
                #[cfg(debug_assertions)]
                {
                    // the check vouches for what the builder accepts, with the same `usable` (as in `build_snaps_x`)
                    let f = full_of(
                        ir,
                        k,
                        entries,
                        locs,
                        &al.homes,
                        &h,
                        self.frames_of(k),
                        self.ents_list(l, k),
                    )
                    .unwrap_or_else(|e| {
                        panic!("xdefer check accepted what the builder refuses: {e}")
                    });
                    assert_eq!(f.usable, h.usable, "xdefer check of snapshot {k}");
                }
                return h;
            }
        }
        let light = if l.lazy {
            scan(ir, entries, locs, &al.homes)
        } else {
            None
        };
        match light {
            Some(sc) => {
                h.usable = sc.usable;
                h.gprs = sc.gprs;
                h.flags = sc.flags;
            }
            None => {
                let ents0 = self.ents_list(l, k);
                let f = full_of(
                    ir,
                    k,
                    entries,
                    locs,
                    &al.homes,
                    &h,
                    self.frames_of(k),
                    ents0,
                )
                .unwrap_or_else(|e| panic!("lazy exit head: {e}"));
                let (g, fl) = full_summary(&f);
                h.usable = f.usable;
                h.gprs = g;
                h.flags = fl;
            }
        }
        h
    }

    /// Section 136X.3: the stack-tag list of snapshot `k` (the sources made at the first question).
    fn ents_list(&self, l: &Lazy3, k: usize) -> std::sync::Arc<[(u16, Ty)]> {
        l.ents
            .get_or_init(|| EntsSrc::new(&l.td.ir, l.entry.as_deref()))
            .list(k)
    }

    /// Section 136X.3: the description of snapshot `k` from the kept compile data.
    fn make_full(&self, l: &Lazy3, k: usize) -> ExitSnap {
        let (ir, al) = (&l.td.ir, &l.td.al);
        let entries = ir.snap_entries(k as u32);
        let mut locs = &al.snap_locs[k][..];
        // (MUTANT `lzexit_stale_loc`: the description is built with the locations of the snapshot before it)
        if k > 0 && mutants::active("lzexit_stale_loc") {
            let prev = &al.snap_locs[k - 1][..];
            if prev.len() == locs.len() {
                locs = prev;
            }
        }
        let h = self.head(k);
        let s = full_of(
            ir,
            k,
            entries,
            locs,
            &al.homes,
            h,
            self.frames_of(k),
            self.ents_list(l, k),
        )
        .unwrap_or_else(|e| panic!("lazy exit description: {e}"));
        LAZY_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        LAZY_STATS[4].fetch_add(full_bytes(&s), std::sync::atomic::Ordering::Relaxed);
        s
    }

    /// Extracts exact constant/`KPTR` slot values, parent-IR-ref alias groups, and proven table/memory facts for snapshot `k` when the trace kept its IR (`Lazy3`).
    pub fn side_facts(
        &self,
        k: usize,
        snap: &ExitSnap,
    ) -> Option<(Vec<(u16, Ty, u64)>, Vec<(u16, u16)>, SideMemFacts)> {
        let l = self.l3.as_deref()?;
        let ir = &l.td.ir;
        if k >= ir.snaps.len() {
            return None;
        }
        let entries = ir.snap_entries(k as u32);
        let mut consts: Vec<(u16, Ty, u64)> = Vec::new();
        let mut aliases: Vec<(u16, u16)> = Vec::new();
        let mut ref_groups: Vec<(Ref, u16)> = Vec::new();
        let mut next_gid = 0u16;
        let sload_root_safe = ir.segs.is_empty()
            && ir.rec_call.is_none()
            && ir.rec_ret.is_none()
            && snap.seg_pops == 0;
        // Collect `EQREF`-proven exact closure/builtin identities strictly dominating snapshot `k`.
        let first_snap_use = ir.ins.iter().position(|ins| {
            ins.flags & super::ir::F_GUARD != 0 && super::ir::aux_snap(ins.aux) as usize == k
        });
        let mut eqref_consts: Vec<(Ref, Ty, u64)> = Vec::new();
        if let Some(limit) = first_snap_use {
            for ins in &ir.ins[..limit] {
                if ins.op == TOp::Eqref && !TraceIr::is_ins(ins.b) {
                    let exact = match ir.kval(ins.b) {
                        KVal::Ptr(bits, PtrKind::LClosure) if ir.ty_of(ins.a) == Ty::Lcf => {
                            Some((Ty::Lcf, bits))
                        }
                        KVal::Ptr(bits, PtrKind::Builtin) if ir.ty_of(ins.a) == Ty::Lfn => {
                            Some((Ty::Lfn, bits))
                        }
                        _ => None,
                    };
                    if let Some((ty, bits)) = exact {
                        if !eqref_consts.iter().any(|&(r, _, _)| r == ins.a) {
                            eqref_consts.push((ins.a, ty, bits));
                        }
                    }
                }
            }
        }
        for (idx, e) in entries.iter().enumerate() {
            if e.r == NOREF
                || e.slot >= SNAP_PSEUDO
                || e.flags & (SNAP_NKIND | SNAP_SUNK_ANY | SNAP_NEG) != 0
            {
                continue;
            }
            if entries
                .get(idx + 1)
                .is_some_and(|nx| nx.flags & SNAP_NKIND != 0)
            {
                continue;
            }
            if !TraceIr::is_ins(e.r) {
                match ir.kval(e.r) {
                    KVal::Int(v) => consts.push((e.slot, Ty::Int, v as u64)),
                    KVal::Num(bits) => consts.push((e.slot, Ty::Num, bits)),
                    KVal::Pri(ty @ (Ty::Nil | Ty::False | Ty::True)) => {
                        consts.push((e.slot, ty, 0))
                    }
                    KVal::Ptr(bits, PtrKind::Builtin) => consts.push((e.slot, Ty::Lfn, bits)),
                    _ => {}
                }
                continue;
            }
            if let Some(&(_, ty, bits)) = eqref_consts.iter().find(|&&(r, _, _)| r == e.r) {
                consts.push((e.slot, ty, bits));
                continue;
            }
            let ins = ir.at(e.r);
            if ins.op == TOp::Kptr {
                if let KVal::Ptr(bits, _) = ir.kval(ins.a) {
                    if matches!(ins.t, Ty::Tab | Ty::Lcf | Ty::ShrStr | Ty::Lfn) {
                        consts.push((e.slot, ins.t, bits));
                        continue;
                    }
                }
            }
            if ins.flags & super::ir::F_DYN != 0 {
                continue;
            }
            let gid = match ref_groups.iter().find(|&&(r, _)| r == e.r) {
                Some(&(_, g)) => g,
                None => {
                    let g = next_gid;
                    next_gid = next_gid.saturating_add(1);
                    ref_groups.push((e.r, g));
                    // If `e.r` is an unmodified `SLOAD` of root slot `a` (proven untouched in `snap.ents`),
                    // slot `a` holds the same value at exit.
                    if sload_root_safe
                        && ins.op == TOp::Sload
                        && ins.a < SNAP_PSEUDO
                        && ins.a != e.slot
                        && snap.ents.iter().any(|&(sl, _)| sl == ins.a)
                        && !entries
                            .iter()
                            .any(|x| x.slot == ins.a && x.flags & (SNAP_NKIND | SNAP_SUNK_ANY) == 0)
                    {
                        aliases.push((ins.a, g));
                    }
                    g
                }
            };
            aliases.push((e.slot, gid));
        }
        let mut counts = vec![0u16; next_gid as usize];
        for &(_, g) in &aliases {
            counts[g as usize] = counts[g as usize].saturating_add(1);
        }
        aliases.retain(|&(_, g)| counts[g as usize] >= 2);

        // Extract sound table header / shape / constant-ASTORE / __index-method facts dominating snapshot `k`.
        let mut mem = SideMemFacts::default();
        if let Some(limit) = first_snap_use {
            let hdr_start = ir
                .loop_at
                .map(usize::from)
                .filter(|&la| {
                    la < limit
                        && !ir.ins[la..]
                            .iter()
                            .all(|i| super::opt_mem::header_safe(i.op))
                })
                .unwrap_or(0);
            let hval_start = ir
                .loop_at
                .map(usize::from)
                .filter(|&la| {
                    la < limit
                        && !ir.ins[la..]
                            .iter()
                            .all(|i| super::opt_mem::header_safe(i.op) && i.op != TOp::Hstore)
                })
                .unwrap_or(0);
            let astore_start = ir
                .loop_at
                .map(usize::from)
                .filter(|&la| la < limit)
                .unwrap_or(0);

            let last_hstore = ir.ins[hdr_start..limit]
                .iter()
                .rposition(|i| i.op == TOp::Hstore || !super::opt_mem::header_safe(i.op))
                .map_or(hdr_start, |p| hdr_start + p + 1);
            let tabs_of = |r: Ref| -> Vec<SideTab> {
                let mut out = Vec::new();
                if !TraceIr::is_ins(r) {
                    return out;
                }
                let ins = ir.at(r);
                if ins.op == TOp::Kptr && ins.t == Ty::Tab {
                    if let KVal::Ptr(addr, PtrKind::Raw) = ir.kval(ins.a) {
                        out.push(SideTab::Kptr(addr));
                    }
                }
                if sload_root_safe {
                    for (idx, e) in entries.iter().enumerate() {
                        if e.r == r
                            && e.slot < SNAP_PSEUDO
                            && e.flags & (SNAP_NKIND | SNAP_SUNK_ANY | SNAP_NEG) == 0
                            && !entries
                                .get(idx + 1)
                                .is_some_and(|nx| nx.flags & SNAP_NKIND != 0)
                        {
                            let st = SideTab::Slot(e.slot);
                            if !out.contains(&st) {
                                out.push(st);
                            }
                        }
                    }
                    if ins.op == TOp::Sload
                        && ins.a < SNAP_PSEUDO
                        && snap.ents.iter().any(|&(sl, _)| sl == ins.a)
                        && !entries
                            .iter()
                            .any(|x| x.slot == ins.a && x.flags & (SNAP_NKIND | SNAP_SUNK_ANY) == 0)
                    {
                        let st = SideTab::Slot(ins.a);
                        if !out.contains(&st) {
                            out.push(st);
                        }
                    }
                    // Wave 34: also recognize `HLOAD(HREFK(FLOAD(Slot(parent), Node), #Raw:key_ptr))`
                    // when no `HSTORE` lies between the load and the exit snapshot.
                    if ins.op == TOp::Hload
                        && ins.t == Ty::Tab
                        && usize::from(r - REF_BIAS) >= last_hstore
                        && TraceIr::is_ins(ins.a)
                    {
                        let hk = ir.at(ins.a);
                        if hk.op == TOp::Hrefk && !TraceIr::is_ins(hk.b) && TraceIr::is_ins(hk.a) {
                            if let KVal::Ptr(key_ptr, PtrKind::Raw) = ir.kval(hk.b) {
                                let fl = ir.at(hk.a);
                                if fl.op == TOp::Fload && fl.b == super::ir::Field::Node as Ref {
                                    let base = fl.a;
                                    for (idx, e) in entries.iter().enumerate() {
                                        if e.r == base
                                            && e.slot < SNAP_PSEUDO
                                            && e.flags & (SNAP_NKIND | SNAP_SUNK_ANY | SNAP_NEG)
                                                == 0
                                            && !entries
                                                .get(idx + 1)
                                                .is_some_and(|nx| nx.flags & SNAP_NKIND != 0)
                                        {
                                            let st = SideTab::Field {
                                                parent: e.slot,
                                                key_ptr,
                                            };
                                            if !out.contains(&st) {
                                                out.push(st);
                                            }
                                        }
                                    }
                                    if TraceIr::is_ins(base) {
                                        let bi = ir.at(base);
                                        if bi.op == TOp::Sload
                                            && bi.a < SNAP_PSEUDO
                                            && snap.ents.iter().any(|&(sl, _)| sl == bi.a)
                                            && !entries.iter().any(|x| {
                                                x.slot == bi.a
                                                    && x.flags & (SNAP_NKIND | SNAP_SUNK_ANY) == 0
                                            })
                                        {
                                            let st = SideTab::Field {
                                                parent: bi.a,
                                                key_ptr,
                                            };
                                            if !out.contains(&st) {
                                                out.push(st);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                out
            };

            let mut nomt_refs: Vec<Ref> = Vec::new();
            let mut asize_refs: Vec<(Ref, u32)> = Vec::new();
            let mut lsize_refs: Vec<(Ref, u8)> = Vec::new();
            let mut hrefk_refs: Vec<(Ref, u64, u32)> = Vec::new();
            let mut hmiss_refs: Vec<(Ref, u64)> = Vec::new();
            let mut mt_lcf_refs: Vec<(Ref, u64, u64, u64)> = Vec::new();
            let mut astores: Vec<(u64, u32, Ty, u64)> = Vec::new();

            for (pos, ins) in ir.ins[hdr_start..limit].iter().enumerate() {
                let abs = hdr_start + pos;
                if !super::opt_mem::header_safe(ins.op) {
                    nomt_refs.clear();
                    asize_refs.clear();
                    lsize_refs.clear();
                    hrefk_refs.clear();
                    hmiss_refs.clear();
                    mt_lcf_refs.clear();
                    astores.clear();
                    continue;
                }
                if ins.op == TOp::Hstore {
                    mt_lcf_refs.clear();
                }
                if abs >= astore_start && ins.op == TOp::Astore {
                    let mut handled = false;
                    if TraceIr::is_ins(ins.a) && ir.at(ins.a).op == TOp::Aref {
                        let aref = ir.at(ins.a);
                        if TraceIr::is_ins(aref.a) && ir.at(aref.a).op == TOp::Fload {
                            let fl = ir.at(aref.a);
                            if fl.b == super::ir::Field::Array as Ref
                                && TraceIr::is_ins(fl.a)
                                && ir.at(fl.a).op == TOp::Kptr
                                && ir.at(fl.a).t == Ty::Tab
                            {
                                if let (KVal::Ptr(tptr, PtrKind::Raw), Some(idx_v)) =
                                    (ir.kval(ir.at(fl.a).a), ir.as_int(aref.b))
                                {
                                    if let Ok(idx0) = u32::try_from(idx_v) {
                                        astores.retain(|&(p, i, _, _)| !(p == tptr && i == idx0));
                                        if !TraceIr::is_ins(ins.b) {
                                            match ir.kval(ins.b) {
                                                KVal::Int(v) => {
                                                    astores.push((tptr, idx0, Ty::Int, v as u64));
                                                }
                                                KVal::Num(bits) => {
                                                    astores.push((tptr, idx0, Ty::Num, bits));
                                                }
                                                KVal::Pri(
                                                    ty @ (Ty::Nil | Ty::False | Ty::True),
                                                ) => {
                                                    astores.push((tptr, idx0, ty, 0));
                                                }
                                                _ => {}
                                            }
                                        }
                                        handled = true;
                                    }
                                }
                            }
                        }
                    }
                    if !handled {
                        astores.clear();
                    }
                }
                if ins.op == TOp::Eq
                    && ins.flags & super::ir::F_GUARD != 0
                    && TraceIr::is_ins(ins.a)
                    && ir.at(ins.a).op == TOp::Fload
                {
                    let fl = ir.at(ins.a);
                    if fl.b == super::ir::Field::Metatable as Ref && ir.as_int(ins.b) == Some(0) {
                        if !nomt_refs.contains(&fl.a) {
                            nomt_refs.push(fl.a);
                        }
                    } else if fl.b == super::ir::Field::Lsizenode as Ref {
                        if let Some(ls) = ir.as_int(ins.b).and_then(|v| u8::try_from(v).ok()) {
                            if let Some(e) = lsize_refs.iter_mut().find(|e| e.0 == fl.a) {
                                e.1 = ls;
                            } else {
                                lsize_refs.push((fl.a, ls));
                            }
                        }
                    }
                } else if ins.op == TOp::Ult
                    && ins.flags & super::ir::F_GUARD != 0
                    && TraceIr::is_ins(ins.b)
                    && ir.at(ins.b).op == TOp::Fload
                    && ir.at(ins.b).b == super::ir::Field::Asize as Ref
                {
                    if let Some(idx0) = ir.as_int(ins.a).and_then(|v| u32::try_from(v).ok()) {
                        let t = ir.at(ins.b).a;
                        if let Some(e) = asize_refs.iter_mut().find(|e| e.0 == t) {
                            if idx0 > e.1 {
                                e.1 = idx0;
                            }
                        } else {
                            asize_refs.push((t, idx0));
                        }
                    }
                } else if ins.op == TOp::Hrefk
                    && ins.flags & super::ir::F_GUARD != 0
                    && TraceIr::is_ins(ins.a)
                    && ir.at(ins.a).op == TOp::Fload
                    && ir.at(ins.a).b == super::ir::Field::Node as Ref
                    && !TraceIr::is_ins(ins.b)
                {
                    if let KVal::Ptr(kptr, PtrKind::Raw) = ir.kval(ins.b) {
                        let t = ir.at(ins.a).a;
                        let nidx = super::ir::hrefk_idx(super::ir::aux_bits(ins.aux));
                        if !hrefk_refs
                            .iter()
                            .any(|&(r, k, i)| r == t && k == kptr && i == nidx)
                        {
                            hrefk_refs.push((t, kptr, nidx));
                        }
                    }
                } else if ins.op == TOp::Hmiss
                    && ins.flags & super::ir::F_GUARD != 0
                    && TraceIr::is_ins(ins.a)
                    && ir.at(ins.a).op == TOp::Fload
                    && ir.at(ins.a).b == super::ir::Field::Node as Ref
                    && !TraceIr::is_ins(ins.b)
                {
                    if let KVal::Ptr(kptr, PtrKind::Raw) = ir.kval(ins.b) {
                        let t = ir.at(ins.a).a;
                        if !hmiss_refs.contains(&(t, kptr)) {
                            hmiss_refs.push((t, kptr));
                        }
                    }
                } else if abs >= hval_start
                    && ins.op == TOp::Eqref
                    && ins.flags & super::ir::F_GUARD != 0
                    && TraceIr::is_ins(ins.a)
                    && !TraceIr::is_ins(ins.b)
                {
                    if let KVal::Ptr(lcf_ptr, PtrKind::LClosure) = ir.kval(ins.b) {
                        let h2 = ir.at(ins.a);
                        if h2.op == TOp::Hload
                            && h2.t == Ty::Lcf
                            && TraceIr::is_ins(h2.a)
                            && ir.at(h2.a).op == TOp::Hrefk
                            && !TraceIr::is_ins(ir.at(h2.a).b)
                        {
                            let hk2 = ir.at(h2.a);
                            if let KVal::Ptr(key_ptr, PtrKind::Raw) = ir.kval(hk2.b) {
                                if TraceIr::is_ins(hk2.a)
                                    && ir.at(hk2.a).op == TOp::Fload
                                    && ir.at(hk2.a).b == super::ir::Field::Node as Ref
                                    && TraceIr::is_ins(ir.at(hk2.a).a)
                                {
                                    let idx_tab = ir.at(ir.at(hk2.a).a);
                                    if idx_tab.op == TOp::Hload
                                        && idx_tab.t == Ty::Tab
                                        && TraceIr::is_ins(idx_tab.a)
                                        && ir.at(idx_tab.a).op == TOp::Hrefk
                                        && !TraceIr::is_ins(ir.at(idx_tab.a).b)
                                    {
                                        let hk1 = ir.at(idx_tab.a);
                                        if let KVal::Ptr(mt_key_ptr, PtrKind::Raw) = ir.kval(hk1.b)
                                        {
                                            if TraceIr::is_ins(hk1.a)
                                                && ir.at(hk1.a).op == TOp::Fload
                                                && ir.at(hk1.a).b == super::ir::Field::Node as Ref
                                                && TraceIr::is_ins(ir.at(hk1.a).a)
                                            {
                                                let mt = ir.at(ir.at(hk1.a).a);
                                                if mt.op == TOp::Fload
                                                    && mt.b == super::ir::Field::Metatable as Ref
                                                {
                                                    let t = mt.a;
                                                    let absent = hmiss_refs.contains(&(t, key_ptr))
                                                        || lsize_refs
                                                            .iter()
                                                            .find(|&&(r, _)| r == t)
                                                            .is_some_and(|&(_, ls)| {
                                                                ls <= 4
                                                                    && (0u32..(1u32 << ls)).all(
                                                                        |slot| {
                                                                            hrefk_refs.iter().any(
                                                                                |&(r, kp, ni)| {
                                                                                    r == t
                                                                                        && ni == slot
                                                                                        && kp != key_ptr
                                                                                },
                                                                            )
                                                                        },
                                                                    )
                                                            });
                                                    if absent
                                                        && !mt_lcf_refs.iter().any(
                                                            |&(r, mk, kp, _)| {
                                                                r == t
                                                                    && mk == mt_key_ptr
                                                                    && kp == key_ptr
                                                            },
                                                        )
                                                    {
                                                        mt_lcf_refs.push((
                                                            t, mt_key_ptr, key_ptr, lcf_ptr,
                                                        ));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            for r in nomt_refs {
                for st in tabs_of(r) {
                    if !mem.nomt.contains(&st) {
                        mem.nomt.push(st);
                    }
                }
            }
            for (r, idx0) in asize_refs {
                for st in tabs_of(r) {
                    if let Some(e) = mem.asize.iter_mut().find(|e| e.0 == st) {
                        if idx0 > e.1 {
                            e.1 = idx0;
                        }
                    } else {
                        mem.asize.push((st, idx0));
                    }
                }
            }
            for (r, ls) in lsize_refs {
                for st in tabs_of(r) {
                    if !mem.lsizenode.iter().any(|e| e.0 == st) {
                        mem.lsizenode.push((st, ls));
                    }
                }
            }
            for (r, kptr, nidx) in hrefk_refs {
                for st in tabs_of(r) {
                    if !mem
                        .hrefk
                        .iter()
                        .any(|&(t, kp, ni)| t == st && kp == kptr && ni == nidx)
                    {
                        mem.hrefk.push((st, kptr, nidx));
                    }
                }
            }
            for (r, mk, kp, lcf) in mt_lcf_refs {
                for st in tabs_of(r) {
                    if !mem
                        .mt_lcf
                        .iter()
                        .any(|&(t, m, k, _)| t == st && m == mk && k == kp)
                    {
                        mem.mt_lcf.push((st, mk, kp, lcf));
                    }
                }
            }
            mem.astores = astores;
        }
        Some((consts, aliases, mem))
    }

    /// Bytes of the compact source (0: every description was built with the trace).
    pub fn src_bytes(&self) -> usize {
        self.src.as_ref().map_or(0, |s| s.bytes())
    }
}

impl std::ops::Index<usize> for Snaps {
    type Output = ExitSnap;
    fn index(&self, k: usize) -> &ExitSnap {
        self.get(k).expect("snapshot index")
    }
}

impl FromIterator<ExitSnap> for Snaps {
    fn from_iter<I: IntoIterator<Item = ExitSnap>>(it: I) -> Snaps {
        Snaps::from(it.into_iter().collect::<Vec<_>>())
    }
}

impl From<Vec<ExitSnap>> for Snaps {
    fn from(v: Vec<ExitSnap>) -> Snaps {
        let mut frames = Vec::new();
        let mut heads = Vec::with_capacity(v.len());
        for s in &v {
            let fr = (frames.len() as u32, s.frames.len() as u8);
            frames.extend_from_slice(&s.frames);
            let (gprs, flags) = full_summary(s);
            heads.push(SnapHead {
                pc: s.pc,
                refund: s.refund,
                land: s.land,
                land_addr: s.land_addr,
                usable: s.usable,
                link_cell: s.link_cell,
                top: s.top,
                root_code: s.root_code,
                seg_shift: s.seg_shift,
                seg_pops: s.seg_pops,
                fr,
                gprs,
                flags,
            });
        }
        Snaps {
            heads,
            frames,
            full: v
                .into_iter()
                .map(|s| std::cell::OnceCell::from(Box::new(s)))
                .collect(),
            src: None,
            ents: EntsSrc::default(),
            l3: None,
            v3: None,
        }
    }
}

impl Snaps {
    /// Section 143F: the snapshots of a v3 trace over its kept data (`frames`: every snapshot's frames, `V3SnapX::fr` into it); nothing is
    /// built per snapshot until something asks.
    pub fn from_v3(x: V3Exits, frames: Vec<FrameRestore>) -> Snaps {
        let n = x.snaps.len();
        Snaps {
            heads: Vec::new(),
            frames,
            full: (0..n).map(|_| std::cell::OnceCell::new()).collect(),
            src: None,
            ents: EntsSrc::default(),
            l3: None,
            v3: Some(Box::new(LazyV3 {
                x,
                heads: (0..n).map(|_| std::cell::OnceCell::new()).collect(),
                links: Vec::new(),
            })),
        }
    }
}

/// Section 143F: the head of a built description (as [`Snaps::from`] makes them).
fn head_of_full(s: &ExitSnap, fr: (u32, u8)) -> SnapHead {
    let (gprs, flags) = full_summary(s);
    SnapHead {
        pc: s.pc,
        refund: s.refund,
        land: s.land,
        land_addr: s.land_addr,
        usable: s.usable,
        link_cell: s.link_cell,
        top: s.top,
        root_code: s.root_code,
        seg_shift: s.seg_shift,
        seg_pops: s.seg_pops,
        fr,
        gprs,
        flags,
    }
}

/// Section 136X.3: [`build_snaps_x`] over the kept compile data `td` (`lazyexit` and `xdefer` as there): per snapshot only the checks of the
/// frame window, the landing address and the frames; the heads, the descriptions and the stack-tag lists are made at their first question.
pub fn build_snaps_kept(
    td: &std::rc::Rc<TraceData>,
    res: &dyn Resolver,
    entry: Option<[u8; 256]>,
    lazy: bool,
    xdefer: bool,
) -> Result<(Snaps, Vec<ExitDesc>), String> {
    let (ir, al) = (&td.ir, &td.al);
    let n = ir.snaps.len();
    if al.snap_locs.len() != n {
        return Err("allocation does not match the snapshots".into());
    }
    let mut pt = super::phase::p0();
    let sites = site_classes(ir);
    pt = super::phase::p1(14, pt);
    let mut lands: Vec<(u64, u32, u8)> = Vec::with_capacity(n);
    let mut frames: Vec<FrameRestore> = Vec::new();
    let mut frame_start = 0usize;
    let mut prev: Option<(std::ops::Range<usize>, (u32, u8), ProtoKey)> = None;
    for (si, s) in ir.snaps.iter().enumerate() {
        let w = frame_start..frame_start + usize::from(s.nframes);
        frame_start = w.end;
        if w.end > ir.frames.len() || usize::from(s.nframes) > MAX_FRAMES {
            return Err(format!("snapshot {si}: bad frame window"));
        }
        if usize::from(s.frame) != usize::from(s.nframes) {
            return Err(format!("snapshot {si}: frame depth != nframes"));
        }
        let seg = ir.segs.get(usize::from(s.seg)).filter(|_| s.seg != 0);
        if s.seg != 0 && seg.is_none() {
            return Err(format!("snapshot {si}: segment {} does not exist", s.seg));
        }
        let mut key = seg.map_or(ir.head.0, |g| g.proto);
        if mutants::active("seg_land_proto_stale") {
            key = ir.head.0;
        }
        let fr = match &prev {
            Some((pw, pfr, pkey))
                if !w.is_empty() && ir.frames[pw.clone()] == ir.frames[w.clone()] =>
            {
                key = *pkey;
                *pfr
            }
            _ => {
                let fr = (frames.len() as u32, s.nframes);
                for l in &ir.frames[w.clone()] {
                    let p = res
                        .proto(l.proto)
                        .ok_or_else(|| format!("snapshot {si}: unknown callee proto"))?;
                    frames.push(FrameRestore {
                        func_slot: l.func_slot,
                        nresults: l.nresults,
                        call_pc: l.call_pc,
                        code: p.code,
                        k: p.k,
                        maxstack: p.maxstack,
                        tail: l.tail,
                        nextra: l.nextra,
                        mm: l.mm,
                    });
                    key = l.proto;
                }
                if !w.is_empty() {
                    prev = Some((w, fr, key));
                }
                fr
            }
        };
        let land_addr = res
            .land_addr(key, s.pc, s.land)
            .ok_or_else(|| format!("snapshot {si}: no landing label for pc {}", s.pc))?;
        lands.push((land_addr, fr.0, fr.1));
    }
    pt = super::phase::p1(16, pt);
    let pre = pre_roll_snaps(ir);
    let descs = (0..n)
        .map(|i| ExitDesc {
            snap: i as u32,
            site: sites[i],
            pre: pre[i],
        })
        .collect();
    super::phase::p1(18, pt);
    LAZY_STATS[1].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    Ok((
        Snaps {
            heads: Vec::new(),
            frames,
            full: (0..n).map(|_| std::cell::OnceCell::new()).collect(),
            src: None,
            ents: EntsSrc::default(),
            l3: Some(Box::new(Lazy3 {
                td: td.clone(),
                lands,
                heads: (0..n).map(|_| std::cell::OnceCell::new()).collect(),
                ents: std::cell::OnceCell::new(),
                entry: entry.map(Box::new),
                lazy,
                xdefer,
                links: Vec::new(),
            })),
            v3: None,
        },
        descs,
    ))
}

/// What the light scan of a snapshot's entries found ([`scan`]).
struct Scan {
    usable: bool,
    gprs: u16,
    flags: u8,
}

/// The checks of [`slot_value`] without its products: `false` when it might refuse the value (or needs a fact the scan does not model).
#[inline(always)]
fn scan_val<R: RefSrc>(ir: &R, r: Ref, loc: Loc, usable: &mut bool, gprs: &mut u16) -> bool {
    if TraceIr::is_const(r) {
        return matches!(
            ir.kv(r),
            KVal::Int(_)
                | KVal::Num(_)
                | KVal::Pri(Ty::Nil | Ty::False | Ty::True)
                | KVal::Ptr(_, PtrKind::LClosure | PtrKind::Builtin)
        );
    }
    let (t, fl) = ir.it(r);
    // (`tag_of(t)` is `None` exactly for the raw machine types)
    if matches!(t, Ty::I64 | Ty::P64 | Ty::U32) {
        return false;
    }
    if fl & super::ir::F_ANYSTR != 0
        && loc != Loc::None
        && (!matches!(t, Ty::ShrStr | Ty::LngStr) || !matches!(loc, Loc::G(_) | Loc::Spill(_)))
    {
        return false;
    }
    match loc {
        Loc::G(n) if n != 7 && usize::from(n) < NGPR => {
            // (MUTANT `lzexit_gprs_none`: the scan reports no register: the stub decision takes every scratch register for free)
            if !mutants::active("lzexit_gprs_none") {
                *gprs |= 1 << n;
            }
        }
        Loc::X(n) if usize::from(n) < NXMM => {}
        Loc::Spill(s) if usize::from(s) < super::NSPILL => {}
        Loc::Const(c) => return matches!(ir.kv(c), KVal::Int(_) | KVal::Num(_)),
        Loc::None => {
            if !matches!(t, Ty::Nil | Ty::False | Ty::True) {
                *usable = false;
            }
        }
        _ => return false,
    }
    true
}

/// Section 111B-P (`lazyexit`): the light pass over the entries of one snapshot: the head facts (`usable`, the registers read, sunk tables,
/// no slots) without building a restore entry. `None`: an entry [`full_of`] might refuse or that needs a fact the scan does not model (a
/// dynamic number, an odd constant or location, a malformed sunk group): the snapshot is built with the trace.
fn scan<R: RefSrc>(ir: &R, ents: &[SnapEntry], locs: &[Loc], homes: &[(u16, u16)]) -> Option<Scan> {
    let mut usable = true;
    let mut gprs = 0u16;
    let mut flags = HEAD_NOSLOTS;
    // a sunk table was seen; the entry before was a field key
    let (mut tab, mut keyed) = (false, false);
    for (k, (e, &loc)) in ents.iter().zip(locs).enumerate() {
        if e.r == NOREF {
            continue;
        }
        if e.flags & SNAP_NEG != 0 {
            // (section 154G: a negated integer entry is built with the trace)
            return None;
        }
        if e.flags & (SNAP_NKIND | SNAP_SUNK_ANY) != 0 {
            if e.flags & SNAP_NKIND != 0 {
                return None;
            }
            flags |= HEAD_SUNK;
            let was_keyed = std::mem::take(&mut keyed);
            let konst = TraceIr::is_const(e.r).then(|| ir.kv(e.r));
            if e.flags & SNAP_SUNK != 0 {
                if !matches!(konst, Some(KVal::Int(_))) {
                    return None;
                }
                tab = true;
            } else if e.flags & SNAP_SMT != 0 {
                if !scan_val(ir, e.r, loc, &mut usable, &mut gprs) || !tab {
                    return None;
                }
            } else if e.flags & SNAP_SALIAS != 0 {
                let Some(KVal::Int(first)) = konst else {
                    return None;
                };
                // (an alias names the slot of a table before it)
                if !ents[..k].iter().any(|p| {
                    p.r != NOREF
                        && p.flags & SNAP_NKIND == 0
                        && p.flags & SNAP_SUNK != 0
                        && i64::from(p.slot) == first
                }) {
                    return None;
                }
            } else if e.flags & SNAP_SFKEY != 0 {
                if !matches!(konst, Some(KVal::Ptr(..))) {
                    return None;
                }
                keyed = true;
            } else if !scan_val(ir, e.r, loc, &mut usable, &mut gprs) || !was_keyed || !tab {
                // (a value: its key is the entry before it)
                return None;
            }
            continue;
        }
        keyed = false;
        if let Loc::Spill(k) = loc {
            if let Some(h) = homes.iter().find(|h| h.0 == k) {
                if h.1 == e.slot {
                    continue;
                }
                tag_of(ref_ty(ir, e.r))?;
                flags &= !HEAD_NOSLOTS;
                continue;
            }
        }
        if !scan_val(ir, e.r, loc, &mut usable, &mut gprs) {
            return None;
        }
        flags &= !HEAD_NOSLOTS;
    }
    Some(Scan {
        usable,
        gprs,
        flags,
    })
}

/// Section 114D (stage X, `xdefer`): the check of a snapshot's entries that stands in for the light scan when the stub is decided at the first
/// exit: `Some(usable)` when [`full_of`] cannot refuse any entry (no dynamic number, no sunk group, no raw type, no dynamic string tag, plain
/// constants and locations), `None` otherwise (the snapshot takes the scan and the eager path as before).
#[inline]
fn xcheck<R: RefSrc>(ir: &R, ents: &[SnapEntry], locs: &[Loc]) -> Option<bool> {
    let mut usable = true;
    for (e, &loc) in ents.iter().zip(locs) {
        if e.r == NOREF {
            continue;
        }
        if e.flags & (SNAP_NKIND | SNAP_SUNK_ANY | SNAP_NEG) != 0 {
            return None;
        }
        if TraceIr::is_const(e.r) {
            if !matches!(
                ir.kv(e.r),
                KVal::Int(_)
                    | KVal::Num(_)
                    | KVal::Pri(Ty::Nil | Ty::False | Ty::True)
                    | KVal::Ptr(_, PtrKind::LClosure | PtrKind::Builtin)
            ) {
                return None;
            }
            continue;
        }
        let (t, fl) = ir.it(e.r);
        if matches!(t, Ty::I64 | Ty::P64 | Ty::U32) || fl & super::ir::F_ANYSTR != 0 {
            return None;
        }
        match loc {
            Loc::G(n) if n != 7 && usize::from(n) < NGPR => {}
            Loc::X(n) if usize::from(n) < NXMM => {}
            Loc::Spill(s) if usize::from(s) < super::NSPILL => {}
            Loc::Const(c) if matches!(ir.kv(c), KVal::Int(_) | KVal::Num(_)) => {}
            Loc::None => {
                if !matches!(t, Ty::Nil | Ty::False | Ty::True) {
                    usable = false;
                }
            }
            _ => return None,
        }
    }
    Some(usable)
}

/// Section 115D (stage 4): a constant entry [`xcheck`] accepts.
#[inline]
pub(crate) fn const_exit_ok(ir: &TraceIr, r: Ref) -> bool {
    matches!(
        ir.kval(r),
        KVal::Int(_)
            | KVal::Num(_)
            | KVal::Pri(Ty::Nil | Ty::False | Ty::True)
            | KVal::Ptr(_, PtrKind::LClosure | PtrKind::Builtin)
    )
}

/// The description of snapshot `si` from its entries `ents` at the locations `locs`; the head `h` gives the location-free part
/// (`usable` is computed here, `ents` copied from the head).
fn full_of<R: RefSrc>(
    ir: &R,
    si: usize,
    ents: &[SnapEntry],
    locs: &[Loc],
    homes: &[(u16, u16)],
    h: &SnapHead,
    frames: &[FrameRestore],
    ents0: std::sync::Arc<[(u16, Ty)]>,
) -> Result<ExitSnap, String> {
    let mut usable = true;
    let mut slots: Vec<SlotRestore> = Vec::with_capacity(ents.len());
    let mut sunk: Vec<SunkTable> = Vec::new();
    let mut pending_key: Option<u64> = None;
    let mut prev_field = false;
    for (e, &loc) in ents.iter().zip(locs) {
        if e.r == NOREF {
            continue;
        }
        if e.flags & SNAP_NKIND != 0 {
            // section 108.1: the kind of the dynamic number of the entry before (a stack slot, or the last field of the last sunk table)
            let (_, ksrc) = slot_value(ir, si, e.r, loc, &mut usable)?;
            let prev_is_field = prev_field;
            if prev_is_field {
                let f = sunk
                    .last_mut()
                    .and_then(|t| t.fields.last_mut())
                    .ok_or_else(|| format!("snapshot {si}: kind without a field"))?;
                if !matches!(f.src, ValSrc::Xmm(_) | ValSrc::Spill(_) | ValSrc::Imm(_)) {
                    return Err(format!("snapshot {si}: dynamic number at {:?}", f.src));
                }
                f.tag = TAG_DYN_NUM;
                f.k = ksrc;
            } else {
                let sl = slots
                    .last_mut()
                    .ok_or_else(|| format!("snapshot {si}: kind without a slot"))?;
                if !matches!(sl.src, ValSrc::Xmm(_) | ValSrc::Spill(_) | ValSrc::Imm(_)) {
                    return Err(format!("snapshot {si}: dynamic number at {:?}", sl.src));
                }
                sl.tag = TAG_DYN_NUM;
                sl.k = ksrc;
            }
            continue;
        }
        prev_field = e.flags & SNAP_SFVAL != 0;
        if e.flags & SNAP_SUNK_ANY != 0 {
            let int_of = |r: Ref| match TraceIr::is_const(r).then(|| ir.kv(r)) {
                Some(KVal::Int(v)) => Some(v),
                _ => None,
            };
            if e.flags & SNAP_SUNK != 0 {
                let v = int_of(e.r).ok_or_else(|| format!("snapshot {si}: bad sunk header"))?;
                sunk.push(SunkTable {
                    slot: e.slot,
                    b: (v & 0xFFFF) as u32,
                    c: ((v >> 16) & 0xFFFF) as u32,
                    fields: Vec::new(),
                    aliases: Vec::new(),
                    mt: None,
                    fast: false,
                    tpl: TplCell::default(),
                });
            } else if e.flags & SNAP_SMT != 0 {
                let (tag, src) = slot_value(ir, si, e.r, loc, &mut usable)?;
                sunk.last_mut()
                    .ok_or_else(|| format!("snapshot {si}: sunk metatable without table"))?
                    .mt = Some((tag, src));
            } else if e.flags & SNAP_SALIAS != 0 {
                let first = int_of(e.r).ok_or_else(|| format!("snapshot {si}: bad sunk alias"))?;
                let t = sunk
                    .iter_mut()
                    .find(|t| i64::from(t.slot) == first)
                    .ok_or_else(|| format!("snapshot {si}: alias of an unknown sunk table"))?;
                t.aliases.push(e.slot);
            } else if e.flags & SNAP_SFKEY != 0 {
                pending_key = match TraceIr::is_const(e.r).then(|| ir.kv(e.r)) {
                    Some(KVal::Ptr(a, _)) => Some(a),
                    _ => return Err(format!("snapshot {si}: bad sunk key")),
                };
            } else {
                let (tag, src) = slot_value(ir, si, e.r, loc, &mut usable)?;
                let key = pending_key
                    .take()
                    .ok_or_else(|| format!("snapshot {si}: sunk value without key"))?;
                sunk.last_mut()
                    .ok_or_else(|| format!("snapshot {si}: sunk field without table"))?
                    .fields
                    .push(SunkField {
                        key,
                        tag,
                        src,
                        k: ValSrc::Imm(0),
                    });
            }
            continue;
        }
        if e.flags & SNAP_NEG != 0 {
            // section 154G (`ivreduce`): the slot holds `0 - r` (an integer in a general register or a spill slot, or a constant)
            if e.slot >= SNAP_PSEUDO || e.flags & !SNAP_NEG != 0 || ref_ty(ir, e.r) != Ty::Int {
                return Err(format!("snapshot {si}: bad negated entry"));
            }
            let (_, src) = slot_value(ir, si, e.r, loc, &mut usable)?;
            let (tag, src) = match src {
                ValSrc::Imm(c) => (LUA_VNUMINT, ValSrc::Imm(c.wrapping_neg())),
                ValSrc::Reg(_) | ValSrc::Spill(_) => (TAG_NEG_INT, src),
                o => return Err(format!("snapshot {si}: negated entry at {o:?}")),
            };
            slots.push(SlotRestore {
                slot: e.slot,
                tag,
                src,
                func: false,
                dense: false,
                k: ValSrc::Imm(0),
            });
            continue;
        }
        let home = match loc {
            Loc::Spill(k) => homes.iter().find(|h| h.0 == k).map(|h| h.1),
            _ => None,
        };
        let (tag, src) = match home {
            Some(a) => {
                if a == e.slot {
                    continue; // (the slot holds the value already)
                }
                let t = ref_ty(ir, e.r);
                let tag =
                    tag_of(t).ok_or_else(|| format!("snapshot {si}: raw type {t:?} at a home"))?;
                (tag, ValSrc::Stack(a))
            }
            None => slot_value(ir, si, e.r, loc, &mut usable)?,
        };
        slots.push(SlotRestore {
            slot: e.slot,
            tag,
            src,
            func: e.flags & SNAP_FUNC != 0,
            dense: e.flags & SNAP_CARRY != 0,
            k: ValSrc::Imm(0),
        });
    }
    for t in &mut sunk {
        t.seal();
    }
    // a slot of a sunk table (or an alias) is written by the generic restore with a type the `SLOAD` did not see; the slots of
    // `slots` stay: their stack tag after the exit is the snapshot's (and the stub's store of it is redundant if equal)
    let ents = if sunk.is_empty() {
        ents0
    } else {
        let sunk_slot = |slot: u16| {
            sunk.iter()
                .any(|t| t.slot == slot || t.aliases.contains(&slot))
        };
        ents0
            .iter()
            .copied()
            .filter(|&(sl, _)| !sunk_slot(sl))
            .collect()
    };
    let (max_slot, simple_slots) = slot_restore_summary(&slots);
    let (fast_regs, fast_imms) = build_fast_slots(&slots, simple_slots);
    Ok(ExitSnap {
        pc: h.pc,
        slots,
        frames: frames.to_vec(),
        refund: h.refund,
        land: h.land,
        land_addr: h.land_addr,
        usable,
        sunk,
        link_cell: h.link_cell,
        top: h.top,
        root_code: h.root_code,
        seg_shift: h.seg_shift,
        seg_pops: h.seg_pops,
        ents,
        max_slot,
        simple_slots,
        fast_regs,
        fast_imms,
    })
}

/// Resolves every snapshot of `ir` with the locations of `al` (P5a's `snap_locs`). `Err` names the first problem
/// (an unresolvable prototype or label, a slot of a raw machine type, an inconsistent frame count).
pub fn build_exits(
    ir: &TraceIr,
    al: &Allocation,
    res: &dyn Resolver,
) -> Result<(Vec<ExitSnap>, Vec<ExitDesc>), String> {
    build_exits_ex(ir, al, res, None)
}

/// [`build_exits`] with the entry tags of a side trace's chain (G1, `guarddiet`; see [`entry_ents`]).
pub fn build_exits_ex(
    ir: &TraceIr,
    al: &Allocation,
    res: &dyn Resolver,
    entry: Option<[u8; 256]>,
) -> Result<(Vec<ExitSnap>, Vec<ExitDesc>), String> {
    let (s, d) = build_snaps(ir, al, res, entry, false)?;
    Ok((s.into_full(), d))
}

/// [`build_exits_ex`] as the container the trace keeps. `lazy` (section 111B-P, `lazyexit`): only the heads are resolved; the slot list
/// and the sunk tables of a snapshot are built when first read, from a compact copy of the maps, the locations and the constants.
pub fn build_snaps(
    ir: &TraceIr,
    al: &Allocation,
    res: &dyn Resolver,
    entry: Option<[u8; 256]>,
    lazy: bool,
) -> Result<(Snaps, Vec<ExitDesc>), String> {
    build_snaps_x(ir, al, res, entry, lazy, false)
}

/// [`build_snaps`]; `xdefer` (section 114D, stage X, with `lazy`): a snapshot whose entries [`xcheck`] vouches for gets its head without the light
/// scan ([`HEAD_UNSCANNED`]); its stub is decided at the first exit.
pub fn build_snaps_x(
    ir: &TraceIr,
    al: &Allocation,
    res: &dyn Resolver,
    entry: Option<[u8; 256]>,
    lazy: bool,
    xdefer: bool,
) -> Result<(Snaps, Vec<ExitDesc>), String> {
    let n = ir.snaps.len();
    if al.snap_locs.len() != n {
        return Err("allocation does not match the snapshots".into());
    }
    let mut pt = super::phase::p0();
    let sites = site_classes(ir);
    pt = super::phase::p1(14, pt);
    let ents = EntsSrc::new(ir, entry.as_ref());
    pt = super::phase::p1(15, pt);
    let mut heads: Vec<SnapHead> = Vec::with_capacity(n);
    let mut full: Vec<std::cell::OnceCell<Box<ExitSnap>>> = Vec::with_capacity(n);
    let mut frames: Vec<FrameRestore> = Vec::new();
    let mut pending = false;
    // (the windows of `frame_window`, accumulated: that function is linear in the snapshot index)
    let mut frame_start = 0usize;
    // the frames of the previous snapshot: `(window of ir.frames, range in frames, landing prototype)`; an equal chain shares the range
    let mut prev: Option<(std::ops::Range<usize>, (u32, u8), ProtoKey)> = None;
    for (si, s) in ir.snaps.iter().enumerate() {
        let w = frame_start..frame_start + usize::from(s.nframes);
        frame_start = w.end;
        if w.end > ir.frames.len() || usize::from(s.nframes) > MAX_FRAMES {
            return Err(format!("snapshot {si}: bad frame window"));
        }
        if usize::from(s.frame) != usize::from(s.nframes) {
            return Err(format!("snapshot {si}: frame depth != nframes"));
        }
        let seg = ir.segs.get(usize::from(s.seg)).filter(|_| s.seg != 0);
        if s.seg != 0 && seg.is_none() {
            return Err(format!("snapshot {si}: segment {} does not exist", s.seg));
        }
        let mut key = seg.map_or(ir.head.0, |g| g.proto);
        if mutants::active("seg_land_proto_stale") {
            key = ir.head.0;
        }
        let fr = match &prev {
            Some((pw, pfr, pkey))
                if !w.is_empty() && ir.frames[pw.clone()] == ir.frames[w.clone()] =>
            {
                key = *pkey;
                *pfr
            }
            _ => {
                let fr = (frames.len() as u32, s.nframes);
                for l in &ir.frames[w.clone()] {
                    let p = res
                        .proto(l.proto)
                        .ok_or_else(|| format!("snapshot {si}: unknown callee proto"))?;
                    frames.push(FrameRestore {
                        func_slot: l.func_slot,
                        nresults: l.nresults,
                        call_pc: l.call_pc,
                        code: p.code,
                        k: p.k,
                        maxstack: p.maxstack,
                        tail: l.tail,
                        nextra: l.nextra,
                        mm: l.mm,
                    });
                    key = l.proto;
                }
                if !w.is_empty() {
                    prev = Some((w, fr, key));
                }
                fr
            }
        };
        let land_addr = res
            .land_addr(key, s.pc, s.land)
            .ok_or_else(|| format!("snapshot {si}: no landing label for pc {}", s.pc))?;
        let mut h = SnapHead {
            pc: s.pc,
            refund: s.refund,
            land: s.land,
            land_addr,
            usable: true,
            link_cell: 0,
            top: (s.top != 0).then(|| s.top - 1),
            root_code: seg.map_or(std::ptr::null(), |g| g.code as usize as *const u32),
            seg_shift: seg.map_or(0, |g| g.shift),
            seg_pops: seg.map_or(0, |g| g.pops),
            fr,
            gprs: 0,
            flags: 0,
        };
        let entries = ir.snap_entries(si as u32);
        let locs = &al.snap_locs[si][..];
        let fs = &frames[fr.0 as usize..fr.0 as usize + usize::from(fr.1)];
        if lazy && xdefer {
            // (MUTANT `xdefer_check_skip`: every snapshot is vouched for without the check: an entry the builder refuses fails at the exit)
            // (section 115D, stage 4: a map the fused pass vouched for is not checked again; debug builds check it)
            let x = if mutants::active("xdefer_check_skip") {
                Some(true)
            } else if al.vouch.get(si) == Some(&1) {
                debug_assert_eq!(
                    xcheck(ir, entries, locs),
                    Some(true),
                    "vouched-for snapshot {si}"
                );
                Some(true)
            } else {
                xcheck(ir, entries, locs)
            };
            if let Some(usable) = x {
                h.usable = usable;
                h.flags = HEAD_UNSCANNED;
                #[cfg(debug_assertions)]
                {
                    // the check vouches for what the builder accepts, with the same `usable`
                    let f = full_of(ir, si, entries, locs, &al.homes, &h, fs, ents.list(si))
                        .unwrap_or_else(|e| {
                            panic!("xdefer check accepted what the builder refuses: {e}")
                        });
                    assert_eq!(f.usable, h.usable, "xdefer check of snapshot {si}");
                }
                pending = true;
                full.push(std::cell::OnceCell::new());
                heads.push(h);
                continue;
            }
        }
        let light = if lazy {
            scan(ir, entries, locs, &al.homes)
        } else {
            None
        };
        match light {
            Some(sc) => {
                h.usable = sc.usable;
                h.gprs = sc.gprs;
                h.flags = sc.flags;
                #[cfg(debug_assertions)]
                {
                    // the scan and the builder agree on every head fact (and the builder accepts what the scan vouched for)
                    let f = full_of(ir, si, entries, locs, &al.homes, &h, fs, ents.list(si))
                        .unwrap_or_else(|e| {
                            panic!("lazy scan accepted what the builder refuses: {e}")
                        });
                    let (g, fl) = full_summary(&f);
                    assert_eq!(
                        (f.usable, g, fl),
                        (h.usable, h.gprs, h.flags),
                        "lazy scan of snapshot {si}"
                    );
                }
                pending = true;
                full.push(std::cell::OnceCell::new());
            }
            None => {
                let f = full_of(ir, si, entries, locs, &al.homes, &h, fs, ents.list(si))?;
                let (g, fl) = full_summary(&f);
                h.usable = f.usable;
                h.gprs = g;
                h.flags = fl;
                LAZY_STATS[4].fetch_add(full_bytes(&f), std::sync::atomic::Ordering::Relaxed);
                full.push(std::cell::OnceCell::from(Box::new(f)));
            }
        }
        heads.push(h);
    }
    pt = super::phase::p1(16, pt);
    let pre = pre_roll_snaps(ir);
    let descs = (0..n)
        .map(|i| ExitDesc {
            snap: i as u32,
            site: sites[i],
            pre: pre[i],
        })
        .collect();
    pt = super::phase::p1(18, pt);
    let src = pending.then(|| Box::new(LazySrc::new(ir, al)));
    super::phase::p1(17, pt);
    LAZY_STATS[4].fetch_add(
        n * std::mem::size_of::<SnapHead>() + frames.len() * std::mem::size_of::<FrameRestore>(),
        std::sync::atomic::Ordering::Relaxed,
    );
    if lazy {
        LAZY_STATS[1].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        LAZY_STATS[0].fetch_add(
            full.iter().filter(|c| c.get().is_some()).count(),
            std::sync::atomic::Ordering::Relaxed,
        );
        LAZY_STATS[2].fetch_add(
            src.as_ref().map_or(0, |s| s.bytes()),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    Ok((
        Snaps {
            heads,
            frames,
            full,
            src,
            ents,
            l3: None,
            v3: None,
        },
        descs,
    ))
}

// ---- machine-code contracts -------------------------------------------------------------------------------------

fn area_m(off: usize) -> M {
    M {
        base: Base::Cnt,
        off: exit_area::FROM_R15 + off as i32,
    }
}

/// What the shared exit routine needs to know about the runtime.
#[derive(Clone, Copy, Debug)]
pub struct SharedExitEnv {
    /// Address of [`jit_tr_exit`].
    pub handler: u64,
    /// Offset of the stack data pointer inside the `Thread` (`ReloadFrame`).
    pub stack_off: i32,
    /// S1 (`lazystub`): the routine has the resume path of the deferred stubs (the handler returns [`EXIT_RESUME`]: every register is reloaded from the
    /// area and the routine jumps to `args[0]`, the stub the handler has just assembled).
    pub resume: bool,
}

/// S1 (`lazystub`): the result of [`jit_tr_exit`] that sends the shared exit routine to its resume path (0 = landed, 1 = memory error).
pub const EXIT_RESUME: u32 = 2;

/// Appends the shared exit routine (5.6) to `p` and returns its label. Entry state: `r12` thread, `r13` root frame,
/// `r15` budget word, `trace_id` / `exitno` stored, every `V` / `X` register as the trace left it (`V7` is dead).
/// Exit: `JmpR` to `ExitArea.args[0]` with `r13`, `rbx`, `r14` set for `thread.ci`.
pub fn append_shared_exit(p: &mut Program, env: &SharedExitEnv) -> L {
    let l = p.label();
    p.push(Op::Bind(l));
    for v in 0..NGPR as u8 {
        if v != 7 {
            p.push(Op::St {
                w: W::B8,
                m: area_m(exit_area::GPR + 8 * usize::from(v)),
                src: Src::V(v),
            });
        }
    }
    for x in 0..NXMM as u8 {
        p.push(Op::StF {
            m: area_m(exit_area::XMM + 8 * usize::from(x)),
            src: x,
        });
    }
    p.push(Op::CallH {
        f: env.handler,
        a: 0,
        b: 0,
    });
    // S1: the handler assembled the deferred stub of this exit and restored nothing: continue in the stub with the registers of the exit
    let resume = env.resume.then(|| p.label());
    if let Some(r) = resume {
        p.push(Op::Br {
            cc: Cc::Eq,
            a: 0,
            b: Src::Imm(EXIT_RESUME as i32),
            to: r,
        });
    }
    // F8 (TR29.3): a non-zero result (V0) = the handler recorded a memory error (a sunk table could not be allocated
    // while materialising): leave compiled code with `JitExit::Error`; the frame was restored by the handler
    let err = p.label();
    p.push(Op::Br {
        cc: Cc::Ne,
        a: 0,
        b: Src::Imm(0),
        to: err,
    });
    p.push(Op::Ld {
        dst: 1,
        w: W::B8,
        m: M {
            base: Base::Thread,
            off: thr::CI as i32,
        },
    });
    p.push(Op::SetCi(1));
    p.push(Op::ReloadFrame {
        stack_off: env.stack_off,
    });
    p.push(Op::Ld {
        dst: 2,
        w: W::B8,
        m: M {
            base: Base::Reg(1),
            off: ci::KCACHE as i32,
        },
    });
    p.push(Op::SetK(2));
    p.push(Op::Ld {
        dst: 3,
        w: W::B8,
        m: area_m(exit_area::ARGS),
    });
    // F2a: landing address 0 = leave compiled code for the interpreter at `savedpc` (the handler started a side
    // recording there, `ci.trap` is set); the restore has put the frame in the state tier 1 leaves it in
    let go = p.label();
    p.push(Op::Br {
        cc: Cc::Ne,
        a: 3,
        b: Src::Imm(0),
        to: go,
    });
    p.push(Op::Ret(JitExit::Continue as u32));
    p.push(Op::Bind(go));
    p.push(Op::JmpR(3));
    p.push(Op::Bind(err));
    p.push(Op::Ret(JitExit::Error as u32));
    if let Some(r) = resume {
        // (the pinned registers are as at the exit: the handler is a C call, and it restored nothing)
        p.push(Op::Bind(r));
        for v in 0..NGPR as u8 {
            if v != 7 && !(v == 8 && mutants::active("lazystub_resume_v8")) {
                p.push(Op::Ld {
                    dst: v,
                    w: W::B8,
                    m: area_m(exit_area::GPR + 8 * usize::from(v)),
                });
            }
        }
        if !mutants::active("lazystub_resume_xmm") {
            for x in 0..NXMM as u8 {
                p.push(Op::LdF {
                    dst: x,
                    m: area_m(exit_area::XMM + 8 * usize::from(x)),
                });
            }
        }
        p.push(Op::Ld {
            dst: 7,
            w: W::B8,
            m: area_m(exit_area::ARGS),
        });
        // (not a jump out of compiled code: `r14` keeps the value of the exit)
        p.push(super::asm::KEEP_R14);
        p.push(Op::JmpR(7));
    }
    l
}

/// Bit 31 of `ExitArea.exitno`: the exit is an *entry check* failure (3.3). The inline twin of an entry stub runs the
/// `jit_tr_entry_fail` threshold test itself; the generic twin sets this bit so that [`exit_entry`] runs it
/// (`cache::entry_fail_hot_id`) after counting the exit, which is what keeps the flush working in `generic_only` mode
/// and after the hot divert.
pub const EXIT_ENTRY: u32 = 1 << 31;

/// Bit 30 of `ExitArea.exitno` (P-L): the exit is a *poll* exit (the trace saw `state::TRACE_POLL` set at its loop head
/// or link). The handler restores the snapshot like any exit but does not count it, clears the poll word and leaves
/// compiled code for the interpreter at the snapshot's pc with `ci.trap = 1`, so that the interpreter looks at
/// `INTERRUPT` and the hooks (landing address 0, as for a side recording).
pub const EXIT_POLL: u32 = 1 << 30;

/// Bit 29 of `ExitArea.exitno` (S4): the exit is a *shape guard* (`HSHAPE`) miss: the cold path of the guard stored the node vector (`args[1]`) and its `lsizenode`
/// (`args[2]`) and went through the generic stub. The handler fills the slot when it is 0 (`shape::fill_node`: the table's id was not computed yet, the next entry passes
/// the guard), restores the snapshot like any exit and does NOT count it towards hotness (no side trace forms on a shape guard); the shape misses of a trace are counted
/// separately (`cache::shape_miss`) and demote the family to a recording without shape guards.
pub const EXIT_SHAPE: u32 = 1 << 29;

/// Bit 28 of `ExitArea.exitno` (S1, `lazystub`): the generic stub of a *deferred* exit (its stub is assembled at the first exit, see
/// [`asm::assemble_deferred`](super::asm::assemble_deferred)). [`jit_tr_exit`] assembles the stub if it does not exist yet, patches the branches to
/// it and resumes in it ([`EXIT_RESUME`]); a stub that exists but could not be patched in is resumed in again; one that could not be assembled leaves the
/// exit to the handler as an untagged one (the bit is cleared).
pub const EXIT_DEFER: u32 = 1 << 28;

/// Every flag bit of `ExitArea.exitno`.
pub const EXIT_FLAGS: u32 = EXIT_ENTRY | EXIT_POLL | EXIT_SHAPE | EXIT_DEFER;

/// The two stores of a generic stub, as `(offset in the ExitArea, width)`: `trace_id` then `exitno`, both `B4`.
pub const GENERIC_STUB_STORES: [(usize, W); 2] =
    [(exit_area::TRACE_ID, W::B4), (exit_area::EXITNO, W::B4)];

/// The generic stub of exit `exitno` of trace `trace_id` (`TrId::slot`): `St B4 trace_id; St B4 exitno; Mov V7,
/// shared; JmpR V7` (7.6). Nothing else is needed: the budget and every register are handled by the shared routine
/// and the handler.
pub fn generic_stub_ops(trace_id: u32, exitno: u32, shared: u64) -> [Op; 4] {
    [
        Op::St {
            w: W::B4,
            m: area_m(GENERIC_STUB_STORES[0].0),
            src: Src::Imm(trace_id as i32),
        },
        Op::St {
            w: W::B4,
            m: area_m(GENERIC_STUB_STORES[1].0),
            src: Src::Imm(exitno as i32),
        },
        Op::Mov(7, shared),
        Op::JmpR(7),
    ]
}

/// The inline stub of a frameless snapshot (7.6): for each slot `St B8 tag; St B8 payload`, the budget `vb + refund`
/// (through `V7`), `Mov V7, land; JmpR V7`. `vb` is where the budget register is at the guard (`Loc::None`: the budget
/// word already holds it). The exit counter increment is the assembler's (it needs a register that is dead at this exit).
pub fn inline_stub_ops(s: &ExitSnap, vb: Loc) -> Vec<Op> {
    inline_stub_ops_via(s, vb, None)
}

thread_local! {
    /// Section 108.1: the label counter of the program the stub ops go into (`Program::nlabels`), while [`with_stub_labels`] runs.
    static STUB_LABELS: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Section 108.1: runs `f` (which builds inline stub ops) with the label counter `n` of the program the ops go into: a dynamic-number store
/// branches on its kind (labels from `n`, which is updated).
pub fn with_stub_labels<T>(n: &mut u32, f: impl FnOnce() -> T) -> T {
    let saved = STUB_LABELS.with(|c| c.replace(Some(*n)));
    let r = f();
    *n = STUB_LABELS
        .with(|c| c.replace(saved))
        .expect("label counter");
    r
}

fn stub_label() -> L {
    STUB_LABELS.with(|c| {
        let n = c
            .get()
            .expect("a dynamic-number store in an inline stub built without `with_stub_labels`");
        c.set(Some(n + 1));
        n
    })
}

/// Section 108.1: may the inline stub store the dynamic-number entry `e`? The float in a double register (or a constant): the integer kind
/// converts it with `cvttsd2si` (the stub has no free double register to load a spilled one into).
pub fn dyn_slot_inline_ok(e: &SlotRestore) -> bool {
    e.tag != TAG_DYN_NUM
        || (matches!(e.src, ValSrc::Xmm(_) | ValSrc::Imm(_))
            && matches!(e.k, ValSrc::Reg(_) | ValSrc::Spill(_) | ValSrc::Imm(_)))
}

/// Section 111B.7 (`topstub`): may an inline stub restore this snapshot although it carries `top`? Frameless (the root frame's `CallInfo` is
/// the current one and `top` is relative to its base), no pop before it, nothing sunk, no link.
pub fn top_stub_ok(s: &ExitSnap) -> bool {
    s.top.is_some()
        && s.frames.is_empty()
        && s.sunk.is_empty()
        && s.seg_pops == 0
        && s.usable
        && s.link_cell == 0
}

/// [`inline_stub_ops`] whose final jump goes through the exit cell at the absolute address `cell` (F2a, TR8): `Mov V7,
/// cell; Ld V7, [V7]; JmpR V7`. The cell holds the tier-1 landing address of `s` until a side trace is attached.
pub fn inline_stub_ops_via(s: &ExitSnap, vb: Loc, cell: Option<u64>) -> Vec<Op> {
    inline_stub_ops_slots(s, &s.slots, vb, cell)
}

/// [`inline_stub_ops_via`] for the slot stores `slots` instead of `s.slots` (the head / tail split of a stub without cloning the snapshot).
pub fn inline_stub_ops_slots(
    s: &ExitSnap,
    slots: &[SlotRestore],
    vb: Loc,
    cell: Option<u64>,
) -> Vec<Op> {
    assert!(
        (s.frames.is_empty() || s.frames_plain()) && s.usable,
        "inline stubs are frameless (or S1 frame-cell stubs, or N3b frame-link stubs)"
    );
    assert!(vb_valid(vb), "budget register location {vb:?} (P4c)");
    let mut v = Vec::new();
    for e in slots {
        let fm = |off: i32| M {
            base: Base::Frame,
            off: i32::from(e.slot) * 16 + off,
        };
        // the whole 8-byte tag word, as `restore` writes it (the upper bytes are zero: `tag` is below 0x100)
        if e.tag == TAG_NEG_INT {
            // section 154G: the integer `0 - ne`
            v.push(Op::St {
                w: W::B8,
                m: fm(0),
                src: Src::Imm(i32::from(LUA_VNUMINT)),
            });
            match e.src {
                ValSrc::Reg(r) => v.push(Op::MovR(7, r)),
                ValSrc::Spill(k) => v.push(Op::Ld {
                    dst: 7,
                    w: W::B8,
                    m: area_m(exit_area::SPILL + 8 * usize::from(k)),
                }),
                _ => unreachable!("a negated entry is a register or a spill slot"),
            }
            if !mutants::active("ivr_stub_no_neg") {
                v.push(Op::Neg(7));
            }
            v.push(Op::St {
                w: W::B8,
                m: fm(8),
                src: Src::V(7),
            });
            continue;
        }
        if e.tag == TAG_DYN_NUM {
            // section 108.1: kind 1 stores the integer conversion of the float, kind 0 the float
            let (li, ld) = (stub_label(), stub_label());
            match e.k {
                ValSrc::Reg(r) => v.push(Op::MovR(7, r)),
                ValSrc::Spill(k) => v.push(Op::Ld {
                    dst: 7,
                    w: W::B8,
                    m: area_m(exit_area::SPILL + 8 * usize::from(k)),
                }),
                ValSrc::Imm(c) => v.push(Op::Mov(7, c)),
                _ => unreachable!("checked by dyn_slot_inline_ok"),
            }
            v.push(Op::Br {
                cc: Cc::Ne,
                a: 7,
                b: Src::Imm(0),
                to: li,
            });
            v.push(Op::St {
                w: W::B8,
                m: fm(0),
                src: Src::Imm(i32::from(LUA_VNUMFLT)),
            });
            match e.src {
                ValSrc::Xmm(x) => v.push(Op::StF { m: fm(8), src: x }),
                ValSrc::Imm(c) => {
                    v.push(Op::Mov(7, c));
                    v.push(Op::St {
                        w: W::B8,
                        m: fm(8),
                        src: Src::V(7),
                    });
                }
                _ => unreachable!("checked by dyn_slot_inline_ok"),
            }
            v.push(Op::Jmp(ld));
            v.push(Op::Bind(li));
            v.push(Op::St {
                w: W::B8,
                m: fm(0),
                src: Src::Imm(i32::from(LUA_VNUMINT)),
            });
            match e.src {
                ValSrc::Xmm(x) => {
                    let lz = stub_label();
                    v.push(Op::F2IFloor {
                        dst: 7,
                        src: x,
                        to: lz,
                    });
                    v.push(Op::Bind(lz));
                }
                ValSrc::Imm(c) => v.push(Op::Mov(7, f64::from_bits(c) as i64 as u64)),
                _ => unreachable!("checked by dyn_slot_inline_ok"),
            }
            v.push(Op::St {
                w: W::B8,
                m: fm(8),
                src: Src::V(7),
            });
            v.push(Op::Bind(ld));
            continue;
        }
        if tag_store_redundant(s, e) {
            // the stack already holds exactly this tag (see `tag_store_redundant`)
        } else if e.tag == TAG_DYN_STR {
            // N5: the variant of the string is read from its header: `tag = tt | ctb`
            match e.src {
                ValSrc::Reg(r) => v.push(Op::Ld {
                    dst: 7,
                    w: W::B1,
                    m: M {
                        base: Base::Reg(r),
                        off: rn_core::jit_layout::string::TT as i32,
                    },
                }),
                ValSrc::Spill(k) => {
                    v.push(Op::Ld {
                        dst: 7,
                        w: W::B8,
                        m: area_m(exit_area::SPILL + 8 * usize::from(k)),
                    });
                    v.push(Op::Ld {
                        dst: 7,
                        w: W::B1,
                        m: M {
                            base: Base::Reg(7),
                            off: rn_core::jit_layout::string::TT as i32,
                        },
                    });
                }
                // (a home is never a dynamic string: its `SLOAD` has a static type)
                _ => unreachable!("dynamic string tag without a register or spill source"),
            }
            v.push(Op::Or(7, Src::Imm(i32::from(BIT_ISCOLLECTABLE))));
            v.push(Op::St {
                w: W::B8,
                m: fm(0),
                src: Src::V(7),
            });
        } else {
            v.push(Op::St {
                w: W::B8,
                m: fm(0),
                src: Src::Imm(i32::from(e.tag)),
            });
        }
        match e.src {
            ValSrc::Reg(r) => v.push(Op::St {
                w: W::B8,
                m: fm(8),
                src: Src::V(r),
            }),
            ValSrc::Xmm(x) => v.push(Op::StF { m: fm(8), src: x }),
            ValSrc::Spill(k) => {
                v.push(Op::Ld {
                    dst: 7,
                    w: W::B8,
                    m: area_m(exit_area::SPILL + 8 * usize::from(k)),
                });
                v.push(Op::St {
                    w: W::B8,
                    m: fm(8),
                    src: Src::V(7),
                });
            }
            ValSrc::Stack(a) => {
                v.push(Op::Ld {
                    dst: 7,
                    w: W::B8,
                    m: M {
                        base: Base::Frame,
                        off: i32::from(a) * 16 + 8,
                    },
                });
                v.push(Op::St {
                    w: W::B8,
                    m: fm(8),
                    src: Src::V(7),
                });
            }
            ValSrc::Imm(c) => {
                if let Ok(i) = i32::try_from(c as i64) {
                    v.push(Op::St {
                        w: W::B8,
                        m: fm(8),
                        src: Src::Imm(i),
                    });
                } else {
                    v.push(Op::Mov(7, c));
                    v.push(Op::St {
                        w: W::B8,
                        m: fm(8),
                        src: Src::V(7),
                    });
                }
            }
        }
    }
    if let Some(t) = s.top.filter(|_| top_stub_ok(s)) {
        // Section 111B.7 (`topstub`): the consumer of a multiple-result sequence re-executes with the interpreter's `top`: `thread.top =
        // root base + t` (stack indices; the root frame is the current `CallInfo`: frameless, no pop), as `restore` writes it
        // MUTANT `topstub_off_by_one`: one slot higher.
        let t = i32::from(t) + 1 + i32::from(mutants::active("topstub_off_by_one"));
        v.push(Op::Ld {
            dst: 7,
            w: W::B8,
            m: M {
                base: Base::Ci,
                off: ci::FUNC as i32,
            },
        });
        v.push(Op::Lea(
            7,
            M {
                base: Base::Reg(7),
                off: t,
            },
        ));
        v.push(Op::St {
            w: W::B8,
            m: M {
                base: Base::Thread,
                off: thr::TOP as i32,
            },
            src: Src::V(7),
        });
    }
    match vb {
        Loc::G(r) => v.push(Op::MovR(7, r)),
        Loc::Spill(k) => v.push(Op::Ld {
            dst: 7,
            w: W::B8,
            m: area_m(exit_area::SPILL + 8 * usize::from(k)),
        }),
        Loc::None => v.push(Op::Ld {
            dst: 7,
            w: W::B4,
            m: M {
                base: Base::Cnt,
                off: 0,
            },
        }),
        Loc::X(_) | Loc::Const(_) => unreachable!("checked by vb_valid"),
    }
    if s.refund != 0 {
        v.push(Op::Add(7, Src::Imm(s.refund)));
    }
    v.push(Op::St {
        w: W::B4,
        m: M {
            base: Base::Cnt,
            off: 0,
        },
        src: Src::V(7),
    });
    match cell {
        Some(c) => {
            v.push(Op::Mov(7, c));
            v.push(Op::Ld {
                dst: 7,
                w: W::B8,
                m: M {
                    base: Base::Reg(7),
                    off: 0,
                },
            });
        }
        None => v.push(Op::Mov(7, s.land_addr)),
    }
    v.push(Op::JmpR(7));
    v
}

/// A2: the leading run of a root trace's entry: `POLL`, `BUDGET`, then the checked `SLOAD`s that follow without anything in between.
/// Returns the instruction index one past the run and the `(slot, type)` requirements the run's guards check; `None` when the trace has
/// no such run (or is of a kind that has no guard-free second entry: native frames, `RETF` segments, function-entry roots).
pub fn lead_run(ir: &TraceIr) -> Option<(usize, Vec<(u16, Ty)>)> {
    lead_run_ex(ir, false)
}

/// Section 201BJ (`nfroot`): [`lead_run`] for the guard-free inner entry of a native-frame root (`native`): a root that ends in a native self-call or is a
/// function-entry root has the same leading run; one that ends in a native return does not (its return guards sit in front of the first charge).
pub fn lead_run_native(ir: &TraceIr) -> Option<(usize, Vec<(u16, Ty)>)> {
    lead_run_ex(ir, true)
}

fn lead_run_ex(ir: &TraceIr, native: bool) -> Option<(usize, Vec<(u16, Ty)>)> {
    if (ir.rec_call.is_some() && !native)
        || ir.rec_ret.is_some()
        || (ir.fn_root && !native)
        // (section 111B.6: a root recorded for one `top` is entered through its checked entry only)
        || ir.entry_top != 0
        || !ir.segs.is_empty()
        || ir.ins.len() < 3
        || ir.ins[0].op != TOp::Poll
        || ir.ins[1].op != TOp::Budget
    {
        return None;
    }
    let mut req = Vec::new();
    let mut end = 2;
    while end < ir.ins.len() {
        let i = &ir.ins[end];
        if i.op != TOp::Sload
            || i.flags & F_GUARD == 0
            || aux_bits(i.aux) & 1 == 0
            || aux_bits(i.aux) & super::ir::SLOAD_ANYNUM != 0
            || i.a == u16::MAX
            || tag_of(i.t).is_none()
            || req.iter().any(|&(sl, _): &(u16, Ty)| sl == i.a)
        {
            break;
        }
        req.push((i.a, i.t));
        end += 1;
    }
    (!req.is_empty()).then_some((end, req))
}

/// A2: the type signatures of the guard-free entries, interned: equal requirement lists get the same id (1-based; 0 = none).
#[derive(Default)]
struct E2SigTab {
    list: Vec<E2Sig>,
    map: std::collections::HashMap<u64, Vec<u32>>,
}

static E2_SIGS: std::sync::Mutex<Option<E2SigTab>> = std::sync::Mutex::new(None);

fn e2_hash(req: &[(u16, Ty)], extent: u16, depth: u8) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, x: u64| {
        *h ^= x;
        *h = h.wrapping_mul(0x0100_0000_01b3);
    };
    mix(&mut h, req.len() as u64);
    mix(&mut h, u64::from(extent));
    mix(&mut h, u64::from(depth));
    for &(sl, t) in req {
        mix(&mut h, (u64::from(sl) << 8) | u64::from(t as u8));
    }
    h
}

/// One interned signature: the requirement list and the room (stack extent, spare `CallInfo` nodes) the entry's room checks cover (G1).
type E2Sig = (Vec<(u16, Ty)>, u16, u8);

/// Interns the requirement list `req` of a second entry that needs no room (hand-built entries of the tests).
pub fn e2_intern(req: &[(u16, Ty)]) -> u32 {
    e2_intern_room(req, 0, 0)
}

/// Interns the requirement list `req` and the room `(extent, depth)` of a root's second entry.
pub fn e2_intern_room(req: &[(u16, Ty)], extent: u16, depth: u8) -> u32 {
    let h = e2_hash(req, extent, depth);
    let mut guard = E2_SIGS.lock().unwrap_or_else(|e| e.into_inner());
    let tab = guard.get_or_insert_with(E2SigTab::default);
    let bucket = tab.map.entry(h).or_default();
    for &idx in bucket.iter() {
        let r = &tab.list[idx as usize];
        if r.0 == req && r.1 == extent && r.2 == depth {
            return idx + 1;
        }
    }
    let idx = tab.list.len() as u32;
    tab.list.push((req.to_vec(), extent, depth));
    bucket.push(idx);
    idx + 1
}

/// The room `(extent, depth)` of interned signature `sig` (the largest values: nothing is promised for an unknown signature).
pub fn e2_room(sig: u32) -> (u16, u8) {
    let guard = E2_SIGS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(tab) = guard.as_ref() else {
        return (u16::MAX, u8::MAX);
    };
    (sig as usize)
        .checked_sub(1)
        .and_then(|i| tab.list.get(i))
        .map_or((u16::MAX, u8::MAX), |r| (r.1, r.2))
}

/// The requirement list of interned signature `sig`.
pub fn e2_req(sig: u32) -> Vec<(u16, Ty)> {
    let guard = E2_SIGS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(tab) = guard.as_ref() else {
        return Vec::new();
    };
    (sig as usize)
        .checked_sub(1)
        .and_then(|i| tab.list.get(i))
        .map(|r| r.0.clone())
        .unwrap_or_default()
}

/// R1 (`regcarry`): where the allocation of a root holds the value of one leading `SLOAD` at the point behind the leading run (`HeadData::e3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CarryDst {
    /// The stack slot the `SLOAD` reads.
    pub slot: u16,
    /// Its type (the tag the entry check proved).
    pub ty: Ty,
    /// The register the value is in at the entry (`Loc::None`: only in spill slots, or dead there).
    pub reg: Loc,
    /// The spill slots that hold the value (the reloads behind the entry read them).
    pub spills: Vec<u16>,
    /// The slot is dense in every snapshot of the root (`TraceIr::carry`): a carrying link need not write it to the stack.
    pub carried: bool,
}

/// R1: what a link needs to know about the root it enters through `HeadData::e3`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CarryInfo {
    /// The live leading `SLOAD`s, in program order.
    pub dsts: Vec<CarryDst>,
    /// The `n` of the root's `BUDGET` (the link charges it: the entry skips the root's own charge).
    pub budget: u16,
    /// The budget register of the root (`AsmEnv::budget_reg`); a link of a trace with another register (or none) does not carry.
    pub budget_reg: u8,
    /// The room `(extent, depth)` the guard-free entry past its room checks needs (as `e2_room`).
    pub room: (u16, u8),
    /// The interned signature of the root's guard-free entry (`e2_intern_room`): a layout is only valid for the entry guards it was built with.
    pub e2sig: u32,
}

/// R1: the interned [`CarryInfo`]s (1-based ids; 0 = none).
static CARRY_SIGS: std::sync::Mutex<Vec<std::sync::Arc<CarryInfo>>> =
    std::sync::Mutex::new(Vec::new());

/// Interns `info`: equal layouts get the same id.
pub fn carry_intern(info: CarryInfo) -> u32 {
    let mut v = CARRY_SIGS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = v.iter().position(|r| **r == info) {
        return i as u32 + 1;
    }
    v.push(std::sync::Arc::new(info));
    v.len() as u32
}

/// The layout of interned id `sig`.
pub fn carry_info(sig: u32) -> Option<std::sync::Arc<CarryInfo>> {
    let v = CARRY_SIGS.lock().unwrap_or_else(|e| e.into_inner());
    (sig as usize)
        .checked_sub(1)
        .and_then(|i| v.get(i))
        .cloned()
}

/// The tag a writeback / `SSTORE` of ref `r` writes (as `Cx::store_slot` computes it); `None` for a type without a static tag.
fn wb_tag(ir: &TraceIr, r: Ref) -> Option<u8> {
    if TraceIr::is_const(r) {
        match ir.k.get(usize::from(r).wrapping_sub(1)) {
            Some(KVal::Ptr(_, PtrKind::LClosure)) => return Some(ctb(LUA_VLCL)),
            Some(KVal::Ptr(_, PtrKind::Builtin)) => return Some(LUA_VLCF),
            _ => {}
        }
    }
    tag_of(ir.ty_of(r))
}

/// A2: does the stack at the end of the side trace `ir` (writeback `wb`, parent chain `entry` = `SideInfo::entry_tags`) provably satisfy
/// every requirement `req` (the leading `SLOAD` run of the target root: slot `s` has the tag of type `t`; `Nil`: any nil variant)? The
/// state of a slot is its writeback / `SSTORE` tag if the trace writes it, else the type of an `SLOAD` of it in the trace, else the
/// parent chain's.
/// Wave 37: when `!ir.segs.is_empty()` (`RETF`/`TAILF` segment), pre-segment `entry` tags and loads/stores belong to a different frame
/// base and are ignored; only post-segment `SLOAD`/`SSTORE`s (after the last `Retf`/`Tailf`) and the final writeback `wb` prove tags.
pub fn link_proof(ir: &TraceIr, wb: &[SnapEntry], entry: &[u8; 256], req: &[(u16, Ty)]) -> bool {
    if ir.rec_call.is_some() || ir.rec_ret.is_some() {
        return false;
    }
    let st = if ir.segs.is_empty() {
        slot_state(ir, wb, entry)
    } else {
        slot_state_post_seg(ir, wb)
    };
    req.iter().all(|&(slot, ty)| req_holds(&st, slot, ty))
}

/// Post-segment slot tag state for traces with `RETF`/`TAILF` segments: starts from `UNKNOWN_TAG`
/// and considers only instructions after the last `Retf`/`Tailf`, plus the final writeback `wb`.
fn slot_state_post_seg(ir: &TraceIr, wb: &[SnapEntry]) -> [u8; 256] {
    let mut st = [UNKNOWN_TAG; 256];
    let start = ir
        .ins
        .iter()
        .rposition(|i| matches!(i.op, TOp::Retf | TOp::Tailf))
        .map_or(0, |p| p + 1);
    let tail = &ir.ins[start..];
    for i in tail {
        if i.op == TOp::Sload
            && i.a < 256
            && !tail
                .iter()
                .any(|j| j.op == TOp::Sstore && j.aux as u16 == i.a)
        {
            st[usize::from(i.a)] = if i.t == Ty::Nil {
                NIL_ANY
            } else {
                tag_of(i.t).unwrap_or(UNKNOWN_TAG)
            };
        }
    }
    let mut written = |slot: u16, tag: Option<u8>| {
        if slot < 256 {
            st[usize::from(slot)] = tag.unwrap_or(UNKNOWN_TAG);
        }
    };
    for i in tail {
        if i.op == TOp::Sstore {
            written(i.aux as u16, wb_tag(ir, i.a));
        }
    }
    for e in wb {
        written(e.slot, wb_tag(ir, e.r));
    }
    st
}

/// Does the slot state `st` ([`slot_state`]) satisfy the requirement `(slot, ty)` (the type check of a leading `SLOAD`)?
fn req_holds(st: &[u8; 256], slot: u16, ty: Ty) -> bool {
    if slot >= 256 {
        return false;
    }
    let have = st[usize::from(slot)];
    if ty == Ty::Nil {
        have == NIL_ANY || have == LUA_VNIL
    } else {
        tag_of(ty) == Some(have)
    }
}

/// The tag every stack slot holds when the trace has run its writeback (see [`link_proof`]): the writeback / `SSTORE` tag if the trace writes the slot,
/// else the type of an `SLOAD` of it, else the parent chain's (`entry`). `UNKNOWN_TAG`: nothing is known.
fn slot_state(ir: &TraceIr, wb: &[SnapEntry], entry: &[u8; 256]) -> [u8; 256] {
    let mut st = *entry;
    for i in &ir.ins {
        if i.op == TOp::Sload
            && i.a < 256
            && !ir
                .ins
                .iter()
                .any(|j| j.op == TOp::Sstore && j.aux as u16 == i.a)
        {
            st[usize::from(i.a)] = if i.t == Ty::Nil {
                NIL_ANY
            } else {
                tag_of(i.t).unwrap_or(UNKNOWN_TAG)
            };
        }
    }
    let mut written = |slot: u16, tag: Option<u8>| {
        if slot < 256 {
            st[usize::from(slot)] = tag.unwrap_or(UNKNOWN_TAG);
        }
    };
    for i in &ir.ins {
        if i.op == TOp::Sstore {
            written(i.aux as u16, wb_tag(ir, i.a));
        }
    }
    for e in wb {
        written(e.slot, wb_tag(ir, e.r));
    }
    st
}

/// Section 201BJ (`nfroot`, stage 1): the slot tags of the frame a native self-call of `ir` pushes (`RecCall::a` is the callee's function slot, so callee slot
/// `k` is slot `a + 1 + k` of the caller) as they stand when the push jumps: `(callee slot, tag)` for every slot the trace knows ([`slot_state`] after the
/// writeback), at most [`PUSH_FACT_SLOTS`] of them. Empty when nothing can be said: a trace whose slot numbers are not stable (segments, an unrolled chain,
/// carried loads, native return).
pub fn push_facts(ir: &TraceIr, wb: &[SnapEntry], entry: &[u8; 256]) -> Vec<(u16, u8)> {
    let Some(rc) = ir.rec_call else {
        return Vec::new();
    };
    if rc.ninl != 0 || ir.rec_ret.is_some() || !ir.segs.is_empty() || !ir.carry_in.is_empty() {
        return Vec::new();
    }
    let st = slot_state(ir, wb, entry);
    let mut out = Vec::new();
    for k in 0..PUSH_FACT_SLOTS {
        // (mutant: the frame base is ignored: the callee's slot `k` is taken for slot `k` of the caller)
        let slot = if mutants::active("nfroot_facts_off_by_one") {
            usize::from(k)
        } else {
            usize::from(rc.a) + 1 + usize::from(k)
        };
        if slot >= 256 {
            break;
        }
        let tag = if mutants::active("nfroot_facts_all_int") && st[slot] != UNKNOWN_TAG {
            LUA_VNUMINT
        } else {
            st[slot]
        };
        if tag != UNKNOWN_TAG {
            out.push((k, tag));
        }
    }
    out
}

/// Section 201BJ: the callee slots a push records facts for.
pub const PUSH_FACT_SLOTS: u16 = 16;

/// Section 201BJ (`nfroot`): do the facts of a push site (`(callee slot, tag)`) prove every requirement `(slot, ty)` of the leading `SLOAD` run of a root?
pub fn facts_prove(facts: &[(u16, u8)], req: &[(u16, Ty)]) -> bool {
    if req.is_empty() {
        return false;
    }
    let mut st = [UNKNOWN_TAG; 256];
    for &(k, t) in facts {
        if k < 256 {
            st[usize::from(k)] = t;
        }
    }
    req.iter().all(|&(slot, ty)| req_holds(&st, slot, ty))
}

static PUSH_FACTS: std::sync::Mutex<Vec<Vec<(u16, u8)>>> = std::sync::Mutex::new(Vec::new());

/// Section 201BJ: interns a push site's fact list (1-based id; 0: no facts).
pub fn facts_intern(f: &[(u16, u8)]) -> u32 {
    if f.is_empty() {
        return 0;
    }
    let mut v = PUSH_FACTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = v.iter().position(|x| x == f) {
        return i as u32 + 1;
    }
    v.push(f.to_vec());
    v.len() as u32
}

/// Section 201BJ: the fact list interned as `sig`.
pub fn facts_of(sig: u32) -> Vec<(u16, u8)> {
    let v = PUSH_FACTS.lock().unwrap_or_else(|e| e.into_inner());
    (sig as usize)
        .checked_sub(1)
        .and_then(|i| v.get(i))
        .cloned()
        .unwrap_or_default()
}

/// [`link_proof`] state markers (see `record::ENTRY_TAG_UNKNOWN` / `ENTRY_TAG_NIL`).
const UNKNOWN_TAG: u8 = 0xFD;
const NIL_ANY: u8 = 0xFE;

/// B1: every `(slot, type)` of an `SLOAD` of the trace whose slot the trace never writes with `SSTORE`: before the writeback at the
/// end of a rolled iteration (and of a side trace) the stack still holds those tags (every `SLOAD` of the iteration ran). Empty under
/// the same exclusions as [`stack_ents`].
pub fn wb_ents(ir: &TraceIr) -> Vec<(u16, Ty)> {
    wb_ents_ex(ir, None)
}

/// [`wb_ents`] plus the entry state of a side trace's chain (G1, see [`entry_ents`]).
pub fn wb_ents_ex(ir: &TraceIr, entry: Option<&[u8; 256]>) -> Vec<(u16, Ty)> {
    let mut out = wb_ents_own(ir);
    if let Some(e) = entry {
        let mut held = [false; 256];
        for &(x, _) in &out {
            if let Some(h) = held.get_mut(usize::from(x)) {
                *h = true;
            }
        }
        for (sl, t) in entry_ents(ir, e) {
            // (`entry_ents` slots are below 256, except under the `entry_inherit_wrong_slot` mutant: `slot ^ 1`, still below 256)
            if !held.get(usize::from(sl)).copied().unwrap_or(false) {
                out.push((sl, t));
            }
        }
    }
    out
}

/// Section 79.2 (`pushtag`): [`wb_ents`] for a trace that ends with a native push (`rec_call`): its writeback runs at the end of the
/// iteration, before the push moves the base, so every `SLOAD` of the iteration read the slots the writeback writes (a self-looping push
/// trace loads them again at the new base after the jump). Not with carried loads (R1: their stack slot may hold another tag), native
/// returns or `RETF` segments. (A mutant that drops the carried-load exclusion was not caught by any program built for it: no side trace
/// with carried loads ended in a push there; the exclusion stays.)
pub fn wb_ents_push(ir: &TraceIr) -> Vec<(u16, Ty)> {
    if ir.rec_call.is_none()
        || ir.rec_ret.is_some()
        || !ir.segs.is_empty()
        || !ir.carry_in.is_empty()
    {
        return Vec::new();
    }
    wb_ents_scan(ir)
}

fn wb_ents_own(ir: &TraceIr) -> Vec<(u16, Ty)> {
    if ir.rec_call.is_some() || ir.rec_ret.is_some() || !ir.segs.is_empty() {
        return Vec::new();
    }
    wb_ents_scan(ir)
}

fn wb_ents_scan(ir: &TraceIr) -> Vec<(u16, Ty)> {
    let mut out: Vec<(u16, Ty)> = Vec::new();
    let mut stored_mask = 0u64;
    let mut stored_hi: Vec<bool> = Vec::new();
    for i in ir.ins.iter().filter(|i| i.op == TOp::Sstore) {
        let sl = usize::from(i.aux as u16);
        if sl < 64 {
            stored_mask |= 1u64 << sl;
        } else {
            let hi = sl - 64;
            if stored_hi.len() <= hi {
                stored_hi.resize(hi + 1, false);
            }
            stored_hi[hi] = true;
        }
    }
    let mut seen_mask = 0u64;
    for i in &ir.ins {
        if i.op == TOp::Sload && i.a != u16::MAX && tag_of(i.t).is_some() {
            let sl = usize::from(i.a);
            if sl < 64 {
                let bit = 1u64 << sl;
                if (stored_mask | seen_mask) & bit == 0 {
                    seen_mask |= bit;
                    out.push((i.a, i.t));
                }
            } else if !stored_hi.get(sl - 64).copied().unwrap_or(false)
                && !out.iter().any(|&(s, _)| s == i.a)
            {
                out.push((i.a, i.t));
            }
        }
    }
    out
}

/// Is a store of tag `tag` into `slot` redundant given the stack tags `ents` (see [`wb_ents`], [`stack_ents`])?
pub fn tag_redundant(ents: &[(u16, Ty)], slot: u16, tag: u8) -> bool {
    if mutants::active("tagskip_all") {
        return ents.iter().any(|&(sl, _)| sl == slot);
    }
    if mutants::active("tagskip_nil") && tag == LUA_VNIL {
        // (nil is "any nil variant" for a load: taken for a match with whatever type the slot was loaded as)
        return ents.iter().any(|&(sl, _)| sl == slot);
    }
    tag != TAG_DYN_STR
        && tag != TAG_DYN_NUM
        && tag != LUA_VNIL
        && ents
            .iter()
            .any(|&(sl, t)| sl == slot && t != Ty::Nil && tag_of(t) == Some(tag))
}

/// B1: is the tag store of restore entry `e` of `s` redundant? The stack tag of the slot is provably `e.tag` already: an unmodified
/// `SLOAD` of the slot (executed before the exit) has the type of the value, a static non-nil tag (nil has variants; a dynamic string
/// tag is read from the object). Tag words are only ever written as whole words or single bytes from a tag below 0x100 on
/// top of zero upper bytes (`Value` has no other constructor), so skipping the word store keeps the upper bytes zero.
pub fn tag_store_redundant(s: &ExitSnap, e: &SlotRestore) -> bool {
    tag_redundant(&s.ents, e.slot, e.tag)
}

/// H2: may the inline stub of this snapshot rebuild its frames itself (`frame_mat_ops`)? Plain or tail Lua frames of a
/// frame-side-capable snapshot; metamethod frames (they count `nCcalls`) keep the handler.
pub fn frame_mat_ok(s: &ExitSnap) -> bool {
    s.frame_side_ok() && s.sunk.is_empty() && s.frames.iter().all(|f| !f.mm)
}

/// N3b (`retf` bit 1): may the inline stub of this LINKING snapshot (the frame-linking exit of a side trace: frames rebuilt, then a jump through the
/// head's dispatch cell) rebuild its frames itself? Plain or tail Lua frames (no metamethod frame), nothing sunk.
pub fn frame_link_mat_ok(s: &ExitSnap) -> bool {
    s.link_cell != 0 && s.frames_plain() && s.sunk.is_empty() && s.frames.iter().all(|f| !f.mm)
}

/// N3b: the `savedpc` the innermost frame of a linking snapshot resumes at (input `V5` of the shared frame rebuild).
pub fn frame_link_innermost_pc(s: &ExitSnap, root_code: u64) -> u64 {
    frame_mat_innermost_pc(s, root_code).wrapping_add(if mutants::active("relink_savedpc_off") {
        4
    } else {
        0
    })
}

/// N3b: where the stub of a linking snapshot continues after the rebuild: `(address, through)`; `through`: the address is a dispatch cell holding the target
/// (read at run time: a flushed head's cell holds the tier-1 label again), otherwise the address itself.
pub fn frame_link_target(s: &ExitSnap) -> (u64, bool) {
    if mutants::active("relink_jumps_to_land") {
        (s.land_addr, false)
    } else {
        (s.link_cell, true)
    }
}

/// H2: the shared part of the inline stub of a frameful snapshot (after the slot stores and the budget store, every `V` register
/// is dead): the machine-code twin of [`restore`]'s step (2) and (3) for a hook-free thread, for the chain `frames` below a root frame
/// whose prototype code is `root_code`. Input: `V5` = the innermost frame's `savedpc` (its code address plus `pc`). Uses `V1` = root
/// `func` + 1 (the stack index of slot 0), `V2` = the previous node, `V3` = the next node, `V4` = scratch; ends with `SetCi(V2)`
/// (the innermost node), the caller adds the frame / constants reload and the jump. Snapshots with the same chain share one copy.
pub fn frame_mat_shared_ops(frames: &[FrameRestore], root_code: u64) -> Vec<Op> {
    let ld8 = |dst, base, off: usize| Op::Ld {
        dst,
        w: W::B8,
        m: M {
            base,
            off: off as i32,
        },
    };
    let st = |w, base, off: usize, src| Op::St {
        w,
        m: M {
            base,
            off: off as i32,
        },
        src,
    };
    let mut v = vec![ld8(1, Base::Ci, ci::FUNC), Op::Add(1, Src::Imm(1))];
    let mut prev = Base::Ci;
    let mut prev_code = root_code;
    for (idx, f) in frames.iter().enumerate() {
        let is_last = idx + 1 == frames.len();
        let after = if mutants::active("fmat_savedpc_caller_off") {
            f.call_pc
        } else {
            f.call_pc + 1
        };
        v.push(ld8(3, prev, ci::NEXT));
        v.push(Op::Mov(4, prev_code.wrapping_add(4 * u64::from(after))));
        v.push(st(W::B8, prev, ci::SAVEDPC, Src::V(4)));
        v.push(Op::MovR(4, 1));
        v.push(Op::Add(4, Src::Imm(i32::from(f.func_slot))));
        v.push(st(W::B8, Base::Reg(3), ci::FUNC, Src::V(4)));
        v.push(Op::Add(
            4,
            Src::Imm(1 + i32::from(f.maxstack) + i32::from(mutants::active("fmat_top_off_by_one"))),
        ));
        v.push(st(W::B8, Base::Reg(3), ci::TOP, Src::V(4)));
        if is_last && !mutants::active("fmat_th_top_skip") {
            v.push(st(W::B8, Base::Thread, thr::TOP, Src::V(4)));
        }
        let nres = f.nresults as i32
            + 1
            + if mutants::active("fmat_nresults_off") {
                1
            } else {
                0
            };
        let cs = nres as u32
            | if f.tail && !mutants::active("fmat_tail_flag_skip") {
                CIST_TAIL
            } else {
                0
            };
        v.push(st(W::B4, Base::Reg(3), ci::CALLSTATUS, Src::Imm(cs as i32)));
        if !mutants::active("fmat_trap_skip") {
            v.push(st(W::B4, Base::Reg(3), ci::TRAP, Src::Imm(0)));
        }
        v.push(Op::Mov(4, f.k as u64));
        v.push(st(W::B8, Base::Reg(3), ci::KCACHE, Src::V(4)));
        if !is_last {
            v.push(Op::Mov(4, f.code as u64));
            v.push(st(W::B8, Base::Reg(3), ci::SAVEDPC, Src::V(4)));
        }
        v.push(Op::MovR(2, 3));
        prev = Base::Reg(2);
        prev_code = f.code as u64;
    }
    v.push(st(W::B8, prev, ci::SAVEDPC, Src::V(5)));
    v.push(st(W::B8, Base::Thread, thr::CI, Src::V(2)));
    if frames.is_empty() {
        v.push(ld8(4, prev, ci::TOP));
        if !mutants::active("fmat_th_top_skip") {
            v.push(st(W::B8, Base::Thread, thr::TOP, Src::V(4)));
        }
    }
    v.push(Op::SetCi(2));
    v
}

/// H2: the code address the innermost frame of `s` resumes at (`savedpc` of the restored chain) in the form [`frame_mat_shared_ops`] takes
/// in `V5`.
pub fn frame_mat_innermost_pc(s: &ExitSnap, root_code: u64) -> u64 {
    let code = s.frames.last().map_or(root_code, |f| f.code as u64);
    code.wrapping_add(4 * u64::from(s.pc))
}

/// H2: [`frame_mat_shared_ops`] for one snapshot with its input set up (the form the emulator test runs; `ExitSnap::frames` must satisfy
/// [`frame_mat_ok`]).
pub fn frame_mat_ops(s: &ExitSnap, root_code: u64) -> Vec<Op> {
    debug_assert!(frame_mat_ok(s));
    let mut v = vec![Op::Mov(5, frame_mat_innermost_pc(s, root_code))];
    v.extend(frame_mat_shared_ops(&s.frames, root_code));
    v
}

/// May `vb` be the location of the budget register at an exit? **The one rule of both exit paths** ([`restore`] and
/// [`inline_stub_ops`] assert it): a general register other than `V7` (scratch of the stubs), a spill slot, or
/// `Loc::None` (the budget word itself holds `vb`). RA never places the budget in an `X` register: `Budget` has a raw
/// operand and `vb` is a 64-bit integer; `Loc::X` and `Loc::Const` are rejected rather than read from two sources.
pub fn vb_valid(vb: Loc) -> bool {
    match vb {
        Loc::G(r) => r != 7 && usize::from(r) < NGPR,
        Loc::Spill(k) => usize::from(k) < super::NSPILL,
        Loc::None => true,
        Loc::X(_) | Loc::Const(_) => false,
    }
}

// ---- the restore ------------------------------------------------------------------------------------------------

/// Raw access to the state the restore writes. Built by [`exit_entry`] from the live thread; tests build it over
/// synthetic memory.
#[derive(Clone, Copy, Debug)]
pub struct RestoreCtx {
    /// Address of stack slot 0 (`Value` 16 bytes each); only offsets of valid slots are dereferenced.
    pub stack0: *mut u8,
    /// Usable stack slots.
    pub stack_size: usize,
    /// The root frame (`r13`).
    pub root: *mut CallInfo,
    /// `&thread.ci`.
    pub th_ci: *mut *mut CallInfo,
    /// `&thread.top` (a stack index).
    pub th_top: *mut usize,
    /// The budget word (`r15`).
    pub budget: *mut i32,
    /// `&thread.ncalls` (N3: metamethod frames count as C calls); null for a context without such frames.
    pub ncalls: *mut u32,
    /// `thread.hookmask != 0`: rebuilt frames get `trap = 1`, as the interpreter's start of a function sets it.
    pub hooked: bool,
}

fn read_src(area: &ExitArea, s: ValSrc) -> u64 {
    match s {
        ValSrc::Reg(n) => area.gpr[usize::from(n)],
        ValSrc::Xmm(n) => area.xmm[usize::from(n)],
        ValSrc::Spill(n) => area.spill[usize::from(n)],
        ValSrc::Imm(v) => v,
        ValSrc::Stack(_) => unreachable!("a home only restores stack slots (`restore` reads it)"),
    }
}

/// J1-2: steps (2) and (3) of [`restore`] without the slot writes and the budget: the inlined frames (as `pre_call_lua_fast` fills them), the
/// innermost frame's `savedpc`, `thread.ci` and `thread.top`. The inline materialising exit stub, which stored the slots and the budget
/// itself, uses it when a host allocation failed (the memory error is raised at the exit's pc).
///
/// # Safety
/// The contract of [`restore`].
pub unsafe fn restore_chain(ctx: &RestoreCtx, s: &ExitSnap, root_code: *const u32) {
    // SAFETY: `root` is the live running frame (contract of `restore`).
    let base = unsafe { (*ctx.root).func.0 } + 1;
    // (2) frames
    let mut prev = ctx.root;
    let mut prev_code = root_code;
    // N3: the C-stack depth the next metamethod frame starts from (`mm_frame` stores it in `ctx` and counts the frame)
    let mut mm_nc = if s.frames.iter().any(|f| f.mm) {
        assert!(
            !ctx.ncalls.is_null(),
            "a metamethod frame without the thread's nCcalls"
        );
        // SAFETY: `ncalls` is `&thread.ncalls` of the live thread (contract).
        unsafe { ctx.ncalls.read() }
    } else {
        0
    };
    for f in &s.frames {
        // SAFETY: `prev` is a live node of the thread's CallInfo list (contract).
        let next = unsafe { (*prev).next };
        assert!(!next.is_null(), "no spare CallInfo (TR6b)");
        let func = base + usize::from(f.func_slot);
        let top = func
            + 1
            + usize::from(f.maxstack)
            + usize::from(mutants::active("exit_top_off_by_one"));
        assert!(top <= ctx.stack_size, "inlined frame beyond the stack");
        let nres = f.nresults as i32
            + if mutants::active("frame_nresults_off") {
                2
            } else {
                1
            };
        let after_call = if mutants::active("frame_savedpc_caller_off") {
            f.call_pc as usize
        } else {
            f.call_pc as usize + 1
        };
        // SAFETY: `prev` and `next` are live nodes; `prev_code` is the caller prototype's code and `call_pc` a
        // valid index of it (contract); the writes are plain field stores into nodes only this thread touches.
        unsafe {
            std::ptr::addr_of_mut!((*prev).savedpc).write(prev_code.add(after_call));
            std::ptr::addr_of_mut!((*next).func).write(StkId(func));
            std::ptr::addr_of_mut!((*next).top).write(StkId(top));
            let tail = if f.tail && !mutants::active("tail_flag_skip") {
                CIST_TAIL
            } else {
                0
            };
            let mmf = if f.mm && !mutants::active("mm_flag_skip") {
                CIST_MMRET
            } else {
                0
            };
            std::ptr::addr_of_mut!((*next).callstatus).write(nres as u32 | tail | mmf);
            if f.mm {
                std::ptr::addr_of_mut!((*next).ctx)
                    .write(mm_nc as isize + isize::from(mutants::active("mm_ctx_off")));
                mm_nc += 1;
                if !mutants::active("mm_ncalls_skip") {
                    ctx.ncalls.write(mm_nc);
                }
            }
            std::ptr::addr_of_mut!((*next).trap).write(i32::from(ctx.hooked));
            let k = if mutants::active("exit_kcache_wrong") {
                f.k.wrapping_add(16)
            } else {
                f.k
            };
            std::ptr::addr_of_mut!((*next).kcache).write(k.cast());
            std::ptr::addr_of_mut!((*next).savedpc).write(f.code);
            if f.nextra >= 0 {
                let n = if mutants::active("vararg_nextra_off") {
                    f.nextra + 1
                } else {
                    f.nextra
                };
                std::ptr::addr_of_mut!((*next).nextraargs).write(n);
            }
        }
        prev = next;
        prev_code = f.code;
    }
    // (3) innermost frame, thread, budget
    // SAFETY: `prev` is the innermost node; `pc` indexes its prototype's code (contract); `th_ci`, `th_top` and
    // `budget` point into the live thread / JitData (contract).
    unsafe {
        std::ptr::addr_of_mut!((*prev).savedpc).write(prev_code.add(s.pc as usize));
        ctx.th_ci.write(prev);
        if !mutants::active("exit_th_top_not_written") {
            // F4: a consumer of a multiple-result sequence re-executes with the interpreter's `top` (TR22b relaxed)
            match s.top {
                Some(t) if !mutants::active("exit_top_ignored") => {
                    let at = base
                        + usize::from(t)
                        + usize::from(mutants::active("exit_top_off_by_one_slot"));
                    assert!(at <= ctx.stack_size, "snapshot top beyond the stack");
                    ctx.th_top.write(at);
                }
                _ => ctx.th_top.write((*prev).top.0),
            }
        }
    }
}

/// The 5.5 restore for snapshot `s` with the register state of `area`: (1) writes every snapshot slot (tag + payload);
/// (2) for each inlined frame `k`, `ci_k = ci_{k-1}.next` is filled as `pre_call_lua_fast` fills it (`func`, `top =
/// func + 1 + maxstack`, `callstatus = nresults + 1`, `kcache`, `trap = hooked`) and the caller's `savedpc` becomes the
/// instruction after its `CALL`; (3) the innermost frame's `savedpc = &code[pc]`, `thread.ci`, `thread.top = ci.top`,
/// and the budget word `vb + refund` (TR5.4). Returns the landing address.
///
/// # Safety
/// `ctx` must describe the live thread the trace ran on: `root` is its running Lua frame whose `next` chain has at
/// least `s.frames.len()` allocated nodes (the entry check TR6b), the stack has at least `stack_size` slots from
/// `stack0`, and nothing else accesses these structures during the call (TR2). The pointers inside `s` (prototype code
/// and constants) must be valid for the instruction/constant indices used (`pc`, `call_pc + 1` are in range of their
/// prototype's code). Slot and `top` indices are checked against `stack_size` (a bad snapshot panics instead of
/// writing out of bounds).
pub unsafe fn restore(
    ctx: &RestoreCtx,
    s: &ExitSnap,
    root_code: *const u32,
    vb: Loc,
    area: &ExitArea,
) -> u64 {
    assert!(s.usable, "restore of a snapshot no guard uses");
    assert!(vb_valid(vb), "budget register location {vb:?} (P4c)");
    // SAFETY: `root` is the live running frame (contract).
    let base = unsafe { (*ctx.root).func.0 } + 1;
    // (1) slots: single upfront bounds check + branch-minimal loop when no special tags/Stack srcs.
    if !s.slots.is_empty() {
        assert!(
            base + usize::from(s.max_slot) < ctx.stack_size,
            "snapshot slot beyond the stack"
        );
        if s.simple_slots {
            let base_ptr = ctx.stack0.wrapping_add(base * 16);
            let area_u8 = (area as *const ExitArea).cast::<u8>();
            for e in &s.fast_regs {
                // SAFETY: `e.byte_off` is precomputed within `ExitArea` (`gpr`/`xmm`/`spill`), `base + e.slot < ctx.stack_size`.
                unsafe {
                    let v = area_u8.add(usize::from(e.byte_off)).cast::<u64>().read();
                    let p = base_ptr.wrapping_add(usize::from(e.slot) * 16);
                    p.cast::<u64>().write_unaligned(u64::from(e.tag));
                    p.add(8).cast::<u64>().write_unaligned(v);
                }
            }
            for e in &s.fast_imms {
                // SAFETY: `base + e.slot <= base + max_slot < ctx.stack_size`, unaligned-safe full `Value` write.
                unsafe {
                    let p = base_ptr.wrapping_add(usize::from(e.slot) * 16);
                    p.cast::<u64>().write_unaligned(u64::from(e.tag));
                    p.add(8).cast::<u64>().write_unaligned(e.val);
                }
            }
        } else {
            for e in &s.slots {
                let idx = base + usize::from(e.slot);
                let v = match e.src {
                    ValSrc::Stack(a) => {
                        let j = base + usize::from(a);
                        assert!(j < ctx.stack_size, "home slot beyond the stack");
                        // SAFETY: `j < stack_size` (contract as for the writes below); no entry of the snapshot writes slot `a` (section 77.6)
                        unsafe {
                            ctx.stack0
                                .wrapping_add(j * 16 + 8)
                                .cast::<u64>()
                                .read_unaligned()
                        }
                    }
                    src => read_src(area, src),
                };
                // SAFETY: `idx <= base + max_slot < ctx.stack_size`, so the 16-byte slot is inside the stack (contract).
                unsafe {
                    let p = ctx.stack0.wrapping_add(idx * 16);
                    let (tag, v) = if e.tag == TAG_DYN_STR {
                        // N5: the string's variant, from its header (`v` is a live `LuaString`)
                        (
                            u64::from(
                                *(v as *const u8).add(rn_core::jit_layout::string::TT)
                                    | BIT_ISCOLLECTABLE,
                            ),
                            v,
                        )
                    } else if e.tag == TAG_DYN_NUM {
                        dyn_num_value(v, read_src(area, e.k))
                    } else if e.tag == TAG_NEG_INT {
                        // section 154G: `0 - ne`
                        (
                            u64::from(LUA_VNUMINT),
                            if mutants::active("ivr_rust_no_neg") {
                                v
                            } else {
                                v.wrapping_neg()
                            },
                        )
                    } else {
                        (u64::from(e.tag), v)
                    };
                    p.cast::<u64>().write_unaligned(tag);
                    p.add(8).cast::<u64>().write_unaligned(v);
                }
            }
        }
    }
    // (2) frames, (3) innermost frame and thread
    // SAFETY: the contract of this function is the contract of `restore_chain`.
    unsafe { restore_chain(ctx, s, root_code) };
    // (3') the budget word
    // SAFETY: `budget` points into the live JitData (contract).
    unsafe {
        let vbv = match vb {
            Loc::G(r) => area.gpr[usize::from(r)],
            Loc::Spill(k) => area.spill[usize::from(k)],
            Loc::None => ctx.budget.read() as u32 as u64,
            Loc::X(_) | Loc::Const(_) => unreachable!("checked by vb_valid"),
        };
        let refund = if mutants::active("exit_refund_sign_flipped") {
            (s.refund as u32).wrapping_neg()
        } else {
            s.refund as u32
        };
        ctx.budget.write((vbv as u32).wrapping_add(refund) as i32);
    }
    s.land_addr
}

/// J1-2: the machine code that stores the registers the sunk tables of `s` read (field values, metatables) into the exit area, where
/// [`materialise`] finds them (`read_src`). Spill slots are in the area already, constants are in the descriptor.
pub fn sunk_save_ops(s: &ExitSnap) -> Vec<Op> {
    let mut gpr = [false; NGPR];
    let mut xmm = [false; NXMM];
    let mut note = |src: ValSrc| match src {
        ValSrc::Reg(r) => gpr[usize::from(r)] = true,
        ValSrc::Xmm(x) => xmm[usize::from(x)] = true,
        ValSrc::Spill(_) | ValSrc::Imm(_) | ValSrc::Stack(_) => {}
    };
    for t in &s.sunk {
        for f in &t.fields {
            note(f.src);
            note(f.k);
        }
        if let Some((_, src)) = t.mt {
            note(src);
        }
    }
    let mut v = Vec::new();
    for (r, used) in gpr.iter().enumerate() {
        if *used && !mutants::active("sinkstub_save_skip") {
            v.push(Op::St {
                w: W::B8,
                m: area_m(exit_area::GPR + 8 * r),
                src: Src::V(r as u8),
            });
        }
    }
    for (x, used) in xmm.iter().enumerate() {
        if *used && !mutants::active("sinkstub_save_skip") {
            v.push(Op::StF {
                m: area_m(exit_area::XMM + 8 * x),
                src: x as u8,
            });
        }
    }
    v
}

/// J1-2: the frameful twin of [`sunk_stub_ok`]: plain or tail Lua frames (no metamethod or vararg frame, as for [`frame_mat_ok`]), no `top`,
/// no link. The stub rebuilds the frames inline after the helper has created the tables.
pub fn sunk_frame_stub_ok(s: &ExitSnap) -> bool {
    !s.sunk.is_empty()
        && !s.frames.is_empty()
        && s.frames.iter().all(|f| f.nextra < 0 && !f.mm)
        && s.top.is_none()
        && s.usable
        && s.link_cell == 0
}

/// Section 52 (`sinkmm`): [`sunk_frame_stub_ok`] for a snapshot whose frames include metamethod frames (no vararg frame, no `top`, no link). The stub
/// takes only the exits with a side trace attached (the frames stay virtual); the others divert to the handler, and [`jit_tr_mat`] rebuilds the frames
/// itself when the side trace went away meanwhile.
pub fn sunk_frame_stub_mm_ok(s: &ExitSnap) -> bool {
    !s.sunk.is_empty()
        && !s.frames.is_empty()
        && s.frames.iter().all(|f| f.nextra < 0)
        && s.frames.iter().any(|f| f.mm)
        && s.top.is_none()
        && s.usable
        && s.link_cell == 0
}

/// Section 52 (`resink`): one sunk table of an exit snapshot as a side trace replays it: the slot (and aliases) that hold it, the `NEWTABLE` hash
/// operand, the field keys (interned short strings) with the static types of their values, and the type of the metatable (always a table) if it has one.
/// The values travel in the replay words of the exit area, in [`replay_srcs`] order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayTab {
    /// The slot that holds the table.
    pub slot: u16,
    /// Further slots that hold it.
    pub aliases: Vec<u16>,
    /// `NEWTABLE` operand `B`.
    pub b: u32,
    /// `(key address, value type)` in insertion order.
    pub fields: Vec<(u64, Ty)>,
    /// The metatable's type ([`Ty::Tab`]) when the table gets one.
    pub mt: Option<Ty>,
}

/// Section 52 (`resink`): the tables of `s` as a side trace would replay them, or `None` when `s` cannot be replayed: a sunk table with an array part, a
/// field whose value type is not static (a string of either variant) or not a Lua value, or more replay words than [`super::RP_MAX`].
pub fn replay_tabs(s: &ExitSnap) -> Option<Vec<ReplayTab>> {
    replay_tabs_why(s).ok()
}

/// Section 191AZ: [`replay_tabs`] with the reason of a refusal (the name of the failing condition, for the diagnostic tally).
pub fn replay_tabs_why(s: &ExitSnap) -> Result<Vec<ReplayTab>, &'static str> {
    if s.sunk.is_empty() {
        return Err("no-sunk");
    }
    if !s.usable {
        return Err("unusable-snap");
    }
    if s.top.is_some() {
        return Err("top");
    }
    if s.link_cell != 0 {
        return Err("link-cell");
    }
    let mut n = 0usize;
    let mut v = Vec::with_capacity(s.sunk.len());
    for t in &s.sunk {
        if t.c != 0 {
            return Err("array-part");
        }
        let mut fields = Vec::with_capacity(t.fields.len());
        for f in &t.fields {
            if f.tag == TAG_DYN_STR || f.tag == TAG_DYN_NUM {
                return Err("dyn-field");
            }
            let Some(ty) = ty_of_tag(f.tag) else {
                return Err("field-type-not-static");
            };
            if ty == Ty::Nil {
                return Err("nil-field");
            }
            fields.push((f.key, ty));
        }
        let mt = match t.mt {
            Some((tag, _)) if ty_of_tag(tag) == Some(Ty::Tab) => Some(Ty::Tab),
            Some(_) => return Err("mt-not-table"),
            None => None,
        };
        n += fields.len() + usize::from(mt.is_some());
        v.push(ReplayTab {
            slot: t.slot,
            aliases: t.aliases.clone(),
            b: t.b,
            fields,
            mt,
        });
    }
    if n <= super::RP_MAX {
        Ok(v)
    } else {
        Err("rp-max")
    }
}

/// Section 52: where the values of the replay words of `s` are at its exit (fields of every sunk table in order, each table's metatable behind its
/// fields): replay word `i` holds `read_src(srcs[i])`.
pub fn replay_srcs(s: &ExitSnap) -> Vec<ValSrc> {
    let mut v = Vec::new();
    for t in &s.sunk {
        v.extend(t.fields.iter().map(|f| f.src));
        if let Some((_, src)) = t.mt {
            v.push(src);
        }
    }
    v
}

/// Section 52: the machine code that copies the replay values of `s` into the replay words, reading every register from the exit area (the stub stored
/// them there with [`sunk_save_ops`] first); uses `V6` only.
pub fn replay_copy_ops(s: &ExitSnap) -> Vec<Op> {
    let mut v = Vec::new();
    for (i, src) in replay_srcs(s).into_iter().enumerate() {
        let from = match src {
            ValSrc::Reg(r) => Some(area_m(exit_area::GPR + 8 * usize::from(r))),
            ValSrc::Xmm(x) => Some(area_m(exit_area::XMM + 8 * usize::from(x))),
            ValSrc::Spill(k) => Some(area_m(exit_area::SPILL + 8 * usize::from(k))),
            ValSrc::Imm(c) => {
                v.push(Op::Mov(6, c));
                None
            }
            ValSrc::Stack(_) => unreachable!("a home only restores stack slots"),
        };
        if let Some(m) = from {
            v.push(Op::Ld {
                dst: 6,
                w: W::B8,
                m,
            });
        }
        // (MUTANT `resink_copy_skip`: the last replay word keeps a stale value)
        if mutants::active("resink_copy_skip") && i + 1 == replay_srcs(s).len() {
            continue;
        }
        v.push(Op::St {
            w: W::B8,
            m: area_m(exit_area::RP + 8 * i),
            src: Src::V(6),
        });
    }
    v
}

/// Section 52: the handler's twin of [`replay_copy_ops`] (the shared exit routine stored every register in the area).
pub fn replay_fill(s: &ExitSnap, area: &mut ExitArea) {
    for (i, src) in replay_srcs(s).into_iter().enumerate() {
        area.rp[i] = read_src(area, src);
    }
}

/// J1-2: may the inline stub of `s` materialise its sunk tables itself (through [`jit_tr_mat`])? Frameless, no `top`, no link.
pub fn sunk_stub_ok(s: &ExitSnap) -> bool {
    !s.sunk.is_empty() && s.frames.is_empty() && s.top.is_none() && s.usable && s.link_cell == 0
}

/// TR26c: creates the sunk tables of `s` after [`restore`] wrote the snapshot slots. Runs with the collector stopped
/// (`GCSTP_GC`): each table is allocated with the `NEWTABLE`'s sizes, stored into its slot at once, then gets its fields
/// in insertion order through the table's own `set_str` (same sizes and order give the interpreter's node layout), and
/// its bytes move from virtual to real accounting.
///
/// Returns `false` when a host allocation failed (TR29.3: the caller raises the Lua memory error at the exit's landing
/// pc): the tables created so far are in their slots, the others are not created (their slots keep the values the
/// restore found), the collector is re-enabled and the virtual bytes of the tables not created stay charged (dead,
/// credited at the next cycle end like any dead sunk table).
///
/// # Safety
/// `ctx` and `area` as for [`restore`]; the key addresses of the fields are live interned short strings and the
/// collectable values are live objects of this state.
pub unsafe fn materialise(st: &mut State, ctx: &RestoreCtx, s: &ExitSnap, area: &ExitArea) -> bool {
    // SAFETY: `root` is the live running frame (contract of `restore`).
    let base = unsafe { (*ctx.root).func.0 } + 1;
    // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
    let mattpl = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).mattpl } != 0;
    let heap = st.heap();
    let oldstp = heap.gc_stp();
    heap.gc_set_stp(oldstp | rn_core::gc::GCSTP_GC);
    // the failure exit: re-enables the collector (the virtual bytes of the table that was not created were credited already:
    // it never existed, neither virtually)
    macro_rules! mat_failed {
        () => {{
            if !mutants::active("sink_no_gcstp") {
                heap.gc_set_stp(oldstp);
            }
            false
        }};
    }
    let put = |slot: u16, tag: u64, payload: u64| {
        let idx = base + usize::from(slot);
        assert!(idx < ctx.stack_size, "sunk slot beyond the stack");
        // SAFETY: `idx < stack_size` (checked above): the 16-byte slot is inside the stack.
        unsafe {
            let p = ctx.stack0.wrapping_add(idx * 16);
            p.cast::<u64>().write_unaligned(tag);
            p.add(8).cast::<u64>().write_unaligned(payload);
        }
    };
    super::sink::bump(&super::sink::MATERIALISED, s.sunk.len() as u64);
    for t in &s.sunk {
        let hsize = if t.b > 0 { 1u32 << (t.b - 1) } else { 0 };
        let bytes = rn_core::table::new_table_bytes(t.c, hsize).expect("sunk table size");
        if !mutants::active("sink_no_uncharge") {
            heap.uncharge_virtual(bytes);
        }
        // (section 111A-T, T1: a small hash part and its header as one block, as the `NEWTABLE` of the interpreter builds it; the fault
        // hook counts the two allocations of the two-step path, so an armed hook keeps that path)
        // section 111A-T (`mattpl`): the whole table from the template of its node vector (the same layout: the template is the result of
        // the same insertions into the same hash part)
        let mut stamped = None;
        // (MUTANT `mattpl_never`: no table is stamped)
        if mattpl
            && t.fast
            && rn_core::table::co_size_ok(hsize)
            && t.fields.len() <= 16
            && !mat_fault_armed()
            && !mutants::active("mattpl_never")
        {
            let tpl = t.tpl.0.get_or_init(|| {
                let keys: Option<Vec<rn_core::string::StrRef>> = t
                    .fields
                    .iter()
                    .map(|f| {
                        // SAFETY: `Value` is `repr(C)` `{ tag word, payload }`; the key is a live interned short string (contract).
                        unsafe {
                            std::mem::transmute::<[u64; 2], Value>([
                                u64::from(ctb(LUA_VSHRSTR)),
                                f.key,
                            ])
                        }
                        .as_strref()
                    })
                    .collect();
                keys.and_then(|k| rn_core::table::table_template(&k, hsize))
                    .map(Box::new)
            });
            if let Some(tpl) = tpl {
                // SAFETY: only the first `t.fields.len()` elements are written and read.
                let mut vals: [std::mem::MaybeUninit<Value>; 16] =
                    unsafe { std::mem::MaybeUninit::uninit().assume_init() };
                for (v, f) in vals.iter_mut().zip(&t.fields) {
                    // SAFETY: `Value` is `repr(C)` `{ tag word, payload }`; the value is a number, boolean or live object (contract).
                    v.write(unsafe {
                        std::mem::transmute::<[u64; 2], Value>(if f.tag == TAG_DYN_NUM {
                            let (t, p) = dyn_num_value(read_src(area, f.src), read_src(area, f.k));
                            [t, p]
                        } else {
                            [u64::from(f.tag), read_src(area, f.src)]
                        })
                    });
                }
                // SAFETY: the first `t.fields.len()` elements were initialized above; the template's keys are the
                // fields' keys (live interned short strings), the values live objects (contract).
                let vslice = unsafe {
                    std::slice::from_raw_parts(vals.as_ptr().cast::<Value>(), t.fields.len())
                };
                stamped = unsafe { heap.new_table_tpl(tpl, vslice) };
                if stamped.is_some() {
                    super::sink::bump(&MAT_STAMPED, 1);
                }
            }
        }
        let co = if stamped.is_none() && t.c == 0 && !mat_fault_armed() {
            heap.new_table_co(hsize)
        } else {
            stamped
        };
        let tab = match co {
            Some(tab) => tab,
            None => {
                let tab = match (mat_fault(), heap.new_table()) {
                    (false, Ok(tab)) => tab,
                    _ => return mat_failed!(),
                };
                if (t.b != 0 || t.c != 0) && (mat_fault() || tab.resize(heap, t.c, hsize).is_err())
                {
                    // (the half-built table is garbage; it is not rooted anywhere)
                    return mat_failed!();
                }
                tab
            }
        };
        let tag = u64::from(ctb(LUA_VTABLE));
        let ptr = tab.as_ptr() as u64;
        put(t.slot, tag, ptr);
        let mut inserted = false;
        let n = if stamped.is_some() {
            0 // (the template stored every field)
        } else {
            t.fields.len()
        };
        for k in 0..n {
            // (MUTANT `sinkfast_order_reversed`: the fields go in backwards: another node layout, another `next` order)
            let f = &t.fields[if mutants::active("sinkfast_order_reversed") {
                n - 1 - k
            } else {
                k
            }];
            // SAFETY: `Value` is `repr(C)` `{ tag word, payload }`; the key is a live interned short string and the
            // value a number, boolean or live object (contract).
            let (kv, v) = unsafe {
                (
                    std::mem::transmute::<[u64; 2], Value>([u64::from(ctb(LUA_VSHRSTR)), f.key]),
                    std::mem::transmute::<[u64; 2], Value>(if f.tag == TAG_DYN_NUM {
                        let (t, p) = dyn_num_value(read_src(area, f.src), read_src(area, f.k));
                        [t, p]
                    } else {
                        [u64::from(f.tag), read_src(area, f.src)]
                    }),
                )
            };
            let key = kv.as_strref().expect("short string key");
            if mat_fault() {
                return mat_failed!();
            }
            if t.fast {
                // H5: a key that is not in the table yet, a free node for it: `set_str` without its lookup. A nil value stores nothing
                // (as `set_str`); no free node (never, for `fast` tables) is the generic store.
                if v.is_nil() {
                    continue;
                }
                if tab.insert_absent_shortstr(key, &v) {
                    inserted = true;
                    continue;
                }
            }
            if tab.set_str(heap, key, &v).is_err() {
                // (the table is already in its slot: it is rooted, partly filled, and nothing can observe it before the
                // error unwinds the frame)
                return mat_failed!();
            }
        }
        if inserted && !mutants::active("sinkfast_flags_skip") {
            // (what every `set_str` insertion does: a key may be a metamethod name; the table is a fresh one, `flags` are all "absent")
            tab.invalidate_tm_cache();
        }
        if let Some((mtag, msrc)) = t.mt {
            // BUNDLE-2: the `setmetatable` of the sunk table (the trace guarded that the metatable has no `__gc`: no finalizer to register)
            // SAFETY: `Value` is `repr(C)` `{ tag word, payload }`; the metatable is a live table (a value of the trace).
            let mv = unsafe {
                std::mem::transmute::<[u64; 2], Value>([u64::from(mtag), read_src(area, msrc)])
            };
            if let Some(m) = mv.as_table() {
                if !mutants::active("sinkmt_no_mt_materialise") {
                    tab.set_metatable(Some(m));
                    heap.barrier(tab.as_ptr().cast(), &mv);
                }
            }
        }
        if !mutants::active("sink_slots_after_alloc") {
            for &a in &t.aliases {
                put(a, tag, ptr);
            }
        }
    }
    if !mutants::active("sink_no_gcstp") {
        heap.gc_set_stp(oldstp);
    }
    true
}

thread_local! {
    /// Test hook: the n-th (1-based) host allocation of a materialisation fails.
    static MAT_FAULT: Cell<u32> = const { Cell::new(0) };
}

/// Test hook (`set_materialise_fault`): makes the `n`-th host allocation of the materialisations on this OS thread fail
/// (`0` = off). The counter is consumed by failing, so exactly one allocation fails.
#[doc(hidden)]
pub fn set_materialise_fault(n: u32) {
    MAT_FAULT.with(|c| c.set(n));
}

/// Is the fault hook armed (some allocation of this thread's materialisations is going to fail)?
fn mat_fault_armed() -> bool {
    MAT_FAULT.with(|c| c.get() != 0)
}

/// Does the injected fault hit this allocation?
fn mat_fault() -> bool {
    MAT_FAULT.with(|c| match c.get() {
        0 => false,
        1 => {
            c.set(0);
            true
        }
        n => {
            c.set(n - 1);
            false
        }
    })
}

/// A test hook called inside the exit handler.
pub type ProbeFn = fn(&mut State, TrId);

static PROBE_SET: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    /// Test hook: called inside the handler after the exit was counted (and a hot flush requested), while the handler
    /// is still active.
    static PROBE: RefCell<Option<ProbeFn>> = const { RefCell::new(None) };
}

/// Installs (or removes) a probe called inside the exit handler of this OS thread (tests).
#[doc(hidden)]
pub fn set_probe(f: Option<ProbeFn>) {
    PROBE.with(|p| {
        let mut slot = p.borrow_mut();
        match (slot.is_some(), f.is_some()) {
            (false, true) => {
                PROBE_SET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            (true, false) => {
                PROBE_SET.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
            _ => {}
        }
        *slot = f;
    });
}

// ---- the handler ------------------------------------------------------------------------------------------------

/// What [`exit_core`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreOut {
    /// The exit number ([`EXIT_ENTRY`] stripped).
    pub exitno: u32,
    /// The exit was an entry check failure (`exitno` carried [`EXIT_ENTRY`]).
    pub entry: bool,
    /// The site class of the exit.
    pub site: ExitSite,
    /// The exit is a pre-roll exit ([`ExitDesc::pre`]).
    pub pre: bool,
    /// The exit counter after this exit (0 when the trace has no counters).
    pub count: u32,
    /// The landing address written to `args[0]`.
    pub land: u64,
    /// F2a: the exit continues in a side trace (its cell no longer holds the tier-1 landing address).
    pub diverted: bool,
    /// F2a: the exit continues through its cell (a frameless snapshot of a trace that has cells).
    pub diverted_possible: bool,
    /// H3-A: cached `EXIT_BLACK_BIT` from the exit counter word.
    pub black: bool,
}

/// N2c: the segment oracle (`+verify`): `r13` is the entry frame popped `seg_pops` times, its function slot `seg_shift` below the entry's.
/// The entry frame's function slot is read BEFORE `restore` (a restore that rebuilds frames behind the caller reuses the popped frame's
/// `CallInfo` node, which is the entry node itself, and overwrites its `func`): [`seg_oracle_entry_func`] first, [`seg_oracle_check`] after.
///
/// # Safety
/// The entry `CallInfo` stored at the trace's entry is live.
#[cold]
#[inline(never)]
unsafe fn seg_oracle_entry_func(meta: &ExitMeta, area: &ExitArea) -> usize {
    let slot = usize::from(meta.seg_oracle - 1);
    let entry = area.spill[slot] as usize as *mut CallInfo;
    // SAFETY: `entry` was stored by the trace's entry sequence (a live `CallInfo` of the running thread).
    unsafe { (*entry).func.0 }
}

/// # Safety
/// `ctx.root` is the live `CallInfo` the exit runs in; the entry `CallInfo` stored at the trace's entry is live (as a node: only its `previous` chain is read).
#[cold]
#[inline(never)]
unsafe fn seg_oracle_check(
    meta: &ExitMeta,
    snap: &ExitSnap,
    ctx: &RestoreCtx,
    area: &ExitArea,
    entry_func: usize,
) {
    let slot = usize::from(meta.seg_oracle - 1);
    let entry = area.spill[slot] as usize as *mut CallInfo;
    // SAFETY: each `previous` of a live Lua frame is a live node.
    unsafe {
        let mut c = entry;
        for _ in 0..snap.seg_pops {
            c = (*c).previous;
        }
        let want_func = entry_func - usize::from(snap.seg_shift);
        assert_eq!(
            c, ctx.root,
            "segment oracle: r13 is not the entry frame popped {} times",
            snap.seg_pops
        );
        assert_eq!(
            (*ctx.root).func.0,
            want_func,
            "segment oracle: the function slot of the caller frame"
        );
    }
}

/// Is an exit of class `site` that has been taken `n` times reported as hot at threshold `hot` (3.3, 7.9)? Type-guard
/// exits keep reporting from the threshold on (the first report flushes, later ones find a stale id); other exits report
/// exactly once.
pub fn is_hot(site: ExitSite, n: u32, hot: u32) -> bool {
    match site {
        ExitSite::TypeGuard => n >= hot,
        ExitSite::Other | ExitSite::Alloc => n == hot,
    }
}

/// The state-free part of the handler: restores snapshot `area.exitno` of `meta` into `ctx`, counts the exit and
/// leaves the landing address in `area.args[0]`.
///
/// # Safety
/// The contract of [`restore`]; `meta.counters` (when non-null) points at `meta.exits.len()` live cells.
pub unsafe fn exit_core(meta: &ExitMeta, ctx: &RestoreCtx, area: &mut ExitArea) -> CoreOut {
    // SAFETY: contract of this function.
    unsafe { exit_core_ex(meta, ctx, area, true) }
}

/// [`exit_core`]; `count == false`: the exit is restored but not counted (S4: a shape guard whose id was just filled).
///
/// # Safety
/// As [`exit_core`].
pub unsafe fn exit_core_ex(
    meta: &ExitMeta,
    ctx: &RestoreCtx,
    area: &mut ExitArea,
    count_it: bool,
) -> CoreOut {
    let entry = area.exitno & EXIT_ENTRY != 0;
    let exitno = area.exitno & !EXIT_FLAGS;
    let ex = meta.exits[exitno as usize];
    let snap = &meta.snaps[ex.snap as usize];
    let oracle = snap.seg_pops != 0 && meta.seg_oracle != 0;
    // SAFETY: contract of this function (the entry node is live until the restore).
    let entry_func = if oracle {
        unsafe { seg_oracle_entry_func(meta, area) }
    } else {
        0
    };
    // SAFETY: contract of this function.
    let land = unsafe { restore(ctx, snap, snap.code_or(meta.root_code), meta.vb, area) };
    if oracle {
        // SAFETY: contract of this function (`ctx.root` is the live frame the exit runs in).
        unsafe { seg_oracle_check(meta, snap, ctx, area, entry_func) };
    }
    // F2a: a frameless exit continues where its cell says (the tier-1 label, or the entry of a side trace)
    let mut diverted = false;
    let via_cell =
        !meta.cells.is_null() && snap.frames.is_empty() && !mutants::active("exit_cell_ignored");
    let linked = snap.link_cell != 0 && !mutants::active("frame_link_cell_ignored");
    let land = if linked {
        // F2b: a linking exit continues at the dispatch cell of the head it links to
        // SAFETY: `link_cell` is the address of a `Cell<usize>` in the `TrProto` of a prototype this trace depends on
        // (TR32: the trace is flushed before the prototype is freed); the cell is address-stable.
        unsafe { &*(snap.link_cell as *const Cell<usize>) }.get() as u64
    } else if via_cell {
        // SAFETY: `cells` points at `snaps.len()` live cells owned by the trace and `ex.snap` indexed `snaps`.
        let c = unsafe { &*meta.cells.add(ex.snap as usize) }.get() as u64;
        diverted = c != land;
        c
    } else {
        land
    };
    area.args[0] = land;
    let mut count = 0;
    let mut black = false;
    if !meta.counters.is_null() {
        // SAFETY: `counters` points at `exits.len()` cells owned by the (live) trace and `exitno` indexed `exits`.
        let c = unsafe { &*meta.counters.add(exitno as usize) };
        let old = c.get();
        black = old & super::cache::EXIT_BLACK_BIT != 0;
        if count_it {
            count = super::cache::exit_count(old).saturating_add(1);
            c.set(count | (old & super::cache::EXIT_BLACK_BIT));
        }
    }
    CoreOut {
        exitno,
        entry,
        site: ex.site,
        pre: ex.pre,
        count,
        land,
        diverted,
        diverted_possible: via_cell,
        black,
    }
}

/// What the handler did (tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handled {
    /// The trace that exited.
    pub id: TrId,
    /// What [`exit_core`] reported.
    pub out: CoreOut,
    /// The exit reached the hot threshold and a flush was requested.
    pub flushed: bool,
    /// F2a: the exit reached the hot threshold and a side recording was started at its pc: the handler left the budget
    /// in the interpreter's state and `args[0]` is 0 (the shared routine returns to the interpreter).
    pub side_started: bool,
    /// F8 (TR29.3): materialising a sunk table failed to allocate; the memory error is recorded (`jit_hooks::set_error`)
    /// and the shared exit routine leaves compiled code with [`JitExit::Error`].
    pub mem_error: bool,
    /// Section 122B.1: a poll exit took its deferred collector step and resumes the trace behind the poll (the shared exit routine's resume path).
    pub resumed: bool,
}

/// The exit handler: finds the trace of `area.trace_id`, restores snapshot `area.exitno`, counts the exit and reports a
/// hot one, and leaves the landing address in `area.args[0]`. Flushes requested here are deferred (TR18: the handler
/// was entered from the trace's own block). The area is the one [`exit_area::FROM_R15`] bytes behind the budget word.
///
/// # Safety
/// `th` is the live thread pinned in `r12`, `ci` its running Lua frame (`r13`), `budget` the budget word (`r15`) of a
/// block whose exit area follows it, holding the registers saved by the shared routine; the contract of [`restore`]
/// applies. `budget` must have provenance over the word and the area (the whole `JitData` prefix).
pub unsafe fn exit_entry(th: *mut Thread, ci: *mut CallInfo, budget: *mut i32) -> Handled {
    // SAFETY: the contract of this function.
    unsafe { exit_entry_ex(th, ci, budget, None) }
}

/// [`exit_entry`]; `emu` (section 136X.2): the exit's deferred stub is not assembled yet: the exit is counted as that stub counts it ([`stub_step`]) and
/// reaches the policy only where the stub would have called the handler.
///
/// # Safety
/// As [`exit_entry`].
#[cold]
#[inline(never)]
unsafe fn exit_shape_cold(
    st: &mut State,
    meta: &ExitMeta,
    area: &mut ExitArea,
    id: TrId,
    dp: *mut crate::rt::JitData,
    lazy_left: bool,
) -> (Option<Handled>, bool, bool) {
    if !lazy_left && !meta.shape_back.is_empty() && !mutants::active("shaperes_never") {
        let k = meta.exits[(area.exitno & !EXIT_FLAGS) as usize].snap;
        let back = meta.shape_back.iter().find(|e| e.0 == k).map_or(0, |e| e.1);
        if back != 0 {
            // section 122B.1: fill the zero id and resume at the guard's key compares with the registers of the exit (nothing was restored)
            // SAFETY: the cold path of the guard stored the live node vector and its `lsizenode` (`args[1]`, `args[2]`).
            unsafe {
                cache::shape_fill(
                    area.args[1] as *mut rn_core::table::Node,
                    area.args[2] as u8,
                );
            }
            area.shape_fills += 1;
            // SAFETY: `dp` is the live per-state `JitData` (from `exit_enter`); read-only.
            let budget = u64::from(unsafe { (&(*dp).tr.cfg.limits).shapedemote });
            if area.shape_fills >= budget && !mutants::active("shape_demote_never") {
                area.shape_nofill = 1;
            }
            let _ = cache::shape_miss(st, id);
            SHAPE_RESUMES.with(|c| c.set(c.get() + 1));
            area.args[0] = back as u64;
            cache::handler_leave_d(dp);
            let ex = meta.exits[(area.exitno & !EXIT_FLAGS) as usize];
            return (
                Some(Handled {
                    id,
                    out: CoreOut {
                        exitno: area.exitno & !EXIT_FLAGS,
                        entry: false,
                        site: ex.site,
                        pre: ex.pre,
                        count: 0,
                        land: 0,
                        diverted: false,
                        diverted_possible: false,
                        black: false,
                    },
                    flushed: false,
                    side_started: false,
                    mem_error: false,
                    resumed: true,
                }),
                false,
                true,
            );
        }
    }
    // SAFETY: the cold path of the guard stored the live node vector and its `lsizenode` (`args[1]`, `args[2]`).
    let before = unsafe {
        cache::shape_fill(
            area.args[1] as *mut rn_core::table::Node,
            area.args[2] as u8,
        )
    };
    // MUTANT `shape_miss_counts_hot`: the miss of a zero id counts towards hotness like an ordinary exit
    let count_it = before == 0 && mutants::active("shape_miss_counts_hot");
    // the budget of fills: past it the cold paths of the shape guards stop calling the handler for a zero id
    area.shape_fills += 1;
    // SAFETY: `dp` is live (from `exit_enter`); read-only.
    let budget = u64::from(unsafe { (&(*dp).tr.cfg.limits).shapedemote });
    if area.shape_fills >= budget && !mutants::active("shape_demote_never") {
        area.shape_nofill = 1;
    }
    (None, true, count_it)
}

#[cold]
#[inline(never)]
unsafe fn exit_sink_mem_err(
    st: &mut State,
    area: &mut ExitArea,
    id: TrId,
    out: CoreOut,
) -> Handled {
    jit_hooks::set_error(st, rn_core::status::Status::ErrMem);
    cache::handler_leave(st);
    area.args[0] = 0;
    Handled {
        id,
        out,
        flushed: false,
        side_started: false,
        mem_error: true,
        resumed: false,
    }
}

#[cold]
#[inline(never)]
unsafe fn exit_alloc_storm_cold(
    st: &mut State,
    meta: &ExitMeta,
    id: TrId,
    ci: *mut CallInfo,
    budget: *mut i32,
) -> bool {
    // P-B: the exit-storm rule (allocation exits that come about once per iteration give the loop back to tier 1)
    // SAFETY: `budget` is the live budget word (contract).
    let flushed = cache::alloc_storm(st, id, unsafe { budget.read() });
    if !flushed {
        // SAFETY: `ci` is the trace's live root frame (contract of this function).
        let key = unsafe { Ci::from_raw(ci) }.r().savedpc as usize;
        let (mk, mv) = meta.root_loop_memo.get();
        let in_loop = if mk == key && key != 0 {
            mv
        } else {
            let v = root_frame_in_loop(st, ci);
            meta.root_loop_memo.set((key, v));
            v
        };
        let root = (!in_loop).then(|| {
            // SAFETY: `ci` is the trace's live root frame (contract of this function).
            unsafe { Ci::from_raw(ci) }
        });
        crate::rt::arm_tick_enter_only(st, root);
    }
    flushed
}

#[cold]
#[inline(never)]
unsafe fn exit_mat_cold(
    st: &mut State,
    meta: &ExitMeta,
    ctx: &RestoreCtx,
    area: &mut ExitArea,
    id: TrId,
    snap_k: usize,
) -> (usize, bool, bool) {
    let rc_now = if meta.cells.is_null() {
        0
    } else {
        cache::rcell_of(st, id, snap_k).unwrap_or(0)
    };
    let cell_v = if meta.cells.is_null() {
        0
    } else {
        // SAFETY: `cells` points at live cells of the trace.
        unsafe { &*meta.cells.add(snap_k) }.get()
    };
    let mat_deferred = rc_now != 0 && cell_v == rc_now && !mutants::active("resink_handler_mat");
    let ok = if !mat_deferred {
        // SAFETY: contract of this function; the snapshot slots are written, nothing allocated since.
        unsafe { materialise(st, ctx, &meta.snaps[snap_k], area) }
    } else {
        true
    };
    (rc_now, mat_deferred, ok)
}

/// # Safety
/// `th` must be a live running thread, `ci` its current `CallInfo`, and `budget` must point
/// to the budget word followed by the initialised [`ExitArea`] inside the same allocation.
pub unsafe fn exit_entry_ex(
    th: *mut Thread,
    ci: *mut CallInfo,
    budget: *mut i32,
    emu: Option<StubCount>,
) -> Handled {
    // SAFETY: `th` is the live running thread (contract).
    let mut st = unsafe { jit_hooks::state_from_thread(th.cast()) };
    // SAFETY: the area follows the budget word inside the same allocation (contract); nothing else accesses it.
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<ExitArea>()
    };
    // The `Arc` keeps the metadata alive while the handler runs, even if the trace is flushed meanwhile.
    // P-L: the metadata is borrowed from the trace body, not reference counted (`cache::exit_meta_ptr`); the handler
    // marks itself active right below, before the pointer is used
    let (id, meta, dp) = cache::exit_enter(&mut st, area.trace_id).unwrap_or_else(|| {
        panic!(
            "exit of a trace without attached metadata (`cache::attach_exits`): slot {} exit {:#x} is {}",
            area.trace_id,
            area.exitno,
            cache::slot_kind(&mut st, area.trace_id)
        )
    });
    // SAFETY: `exit_enter` incremented `in_handler`: flushes are deferred, so the trace body (which owns the `Arc`) outlives this
    // function; the pointer came from a live `Arc` and the metadata is immutable.
    let meta: &ExitMeta = unsafe { &*meta };
    // BUNDLE-K L1: a lazy region is completed first (every exit path of a lazy-aware trace that reaches the handler)
    let lazy_left =
        meta.lazy && area.lazy_root != 0 && !mutants::active("lazy_leave_in_handler_skip");
    if lazy_left {
        // SAFETY: contract of this function (`ci` is the innermost frame `r13`).
        unsafe { lazy_leave(th, ci, area, 0) };
    }
    let th8 = th.cast::<u8>();
    let ctx = RestoreCtx {
        stack0: st.slot_ptr(StkId(0)).cast(),
        stack_size: st.stack_size(),
        hooked: st.hook_mask() != 0,
        root: ci,
        th_ci: th8.wrapping_add(thr::CI).cast(),
        th_top: th8.wrapping_add(thr::TOP).cast(),
        ncalls: th8.wrapping_add(rn_core::jit_hooks::thread::NCALLS).cast(),
        budget,
    };
    if area.exitno & EXIT_POLL != 0 {
        // SAFETY: contract of this function; `handler_enter` has run.
        return unsafe { poll_exit(&mut st, meta, &ctx, area, id, ci, lazy_left) };
    }
    // S1: the thread's `nCcalls` before a restore that counts metamethod frames (a frame-cell exit unwinds it again)
    let ncalls0 = if ctx.ncalls.is_null() {
        0
    } else {
        // SAFETY: `ncalls` is `&thread.ncalls` of the live thread (contract).
        unsafe { ctx.ncalls.read() }
    };
    // S4: a shape-guard exit: fill the layout id of the node vector the cold path stored; an id that was 0 is not an exit of the trace's own making (not counted)
    let (mut shape_miss, mut count_it) = (false, true);
    if area.exitno & EXIT_SHAPE != 0 {
        // SAFETY: contract of this function; `dp` is live.
        let (ret, sm, ci_flag) = unsafe { exit_shape_cold(&mut st, meta, area, id, dp, lazy_left) };
        if let Some(h) = ret {
            return h;
        }
        shape_miss = sm;
        count_it = ci_flag;
    }
    // Section 136X.2: the counting of the stub that is not assembled yet; a quiet exit is restored without a report
    let mut quiet = false;
    if let (Some(k), false) = (emu, meta.counters.is_null()) {
        let exitno = (area.exitno & !EXIT_FLAGS) as usize;
        let sk = meta.exits[exitno].snap as usize;
        // SAFETY: `counters` points at `exits.len()` cells owned by the (live) trace, `cells` at its cells (twice as many with carry cells).
        let c = unsafe { &*meta.counters.add(exitno) };
        let cellv = if meta.cells.is_null() {
            0
        } else {
            unsafe { &*meta.cells.add(sk) }.get()
        };
        let carryv = match k {
            StubCount::Inline { carry: true, .. } if !meta.cells.is_null() => {
                // SAFETY: a stub with a carry path exists only with the carry cells behind the exit cells.
                unsafe { &*meta.cells.add(meta.snaps.len() + sk) }.get()
            }
            _ => 0,
        };
        // SAFETY: `dp` is live (from `exit_enter`); read-only.
        let hot = unsafe { (*dp).tr.cfg.hot_exit };
        let (w, step) = stub_step(k, c.get(), hot, cellv, carryv, ctx.hooked);
        c.set(w);
        if step != StubStep::Handler {
            quiet = true;
            count_it = false;
        }
    }
    // SAFETY: contract of this function.
    let out = unsafe { exit_core_ex(meta, &ctx, area, count_it) };
    // Section 52 (`resink`): an exit that continues in a side trace keeping its sunk tables sunk does not materialise them (the side trace takes the
    // field values from the replay words); the decision is made again after the policy, which may flush the side trace or start a recording: then the
    // tables are made before anything can look at the frame
    let snap_k = meta.exits[out.exitno as usize].snap as usize;
    let cell_of = |k: usize| unsafe { &*meta.cells.add(k) }.get();
    let (rc_now, mut mat_deferred) = if !meta.snaps[snap_k].sunk.is_empty() {
        // SAFETY: contract of this function.
        let (rc, md, ok) = unsafe { exit_mat_cold(&mut st, meta, &ctx, area, id, snap_k) };
        if !ok && !mutants::active("sink_mem_error_dropped") {
            return unsafe { exit_sink_mem_err(&mut st, area, id, out) };
        }
        (rc, md)
    } else {
        (0, false)
    };
    if out.site == ExitSite::Other
        && !out.entry
        && !out.pre
        && (out.black
            || (mutants::active("black_exit_report")
                && cache::exit_is_black(&mut st, id, out.exitno as usize)))
        && {
            let sn = &meta.snaps[meta.exits[out.exitno as usize].snap as usize];
            !sn.frames.is_empty() && sn.sunk.is_empty()
        }
    {
        // SAFETY: the per-state data is live.
        unsafe { (*crate::rt::data_ptr(&mut st)).tr.stats.black_handled += 1 };
    }
    let mut flushed = false;
    let mut side_started = false;
    let mut interp_rem = 0u32;
    if shape_miss {
        flushed = cache::shape_miss(&mut st, id);
    }
    if out.site == ExitSite::Alloc && !out.entry && !quiet {
        // SAFETY: contract of this function.
        flushed = unsafe { exit_alloc_storm_cold(&mut st, meta, id, ci, budget) };
    }
    if out.count > 0 && !flushed {
        // H3-A: skip the full hot-exit policy on already-blacklisted exits (only check unroll doom).
        if out.black && !mutants::active("black_exit_report") {
            if cache::unroll_doom_check(&mut st, id) {
                flushed = true;
            }
        } else {
            // SAFETY: `dp` is live (from `exit_enter`); read-only.
            let hot = unsafe { (*dp).tr.cfg.hot_exit };
            // a side trace is tried at exactly `hot` (the inline counter diverts once per arming); the prototype's flush
            // rule of type-guard exits keeps reporting from the threshold on
            if is_hot(out.site, out.count, hot)
                || out.count == hot
                || (out.count > hot && out.count % hot == 0 && out.count / hot <= 1024)
            {
                // SAFETY: `ci` is the running Lua frame of the exiting trace (contract).
                let ci = unsafe { Ci::from_raw(ci) };
                match cache::exit_hot_policy(&mut st, ci, id, &out, meta) {
                    cache::HotAction::None => {}
                    cache::HotAction::Flushed => flushed = true,
                    cache::HotAction::Interp(rem) => {
                        side_started = true;
                        interp_rem = rem;
                    }
                }
            }
        }
    }
    if !flushed
        && !side_started
        && out.pre
        && !out.entry
        && out.count > 0
        && out.count % INEFF_EXITS == 0
    {
        // Q2: a pre-roll site took another INEFF_EXITS exits: do most entries of the head leave before one iteration?
        // SAFETY: `ci` is the running Lua frame of the exiting trace (contract).
        flushed = cache::pre_exit_check(&mut st, unsafe { Ci::from_raw(ci) }, id, meta);
    }
    if !flushed
        && !side_started
        && !out.entry
        && out.count > 0
        && out.count % CHAIN_EXITS == 0
        && out.site == ExitSite::Other
    {
        // P3: a callee-guard exit with a side trace attached took another CHAIN_EXITS exits: is its chain in a bad order? (flushes the child subtree of the exit only: the
        // continuation cell is re-read below, like after any policy flush)
        flushed = cache::chain_check(&mut st, id, meta.exits[out.exitno as usize].snap as usize);
    }
    if out.entry && !side_started {
        // an entry check failed through the generic stub: the threshold test of the inline path (3.3). The flush is
        // deferred (`handler_enter`); nothing of the trace's metadata is used afterwards.
        // SAFETY: `ci` is the running Lua frame of the exiting trace (contract).
        cache::entry_fail_hot_id(&mut st, unsafe { Ci::from_raw(ci) }, id);
    }
    if mat_deferred && (side_started || flushed || cell_of(snap_k) != rc_now) {
        // (section 52: the side trace is not where the exit continues any more: the tables are made now, the frame is still the restored one)
        mat_deferred = false;
        // SAFETY: as for the materialisation above: the snapshot slots are written, the policy allocated nothing in this frame.
        let ok = unsafe { materialise(&mut st, &ctx, &meta.snaps[snap_k], area) };
        if !ok && !mutants::active("sink_mem_error_dropped") {
            jit_hooks::set_error(&mut st, rn_core::status::Status::ErrMem);
            cache::handler_leave(&mut st);
            area.args[0] = 0;
            return Handled {
                id,
                out,
                flushed,
                side_started: false,
                mem_error: true,
                resumed: false,
            };
        }
    }
    if PROBE_SET.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        if let Some(p) = PROBE.with(|p| *p.borrow()) {
            p(&mut st, id);
        }
    }
    if side_started {
        // the interpreter takes over at `savedpc`: tier 1 would give the prepaid rest of the block back before it
        // leaves (after the probe: observers see the budget word of the tier-1 label, as for every other exit)
        // SAFETY: `budget` is the live budget word (contract).
        unsafe {
            let b = budget.read();
            let rem = if mutants::active("side_interp_no_rem") {
                0
            } else {
                interp_rem
            };
            budget.write(b.wrapping_add(rem as i32));
        }
        area.args[0] = 0;
    }
    if !side_started
        && meta.snaps[meta.exits[out.exitno as usize].snap as usize].link_cell != 0
        && !mutants::active("frame_link_cell_ignored")
    {
        // F2b: the policy above may have flushed the target of the link: continue where its cell says *now*
        // SAFETY: as in `exit_core`.
        area.args[0] = unsafe {
            &*(meta.snaps[meta.exits[out.exitno as usize].snap as usize].link_cell
                as *const Cell<usize>)
        }
        .get() as u64;
    } else if !side_started
        && !meta.cells.is_null()
        && meta.frame_cells
        && meta.snaps[meta.exits[out.exitno as usize].snap as usize].frame_side_ok()
    {
        // S1: a frameful exit with a side trace attached continues in it with the frames virtual again: the restore above
        // rebuilt them (the handler is the slow path; the inline stub never builds them), so unwind to the root frame. A flush
        // of the family by the policy above put the cell back to 0: land at the tier-1 label with the frames as restored.
        let ex = meta.exits[out.exitno as usize];
        // SAFETY: as for the frameless cells below.
        let c = unsafe { &*meta.cells.add(ex.snap as usize) }.get() as u64;
        if c != 0 && c != meta.snaps[ex.snap as usize].land_addr {
            // SAFETY: `ci` is the live root frame; `th_ci` / `th_top` point into the live thread (contract of `restore`).
            unsafe {
                if !mutants::active("frame_cell_unwind_skip") {
                    ctx.th_ci.write(ctx.root);
                    ctx.th_top.write((*ctx.root).top.0);
                }
                if !ctx.ncalls.is_null() {
                    ctx.ncalls.write(ncalls0);
                }
            }
            area.args[0] = c;
        }
    } else if !side_started && out.diverted_possible {
        // F2a (TR18): the policy above may have flushed this trace and its side traces (their exit cells now hold the
        // tier-1 addresses): continue where the cell says *now*
        let ex = meta.exits[out.exitno as usize];
        // SAFETY: `cells` points at live cells of the trace (kept alive by the `Arc`d metadata and the deferred
        // retirement of TR18) and `ex.snap` indexed them.
        area.args[0] = unsafe { &*meta.cells.add(ex.snap as usize) }.get() as u64;
    }
    // Section 52 (`resink`): the exit continues in a side trace that keeps the exit's sunk tables sunk: it reads their field values from the replay words
    if mat_deferred {
        assert!(
            !side_started && area.args[0] != 0 && area.args[0] == rc_now as u64,
            "resink: a deferred materialisation without its side trace"
        );
        replay_fill(&meta.snaps[snap_k], area);
    }
    cache::handler_leave_d(dp);
    Handled {
        id,
        out,
        flushed,
        side_started,
        mem_error: false,
        resumed: false,
    }
}

thread_local! {
    /// Section 122B.1: poll exits that resumed their trace behind the poll (statistics, `RUSTYNAIL_JIT_VERBOSE` and the tests).
    pub static POLLGC_RESUMES: Cell<u64> = const { Cell::new(0) };
    /// Section 122B.1: shape guards' zero-id exits that resumed their trace at the guard's key compares.
    pub static SHAPE_RESUMES: Cell<u64> = const { Cell::new(0) };
    /// Section 122B.1 (`uvkroot`): closures made collector roots by installed traces.
    pub static UVK_ROOTS: Cell<u64> = const { Cell::new(0) };
}

/// P-L: the handler of a poll exit ([`EXIT_POLL`]): the trace found `state::TRACE_POLL` set at its loop head (or link).
/// Restores the snapshot (a head: it lands at a pre-count label, so the budget word needs no further adjustment),
/// creates its sunk tables, does not count the exit, sets `ci.trap` and leaves compiled code for the interpreter at the
/// snapshot's pc (landing address 0, like a started side recording). The poll word is cleared last, **before** the
/// interpreter examines `INTERRUPT` and the hooks (and after the `+emuverify` probe, whose emulation reads it).
///
/// # Safety
/// As [`exit_entry`]; `handler_enter` has run and `meta` is the metadata of trace `id`.
unsafe fn poll_exit(
    st: &mut State,
    meta: &ExitMeta,
    ctx: &RestoreCtx,
    area: &mut ExitArea,
    id: TrId,
    ci: *mut CallInfo,
    lazy_left: bool,
) -> Handled {
    let exitno = area.exitno & !EXIT_FLAGS;
    let ex = meta.exits[exitno as usize];
    let snap = &meta.snaps[ex.snap as usize];
    // section 122B.1 (`gcdefer` bit 2): the address behind the poll, where a poll that only had a collector step to take resumes the trace; what the
    // restore below changes besides the stack slots (the budget word, the thread's `ci` / `top`, the frame's `savedpc`) is put back then
    let back = if lazy_left || !snap.frames.is_empty() || !st.g().heap.jit_defer() {
        0
    } else {
        meta.poll_back
            .iter()
            .find(|e| e.0 == ex.snap)
            .map_or(0, |e| e.1)
    };
    // SAFETY: `budget`, `th_ci`, `th_top` point into the live JitData / thread and `ci` is the live root frame (contract).
    let saved = (back != 0).then(|| unsafe {
        (
            ctx.budget.read(),
            ctx.th_ci.read(),
            ctx.th_top.read(),
            (*ci).savedpc,
            st.slot_ptr(StkId(0)) as usize,
            st.nci(),
        )
    });
    // SAFETY: contract of this function (the contract of `restore`).
    let land = unsafe { restore(ctx, snap, snap.code_or(meta.root_code), meta.vb, area) };
    let out = CoreOut {
        exitno,
        entry: false,
        site: ex.site,
        pre: ex.pre,
        count: 0,
        land: 0,
        diverted: false,
        diverted_possible: false,
        black: false,
    };
    if !snap.sunk.is_empty() {
        // SAFETY: as for any exit: the snapshot slots are written, nothing allocated since.
        let ok = unsafe { materialise(st, ctx, snap, area) };
        if !ok {
            jit_hooks::set_error(st, rn_core::status::Status::ErrMem);
            cache::handler_leave(st);
            area.args[0] = 0;
            return Handled {
                id,
                out,
                flushed: false,
                side_started: false,
                mem_error: true,
                resumed: false,
            };
        }
    }
    // section 116.3 (`gcdefer`): the collector step a trace allocation deferred to this poll, with the frame's slots restored
    let deferred = st.g().heap.jit_defer() && st.g().heap.gc_due();
    let grave0 = cache::grave_len(st);
    if deferred {
        // SAFETY: `ci` is the running Lua frame of the exiting trace (contract).
        let top = unsafe { Ci::from_raw(ci) }.r().top;
        st.set_top(top);
        st.gc_step_deferred();
        if let Some(t) = snap.top {
            let base = unsafe { Ci::from_raw(ci) }.r().func.0 + 1;
            st.set_top(StkId(base + usize::from(t)));
        }
    }
    // section 122B.1: resume the trace behind the poll when nothing but the step was pending (no hook, interrupt or recording), the step neither
    // moved the stack (the atomic phase may shrink it) nor flushed a trace (a collected closure the trace holds), and the poll was not a stale one
    // that has a step to take still (a finalizer was due)
    if let Some((b0, ci0, top0, pc0, stk0, nci0)) = saved {
        // (the atomic phase may also free spare `CallInfo` nodes the trace's entry checks vouched for)
        let ok = st.hook_mask() == 0
            && st.nci() == nci0
            && !rn_core::state::INTERRUPT.load(std::sync::atomic::Ordering::SeqCst)
            && !jit_hooks::rec_armed()
            && st.slot_ptr(StkId(0)) as usize == stk0
            && cache::grave_len(st) == grave0
            && !st.g().heap.gc_due()
            && !mutants::active("pollgc_never");
        if ok {
            if !mutants::active("poll_exit_flag_kept") {
                rn_core::state::TRACE_POLL.store(0, std::sync::atomic::Ordering::SeqCst);
            }
            // SAFETY: as above.
            unsafe {
                ctx.budget.write(b0);
                ctx.th_ci.write(ci0);
                ctx.th_top.write(top0);
                (*ci).savedpc = pc0;
            }
            POLLGC_RESUMES.with(|c| c.set(c.get() + 1));
            area.args[0] = back as u64;
            cache::handler_leave(st);
            return Handled {
                id,
                out,
                flushed: false,
                side_started: false,
                mem_error: false,
                resumed: true,
            };
        }
    }
    // SAFETY: `ci` is the running Lua frame of the exiting trace (contract).
    if !mutants::active("poll_exit_no_trap") {
        unsafe { Ci::from_raw(ci) }.w().trap = 1;
    }
    area.args[0] = 0;
    if PROBE_SET.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        if let Some(p) = PROBE.with(|p| *p.borrow()) {
            p(st, id);
        }
    }
    if !mutants::active("poll_exit_flag_kept") {
        rn_core::state::TRACE_POLL.store(0, std::sync::atomic::Ordering::SeqCst);
    }
    // section 116.3: when the step was all the poll was for (the word is cleared first: an interrupt or a hook installed from now on sets it
    // again), the exit continues at the snapshot's tier-1 label, which enters the trace again at once, instead of an interpreted iteration
    // (whose position would depend on where the collector's steps fall, and with it what the interpreter counts)
    let resume = (deferred || st.g().heap.jit_defer())
        && land != 0
        && st.hook_mask() == 0
        && !rn_core::state::INTERRUPT.load(std::sync::atomic::Ordering::SeqCst)
        && !jit_hooks::rec_armed();
    if resume {
        let direct = cache::uncount_resume_entry(st, id, snap.pc, snap.frames.is_empty());
        // SAFETY: as above; compiled code continues, nothing for the interpreter to look at
        unsafe { Ci::from_raw(ci) }.w().trap = 0;
        area.args[0] = if direct != 0 { direct as u64 } else { land };
    }
    cache::handler_leave(st);
    Handled {
        id,
        out,
        flushed: false,
        side_started: false,
        mem_error: false,
        resumed: false,
    }
}

/// J1-2: `jit_tr_mat(thread, ci, snap, trace_slot) -> 0 | 1`: the `CallH` target of the inline materialising exit stub. The stub has stored the
/// snapshot's slots, the budget and the registers the sunk tables read (`sunk_save_ops`); this creates the sunk tables (no counting, no
/// policy: the stub counted the exit and left the hot ones to the handler). `1`: a host allocation failed, the memory error is recorded
/// and the frame is in the state of the exit's pc (the stub returns `JitExit::Error`).
///
/// # Safety
/// Called only from such a stub with the running thread and its root Lua frame; `snap` is a frameless snapshot of the live trace `trace_slot`.
pub unsafe extern "C" fn jit_tr_mat(
    th: *mut Thread,
    ci: *mut CallInfo,
    snap: u32,
    trace_slot: u32,
) -> u32 {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `th` is the live thread pinned in `r12`.
        let mut st = unsafe { jit_hooks::state_from_thread(th.cast()) };
        let budget = crate::rt::cnt_ptr(&mut st);
        // SAFETY: the area follows the budget word in the per-state data; nothing else accesses it.
        let area = unsafe {
            &*budget
                .cast::<u8>()
                .add(exit_area::FROM_R15 as usize)
                .cast::<ExitArea>()
        };
        let (trace_id, meta) = cache::exit_meta_ptr(&mut st, trace_slot)
            .expect("inline sunk stub of a trace without metadata");
        let _ = trace_id;
        // SAFETY: the trace is running (its stub called us), so it is live; flushes of it are deferred while it runs.
        let meta: &ExitMeta = unsafe { &*meta };
        let s = &meta.snaps[snap as usize];
        let th8 = th.cast::<u8>();
        let ctx = RestoreCtx {
            stack0: st.slot_ptr(StkId(0)).cast(),
            stack_size: st.stack_size(),
            hooked: st.hook_mask() != 0,
            root: ci,
            th_ci: th8.wrapping_add(thr::CI).cast(),
            th_top: th8.wrapping_add(thr::TOP).cast(),
            ncalls: th8.wrapping_add(rn_core::jit_hooks::thread::NCALLS).cast(),
            budget,
        };
        super::sink::bump(&super::sink::MAT_STUB_CALLS, 1);
        #[cfg(feature = "jit-knobs")]
        if super::sink::diag::on() {
            let cell = if meta.cells.is_null() {
                0
            } else {
                // SAFETY: one live cell per snapshot (as below).
                unsafe { &*meta.cells.add(snap as usize) }.get() as u64
            };
            let rc = cache::rcell_of(&mut st, trace_id, snap as usize).unwrap_or(0) as u64;
            let state = if cell == 0 || cell == s.land_addr {
                "no-side-trace-attached"
            } else if rc == 0 {
                "side-attached-rcell-zero"
            } else if rc == cell {
                "rcell-equals-cell-yet-materialised"
            } else {
                "rcell-differs-from-cell"
            };
            super::sink::diag::mat(s, state);
        }
        super::sink::bump(&super::sink::MAT_STUB_TABLES, s.sunk.len() as u64);
        if !s.frames.is_empty() {
            super::sink::bump(&super::sink::MAT_STUB_FRAMES, 1);
        }
        // SAFETY: the slots were written by the stub, nothing was allocated since (the contract of `materialise`).
        let ok = unsafe { materialise(&mut st, &ctx, s, area) };
        cache::handler_enter(&mut st);
        if !ok {
            // SAFETY: the contract of `restore` (frameless snapshot, live frame).
            unsafe { restore_chain(&ctx, s, s.code_or(meta.root_code)) };
            jit_hooks::set_error(&mut st, rn_core::status::Status::ErrMem);
        }
        cache::handler_leave(&mut st);
        // (MUTANT `sinkmm_unatt_inline`: with the stub's divert also skipped, an exit without a side trace jumps through an empty cell)
        if ok && s.frames.iter().any(|f| f.mm) && !mutants::active("sinkmm_unatt_inline") {
            // Section 52 (`sinkmm`): the stub of a snapshot with metamethod frames continues in the side trace attached to it; if that went away (a
            // flush deferred until `handler_leave`), the frames are rebuilt here (the stub cannot rebuild metamethod frames) and the stub lands in tier 1
            // SAFETY: `cells` holds one live cell per snapshot of the running trace (its stub called us with its own snapshot).
            let c = if meta.cells.is_null() {
                0
            } else {
                unsafe { &*meta.cells.add(snap as usize) }.get() as u64
            };
            if c == 0 || c == s.land_addr {
                // SAFETY: the contract of `restore` (the slots are stored, the frames are virtual, the root frame is live).
                unsafe { restore_chain(&ctx, s, s.code_or(meta.root_code)) };
                return 2;
            }
        }
        u32::from(!ok)
    }));
    match r {
        Ok(v) => v,
        Err(e) => {
            let msg = e
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| e.downcast_ref::<&str>().copied())
                .unwrap_or("<non-string payload>");
            eprintln!("fatal: panic in jit_tr_mat: {msg}");
            std::process::abort();
        }
    }
}

/// `jit_tr_exit(thread, ci, 0, 0) -> 0`: the `CallH` target of the shared exit routine (5.6). The exit area is
/// [`exit_area::FROM_R15`] bytes behind the budget word.
///
// ---- BUNDLE-K L1 (`lazyci`): leaving a lazy region -------------------------------------------------------------------------

/// `flags` bit of [`lazy_leave`] / [`jit_tr_lazy_leave`]: the innermost frame was just pushed natively by a self-call (its
/// `savedpc` was not stored: it is the first instruction of its prototype and `thread.top` the end of its arguments).
pub const LAZY_NEW_FRAME: u32 = 1;

/// Completes the lazily pushed frames of the chain that ends at `inner` (exclusive of `root`, which and whose callers are complete) and
/// leaves the thread as an eager push/return sequence would have: `thread.ci = inner`, `thread.top`, `area.lazy_root = 0`.
///
/// A lazy frame has only `func` (stored at the push) and the caller's `savedpc` (the continuation, stored at the push). Everything else is a function
/// of those: `top = func + 1 + maxstacksize`, `kcache = proto.k`, `trap = 0`, `callstatus = C operand of the caller's CALL`
/// (`wanted results + 1`, which is what the push stores); the `savedpc` of an inner frame is its caller's continuation.
///
/// # Safety
/// `th` is the live running thread, `inner` its innermost frame of the region (`thread.ci` may be stale), `area` its exit area; a nonzero
/// `area.lazy_root` is a frame of the chain below `inner` (or `inner` itself).
pub unsafe fn lazy_leave(th: *mut Thread, inner: *mut CallInfo, area: &mut ExitArea, flags: u32) {
    let root = area.lazy_root as *mut CallInfo;
    // every frame is complete from here on: the running frame is the new root (a side trace the exit continues in is lazy-aware and runs
    // with a root; a root that is 0 would mean `no region` to the fill)
    area.lazy_root = if mutants::active("lazy_leave_root_zero") {
        0
    } else {
        inner as u64
    };
    // SAFETY: `th` is the live running thread (contract).
    let st = unsafe { jit_hooks::state_from_thread(th.cast()) };
    let th8 = th.cast::<u8>();
    let mut c = inner;
    if !root.is_null() && !mutants::active("lazy_fill_skip") {
        // Every lazy frame is a native self-call of one prototype (the callee identity guard of the push): `maxstacksize` and the constants are
        // those of the innermost frame's closure; only `callstatus` depends on the call site (the caller's CALL).
        // SAFETY: the chain from the innermost frame down to the root consists of live nodes of this thread (contract).
        unsafe {
            let cl = st
                .get((*inner).func)
                .as_lclosure()
                .expect("a lazy frame runs a Lua closure");
            let p = cl.proto();
            let (maxstack, kptr, code) = (usize::from(p.maxstacksize), p.k_ptr(), p.code_ptr());
            let has_tail = p.code().iter().any(|&w| {
                rn_core::instruction::Instruction(w).opcode()
                    == Some(rn_core::ver::active::OpCode::Tailcall)
            });
            let top_extra = if mutants::active("lazy_fill_top_off") {
                0
            } else {
                1
            };
            while !c.is_null() && c != root {
                let prev = (*c).previous;
                if prev.is_null() {
                    // the walk reached the base frame without meeting the root: `lazy_root` is stale (an invariant violation, never UB)
                    lazy_root_off_chain(root, inner);
                }
                // (section 124B.1: checked in every build: a frame of another prototype on the walk means the region root is stale, and the fill
                // would write this family's constants into a complete frame of another function)
                if !st
                    .get((*c).func)
                    .as_lclosure()
                    .is_some_and(|k| std::ptr::eq(k.proto().code_ptr(), code))
                {
                    lazy_root_off_chain(root, inner);
                }
                (*c).top = StkId((*c).func.0 + top_extra + maxstack);
                (*c).kcache = kptr;
                if !mutants::active("lazy_fill_trap_skip") {
                    (*c).trap = 0;
                }
                let call = rn_core::instruction::Instruction(*(*prev).savedpc.sub(1));
                let cs = if mutants::active("lazy_fill_cs_off") {
                    call.c() + 1
                } else {
                    call.c()
                };
                (*c).callstatus = if has_tail {
                    cs | ((*c).callstatus & CIST_TAIL)
                } else {
                    cs
                };
                if c == inner
                    && flags & LAZY_NEW_FRAME != 0
                    && !mutants::active("lazy_fill_newframe_skip")
                {
                    (*c).savedpc = code;
                }
                c = prev;
            }
        }
    }
    // SAFETY: the thread's fields are written at their frozen offsets (the same stores `restore` makes).
    unsafe {
        th8.add(thr::CI).cast::<*mut CallInfo>().write(inner);
        let top = if flags & LAZY_NEW_FRAME != 0 {
            let func = (*inner).func;
            let cl = st.get(func).as_lclosure().expect("a Lua closure");
            func.0 + 1 + usize::from(cl.proto().numparams)
        } else {
            (*inner).top.0
        };
        if !mutants::active("lazy_fill_th_top_skip") {
            th8.add(thr::TOP).cast::<StkId>().write(StkId(top));
        }
    }
}

/// Section 81.1: is the trace's root frame `root` (restored: its `savedpc` is where the interpreter continues, or the `CALL` of an inlined frame
/// above it) inside a loop of its prototype, i.e. is there a backward branch at or after that pc whose target is at or before it?
fn root_frame_in_loop(st: &mut State, root: *mut CallInfo) -> bool {
    // SAFETY: `root` is the live frame the trace was entered at (contract of `exit_entry`).
    let key = unsafe { Ci::from_raw(root) }.r().savedpc as usize;
    let slot = (key >> 2) & 3;
    {
        // SAFETY: the per-state data is live; read-only.
        let (k, v) = unsafe { (*crate::rt::data_ptr(st)).tr.arm_loop_memo[slot] };
        if k == key && key != 0 {
            return v;
        }
    }
    let v = root_frame_in_loop_scan(st, root);
    // SAFETY: as above.
    unsafe { (*crate::rt::data_ptr(st)).tr.arm_loop_memo[slot] = (key, v) };
    v
}

/// See [`root_frame_in_loop`]: the scan of the root prototype's code from the frame's `savedpc` for a backward branch at or before it.
fn root_frame_in_loop_scan(st: &State, root: *mut CallInfo) -> bool {
    use rn_core::instruction::Instruction;
    use rn_core::ver::active::OpCode as O;
    // SAFETY: `root` is the live frame the trace was entered at (contract of `exit_entry`).
    let ci = unsafe { Ci::from_raw(root) };
    let Some(cl) = st.ci_lclosure(ci) else {
        return false;
    };
    let p = cl.proto();
    let code = p.code();
    let pc = (ci.r().savedpc as usize).wrapping_sub(p.code_ptr() as usize) / 4;
    if pc >= code.len() {
        return false;
    }
    code.iter().enumerate().skip(pc).any(|(j, &w)| {
        let i = Instruction(w);
        let target = match i.opcode() {
            Some(O::Jmp) => j as i64 + 1 + i64::from(i.sj()),
            Some(O::Forloop | O::Tforloop) => j as i64 + 1 - i64::from(i.bx()),
            _ => return false,
        };
        target <= pc as i64
    })
}

/// Fail stop for a stale region root: the chain below `inner` ends (`previous == null`) without containing `root`. Walking on would dereference
/// the null `previous` of the base frame, and completing frames that are already complete would rewrite their `callstatus`.
#[cold]
#[inline(never)]
fn lazy_root_off_chain(root: *mut CallInfo, inner: *mut CallInfo) -> ! {
    panic!(
        "internal error: lazy_root {root:p} is not on the CallInfo chain below the running frame {inner:p} (stale region root)"
    );
}

/// `jit_tr_lazy_leave(thread, ci, flags, 0)`: the out-of-line twin of the leave sequence of generated code (a `CallH` of a stub whose
/// registers are dead); `ci` is the innermost frame (`r13`).
///
/// # Safety
/// As [`lazy_leave`]; called from generated code with the running thread.
pub unsafe extern "C" fn jit_tr_lazy_leave(
    th: *mut Thread,
    ci: *mut CallInfo,
    flags: u32,
    _b: u32,
) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: the area follows the budget word in the per-state data (contract of `jit_tr_exit`).
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<ExitArea>()
    };
    // SAFETY: contract of this function.
    unsafe { lazy_leave(th, ci, area, flags) };
    0
}

/// S1 (`lazystub`): the stub to resume in for the deferred exit in `area` (`exitno` already untagged): assembled, placed and patched in now if it does
/// not exist yet, the existing one if its patch could not be done; `None` when the exit is to be handled as an untagged one (the stub could not be
/// assembled or placed: then it is never tried again).
/// Section 136X.2: what [`defer_build`] decided for a deferred exit.
enum Deferred {
    /// Resume in the stub at this address.
    Stub(usize),
    /// The handler restores the exit as the stub would count it ([`stub_step`]).
    Wait(StubCount),
    /// The handler restores the exit as an untagged one.
    Handler,
}

fn defer_build(st: &mut State, area: &ExitArea) -> Deferred {
    match defer_build_in(st, area) {
        Some(Ok(a)) => Deferred::Stub(a),
        Some(Err(k)) => Deferred::Wait(k),
        None => Deferred::Handler,
    }
}

/// [`defer_build`]: `Some(Ok(stub))`, `Some(Err(counting))` (the stub is not assembled yet) or `None`.
fn defer_build_in(st: &mut State, area: &ExitArea) -> Option<Result<usize, StubCount>> {
    let (id, meta) = cache::exit_meta_ptr(st, area.trace_id)?;
    // SAFETY: the trace is live (its slot holds it), so its metadata is; nothing below flushes a trace (placing code does not, `add_defer_stub` does not)
    // and the metadata is not mutated except through its `Cell`s / `RefCell`.
    let meta: &ExitMeta = unsafe { &*meta };
    let d = meta.defer.as_deref()?;
    let k = area.exitno as usize;
    let at = d.patch_at.get(k).copied().unwrap_or(0);
    if at == 0 || d.failed[k].get() {
        return None;
    }
    if d.built[k].get() != 0 {
        // the stub exists but its `jmp` could not be patched in: every exit resumes in it from here
        return Some(Ok(d.built[k].get()));
    }
    let fail = |st: &mut State, why: &str| {
        d.failed[k].set(true);
        cache::note_defer_failed(st, id, k, why);
        None
    };
    // Section 135C.2 (`stubn`): an exit before the `stubn`-th of its snapshot is restored by the handler (the tag stays: the next exit comes back here).
    // MUTANT `stubn_wait_ignored`: the stub is assembled at the first exit whatever `stubn` says.
    if let Some(c) = d.seen.get(k) {
        if u32::from(c.get()) + 1 < u32::from(d.stubn) && !mutants::active("stubn_wait_ignored") {
            // Section 136X.2: the stub's counting and what its assembly tells the installer are decided at the first exit, as the assembly would
            // (MUTANT `stubn_count_plain`: the waiting exits are counted as plain handler exits: the hot counts and the links move with `stubn`)
            let kind = match d.count[k].get() {
                Some(x) => x,
                None => match super::asm::deferred_count(&meta.snaps, &d.ctx, k as u32) {
                    Ok((x, dbl, dl_ok)) => {
                        if dl_ok {
                            d.dl_ok[k].set(true);
                        }
                        if dbl {
                            cache::set_dbl(st, id, k);
                        }
                        d.count[k].set(Some(x));
                        x
                    }
                    Err(super::asm::AsmError::Unsupported(w))
                        if w == super::asm::XDEFER_GENERIC =>
                    {
                        defer_generic(st, d, k, at);
                        return None;
                    }
                    Err(e) => return fail(st, &format!("asm: {e:?}")),
                },
            };
            // an exit that continues in a side trace attached to it (its cell, or the carry cell of a carrying stub) is hot: its stub is assembled now
            // (the handler would complete a lazy chain or rebuild frames the stub keeps virtual: only the restores into tier 1 are the same)
            if !cell_attached(meta, k, kind) {
                c.set(c.get().saturating_add(1));
                cache::note_defer_waited(st);
                if mutants::active("stubn_count_plain") {
                    return None;
                }
                return Some(Err(kind));
            }
        }
    }
    let mut stub = match super::asm::assemble_deferred(
        &meta.snaps,
        &d.ctx,
        &d.shared.borrow(),
        k as u32,
        d.shared_exit as u64,
    ) {
        Ok(x) => x,
        // (section 114D, `xdefer`: the exit's stub is the generic one: the exit stays with the handler, which is not a failure)
        Err(super::asm::AsmError::Unsupported(w)) if w == super::asm::XDEFER_GENERIC => {
            defer_generic(st, d, k, at);
            return None;
        }
        Err(e) => return fail(st, &format!("asm: {e:?}")),
    };
    let entry = stub.entry;
    // (section 136X.2: decided at the first exit already when `stubn` made it wait)
    if stub.dl_ok {
        if let Some(c) = d.dl_ok.get(k) {
            c.set(true);
        }
    }
    if stub.dbl {
        cache::set_dbl(st, id, k);
    }
    // (section 113D, `be2` bit 3: a stub encoded while it was selected is already linked into pooled buffers)
    let was_direct = stub.was_direct || stub.direct.is_some();
    let linked = if let Some(res) = stub.linked.take() {
        res.map_err(|e| format!("{e:?}"))
    } else if let Some(dr) = stub.direct.take() {
        dr.link(&stub.far_labels()).map_err(|e| format!("{e:?}"))
    } else {
        crate::x86::emit_ex(&stub.prog, &stub.far_labels()).map_err(|e| format!("{e:?}"))
    };
    super::asm::recycle_deferred_ops(std::mem::take(&mut stub.prog.ops));
    let mut em = match linked {
        Ok(em) => em,
        Err(e) => return fail(st, &format!("x86: {e}")),
    };
    // the oracle of the direct encoding of a stub (debug builds: every test that takes an exit): the micro-op program of the same stub
    // through `x86::emit_ex` gives the same bytes, label offsets and references
    #[cfg(debug_assertions)]
    if was_direct {
        let mut c0 = d.ctx.clone();
        c0.env.be2 = 0;
        let old = super::asm::assemble_deferred(
            &meta.snaps,
            &c0,
            &d.shared.borrow(),
            k as u32,
            d.shared_exit as u64,
        )
        .ok()
        .and_then(|s2| crate::x86::emit_ex(&s2.prog, &s2.far_labels()).ok());
        let same = old.is_some_and(|o| {
            let sorted = |r: &[(u32, usize, usize)]| {
                let mut v = r.to_vec();
                v.sort_unstable();
                v
            };
            o.code == em.code && o.label_off == em.label_off && sorted(&o.refs) == sorted(&em.refs)
        });
        assert!(
            same,
            "deferred stub {k}: the direct encoding differs from the micro-op program's"
        );
    }
    let _ = was_direct;
    let Some(off) = em.label_off.get(entry as usize).copied().flatten() else {
        super::asm::recycle_deferred_emitted(em);
        return fail(st, "entry unbound");
    };
    let dp = crate::rt::data_ptr(st);
    let placed = match crate::rt::place_code_with(st, dp, em.code.len(), 16, |base, buf| {
        stub.relocate(&mut em, base);
        buf.copy_from_slice(&em.code);
    }) {
        Ok(p) => p,
        Err(_) => {
            super::asm::recycle_deferred_emitted(em);
            return fail(st, "place");
        }
    };
    let code_len = em.code.len();
    let _ = &fail;
    let base = placed.block.addr();
    let addr = base + off;
    if !cache::add_defer_stub(st, id, placed.block, placed.own, code_len) {
        super::asm::recycle_deferred_emitted(em);
        return fail(st, "trace gone");
    }
    d.shared.borrow_mut().add(&stub, &em.label_off, base);
    super::asm::recycle_deferred_emitted(em);
    d.built[k].set(addr);
    // the branches to the `nop` go to the stub, and the `nop` becomes `jmp stub` (the trace's code is not running: this handler was called from it and
    // returns through the resume path). If that cannot be done, the later exits come through the tagged generic stub and the handler resumes in the
    // stub each time.
    let rel = |end: usize| i32::try_from((addr as i64).wrapping_sub(end as i64)).ok();
    let site_rel_pos = mutants::active("lazystub_site_rel_pos");
    let nsites = d.sites[k].len();
    if nsites <= 7 {
        let mut bytes = [(0usize, [0u8; 5], 0usize); 8];
        let mut ok = true;
        let mut nb = 0usize;
        match rel(at + super::asm::DEFER_PATCH_LEN) {
            Some(r) => {
                let mut j = [0xE9u8, 0, 0, 0, 0];
                j[1..].copy_from_slice(&r.to_le_bytes());
                bytes[nb] = (at, j, 5);
                nb += 1;
            }
            None => ok = false,
        }
        for &(pos, end) in &d.sites[k] {
            let from = if site_rel_pos { pos } else { end };
            match rel(from) {
                Some(r) => {
                    let mut j = [0u8; 5];
                    j[..4].copy_from_slice(&r.to_le_bytes());
                    bytes[nb] = (pos, j, 4);
                    nb += 1;
                }
                None => ok = false,
            }
        }
        if ok {
            let mut patches = [(0usize, &[][..]); 8];
            for j in 0..nb {
                patches[j] = (bytes[j].0, &bytes[j].1[..bytes[j].2]);
            }
            // SAFETY: the addresses are in the live block of this trace (`exit_meta_ptr`); no code of it runs until this handler returns.
            if unsafe { (*dp).arena.patch(&patches[..nb]) }.is_ok() {
                cache::note_defer_patched(st);
            }
        }
    } else {
        let mut bytes: Vec<(usize, [u8; 5], usize)> = Vec::with_capacity(nsites + 1);
        let mut ok = true;
        match rel(at + super::asm::DEFER_PATCH_LEN) {
            Some(r) => {
                let mut j = [0xE9u8, 0, 0, 0, 0];
                j[1..].copy_from_slice(&r.to_le_bytes());
                bytes.push((at, j, 5));
            }
            None => ok = false,
        }
        for &(pos, end) in &d.sites[k] {
            // (MUTANT `lazystub_site_rel_pos`: the displacement is taken from the field instead of the end of the instruction)
            let from = if site_rel_pos { pos } else { end };
            match rel(from) {
                Some(r) => {
                    let mut j = [0u8; 5];
                    j[..4].copy_from_slice(&r.to_le_bytes());
                    bytes.push((pos, j, 4));
                }
                None => ok = false,
            }
        }
        if ok {
            let patches: Vec<(usize, &[u8])> =
                bytes.iter().map(|(a, b, n)| (*a, &b[..*n])).collect();
            // SAFETY: the addresses are in the live block of this trace (`exit_meta_ptr`); no code of it runs until this handler returns.
            if unsafe { (*dp).arena.patch(&patches) }.is_ok() {
                cache::note_defer_patched(st);
            }
        }
    }
    Some(Ok(addr))
}

/// Section 136X.2: does the exit through snapshot `k` (deferred stub counting `kind`) continue in a side trace attached to it? Its cell holds neither 0
/// nor the tier-1 landing, or the carry cell of a carrying stub is set.
fn cell_attached(meta: &ExitMeta, k: usize, kind: StubCount) -> bool {
    if meta.cells.is_null() {
        return false;
    }
    // SAFETY: `cells` holds one live cell per snapshot of the trace (twice as many with the carry cells, which a carrying stub implies).
    let c = unsafe { &*meta.cells.add(k) }.get();
    let carry = match kind {
        StubCount::Inline { carry: true, .. } => {
            unsafe { &*meta.cells.add(meta.snaps.len() + k) }.get()
        }
        _ => 0,
    };
    (c != 0 && c as u64 != meta.snaps.head(k).land_addr) || carry != 0
}

/// Section 114D (`xdefer`): the deferred exit `k` (its `nop` at `at`) has the generic stub: the exit stays with the handler, which is not a failure. The
/// generic stub behind the `nop` loses its tag (`mov eax, exitno | EXIT_DEFER` -> `mov eax, exitno`): the later exits go to the handler as plain exits, not
/// through [`defer_build`] (checked by its bytes; left as it is when they are not the compact stub's).
fn defer_generic(st: &mut State, d: &DeferInfo, k: usize, at: usize) {
    d.failed[k].set(true);
    cache::note_defer_generic(st);
    let imm = at + super::asm::DEFER_PATCH_LEN + 1;
    // SAFETY: `at` is the address of the exit's `nop` in the live block of this trace; the 5 bytes behind it belong to its generic stub.
    let cur = unsafe {
        (
            *((imm - 1) as *const u8),
            std::ptr::read_unaligned(imm as *const u32),
        )
    };
    if cur == (0xB8, k as u32 | EXIT_DEFER) {
        let b = (k as u32).to_le_bytes();
        let dp = crate::rt::data_ptr(st);
        // SAFETY: as above; no code of the trace runs until this handler returns.
        let _ = unsafe { (*dp).arena.patch(&[(imm, &b[..])]) };
    }
}

/// # Safety
/// Called only from the shared exit routine with the running thread and its root Lua frame, after the routine saved the
/// registers (`JitData` must place the area behind the budget word: P4 decisions in docs/JIT_TRACE_REF.md).
pub unsafe extern "C" fn jit_tr_exit(th: *mut Thread, ci: *mut CallInfo, _a: u32, _b: u32) -> u32 {
    // A panic cannot unwind through the generated code: fail stop WITH the message (the default abort of an
    // `extern "C"` boundary prints only "panic in a function that cannot unwind").
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `th` is the live thread pinned in `r12`.
        let mut st = unsafe { jit_hooks::state_from_thread(th.cast()) };
        let budget = crate::rt::cnt_ptr(&mut st);
        // S1: the first exit of a deferred stub: assemble it and resume in it (nothing restored, nothing counted: the stub does what the eager one did)
        let mut emu: Option<StubCount> = None;
        {
            // SAFETY: the area follows the budget word inside the same per-state allocation; nothing else accesses it during the handler.
            let area = unsafe {
                &mut *budget
                    .cast::<u8>()
                    .add(exit_area::FROM_R15 as usize)
                    .cast::<ExitArea>()
            };
            if area.exitno & EXIT_DEFER != 0 {
                area.exitno &= !EXIT_DEFER;
                let t0 = super::phase::now();
                rn_core::carena::enter();
                let built = defer_build(&mut st, area);
                rn_core::carena::leave();
                super::phase::add(super::phase::LAZYSTUB, t0);
                match built {
                    Deferred::Stub(addr) => {
                        area.args[0] = addr as u64;
                        return EXIT_RESUME;
                    }
                    Deferred::Wait(k) => emu = Some(k),
                    Deferred::Handler => {}
                }
            }
        }
        // SAFETY: the contract of the function; the area follows the budget word in the per-state data.
        let h = unsafe { exit_entry_ex(th, ci, budget, emu) };
        if h.resumed {
            return EXIT_RESUME;
        }
        u32::from(h.mem_error)
    }));
    match r {
        Ok(rc) => rc,
        Err(e) => {
            let msg = e
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| e.downcast_ref::<&str>().copied())
                .unwrap_or("<non-string payload>");
            eprintln!("fatal: panic in jit_tr_exit: {msg}");
            std::process::abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_cover_every_lua_type() {
        for t in [
            Ty::Nil,
            Ty::False,
            Ty::True,
            Ty::Int,
            Ty::Num,
            Ty::ShrStr,
            Ty::LngStr,
            Ty::Tab,
            Ty::Lfn,
            Ty::Lcf,
            Ty::Ccl,
            Ty::Udata,
            Ty::LUdata,
            Ty::Thread,
        ] {
            assert!(tag_of(t).is_some(), "{t:?}");
        }
        assert!(
            tag_of(Ty::I64).is_none() && tag_of(Ty::P64).is_none() && tag_of(Ty::U32).is_none()
        );
        assert_eq!(tag_of(Ty::Tab), Some(ctb(LUA_VTABLE)));
    }

    #[test]
    fn frame_windows_are_consecutive() {
        let mut ir = TraceIr::default();
        for n in [0u8, 2, 0, 1] {
            ir.snapshot(
                Snap {
                    nframes: n,
                    frame: n,
                    ..Snap::default()
                },
                &[],
            );
        }
        assert_eq!(frame_window(&ir, 0), 0..0);
        assert_eq!(frame_window(&ir, 1), 0..2);
        assert_eq!(frame_window(&ir, 2), 2..2);
        assert_eq!(frame_window(&ir, 3), 2..3);
    }

    #[test]
    fn link_proof_after_retf() {
        let mut ir = TraceIr::default();
        // Pre-RETF load on slot 0 (must NOT satisfy post-RETF requirement).
        let _pre = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Int,
            a: 0,
            b: 0,
            aux: 0,
            flags: 0,
            prev: 0,
        });
        let rf = ir.emit(Ins {
            op: TOp::Retf,
            t: Ty::Nil,
            a: 0,
            b: 0,
            aux: 0,
            flags: 0,
            prev: 0,
        });
        let post_num = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Num,
            a: 1,
            b: 0,
            aux: 0,
            flags: 0,
            prev: 0,
        });
        ir.segs.push(super::super::ir::Seg {
            proto: super::super::ir::ProtoKey(0),
            code: 0,
            shift: 4,
            pops: 1,
            call_pc: 0,
            a: 0,
            retf_ins: rf,
        });
        let mut entry = [UNKNOWN_TAG; 256];
        entry[2] = LUA_VNUMINT;
        // Pre-RETF `Sload` on slot 0 and `entry[2]` must NOT leak across `Retf`.
        assert!(!link_proof(&ir, &[], &entry, &[(0, Ty::Int)]));
        assert!(!link_proof(&ir, &[], &entry, &[(2, Ty::Int)]));
        // Post-RETF `Sload` on slot 1 and final writeback `wb` on slot 0 DO prove requirements.
        let wb = [SnapEntry {
            slot: 0,
            r: post_num,
            flags: 0,
        }];
        assert!(link_proof(&ir, &wb, &entry, &[(0, Ty::Num), (1, Ty::Num)]));
        assert!(!link_proof(&ir, &wb, &entry, &[(0, Ty::Int)]));
    }
}
