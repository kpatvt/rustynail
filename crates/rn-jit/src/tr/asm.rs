//! J5 P5b: the trace assembler (docs/JIT_TRACE.md 5.3, 7.5-7.8; decisions in docs/JIT_TRACE_REF.md "P5b decisions").
//!
//! `TraceIr` + P5a's [`Allocation`] + P4's resolved exits ([`ExitSnap`]) in, a micro-op [`Program`] out. **Safe code
//! only** (micro-ops are data; the x86 backend and the emulator run them). The walk is forward over the IR: for each
//! instruction the assembler emits what `Allocation::ins[i]` says (`pre` reloads, the operation reading `ops` and
//! writing `dst`, `stores`, `post` reloads) and nothing else decides a location.
//!
//! # Layout of the program
//!
//! ```text
//! entry:   TR6a stack room, TR6b CallInfo spares        (failure: [entry_fail bookkeeping], pcl[H])
//!          entry-ok bookkeeping (3.3 free peel)
//!   rolled (7.8, loop_at = None)       peeled (loop_at = Some)
//! TOP:     IR 0..n  (POLL, BUDGET n,       IR 0..LOOP  (pre-roll)
//!          the iteration, guards in        entry moves; LOOP:
//!          place)                          IR LOOP+1..n (PHIs, body)
//!          writeback stores                back-edge moves
//!          Jmp TOP                         Jmp LOOP
//! stubs:   one exit stub per (snapshot, entry-check) pair, after the loop
//! shared:  the shared exit routine (`exit::append_shared_exit`), only if some stub is generic
//! ```
//!
//! # Conventions (all decisions are listed in "P5b decisions" of docs/JIT_TRACE_REF.md)
//!
//! * **The budget lives in memory** (`[r15]`, `Loc::None` for `ExitMeta::vb`): `BUDGET n` is `Ld V7; Br Lt V7, n -> exit;
//!   Sub V7, n; St`. RA has no register reserved for it.
//! * **`V7` is the scratch register.** Everything that needs a second scratch saves a register in the *extension
//!   slots* of the exit area (`spill[nspill + k]`, above everything the allocator uses; at most [`EXT_SLOTS`]) and
//!   restores it before any branch out.
//! * **Guards are evaluated before their destination is written** (P5a convention): a result goes through `V7` when
//!   the micro-op would write the destination early (`F2IExact`).
//! * **Exits.** A frameless, usable snapshot gets an *inline stub* (`exit::inline_stub_ops` split around a counter and
//!   hot-exit compare, 7.6): the counter `ctr[snap]` is incremented unless it already is `hot_exit - 1`, in which case
//!   the exit diverts to the *generic stub* of the same snapshot (so the handler counts it, reports the hot exit and
//!   restores from the saved registers). Snapshots with inlined frames use the generic stub. The generic stub stores
//!   `trace_id`, `exitno` and jumps to the shared routine, which this program carries itself unless
//!   [`AsmEnv::shared_exit`] gives an address (a per-arena copy).
//! * **Entry checks and the free peel** (3.3): a checked `SLOAD` or an `EQREF` whose snapshot has an empty map is an
//!   *entry check*. Its exit stub first books an entry failure (`entry_fail += pending_before; pending = 1;
//!   entry_ok -= 1`, `jit_tr_entry_fail` at the threshold) and then proceeds as any exit. The entry sequence books
//!   `pending_before` into an extension slot, clears `pending` and counts `entry_ok` *before* the checks (so the
//!   checks may sit anywhere, in either layout); TR6a/6b failures book without the undo.
//! * **Nothing is ever moved.** IR order is the order of code. In particular no guard is hoisted into the entry
//!   segment: the "hoisting licence" of the P3b review (entry guards never move in the rolled layout; in the peeled
//!   layout only the pre-roll copy may sit in the entry segment, on snapshot 0, never on `entry_snap`) is satisfied
//!   trivially, and `tests/tr_asm.rs` pins it.

use super::cache::head_off;
use super::exit::{self, tag_of, ExitSnap, SharedExitEnv, SlotRestore, SnapShape, Snaps, ValSrc};
use super::interp::{
    kbits, CALLN_CFMOD, CALLN_CLOCK, CALLN_COS, CALLN_EXP, CALLN_FLOOR, CALLN_FMOD, CALLN_LOG,
    CALLN_POW, CALLN_SIN,
};
use super::ir::*;

/// N5: clears the short / long variant bit of a string tag byte (`ctb(LUA_VSHRSTR)` = 0x44, `ctb(LUA_VLNGSTR)` = 0x54).
const ANYSTR_MASK: i32 = 0xEF;
use super::mutants;
use super::ra::{Allocation, CallSite, InsAlloc, Loc, Move, SCRATCH_SPILL};
use super::{exit_area, NSPILL};
use crate::ir::{Base, Cc, FOp, Mi, Op, Program, Src, L, M, V, W, X};
use rn_core::gc::{BLACKBIT, WHITEBITS};
use rn_core::jit_hooks::thread as thr;
use rn_core::jit_layout::{callinfo as ci, lclosure, node, table, upval};
use rn_core::number::{fmod_lua, pow_lua};
use rn_core::value::*;
use std::borrow::Cow;

/// Extension slots reserved in the exit area above the allocator's slots: `0` = the booked `pending` of the entry
/// sequence, `1` = the `+exitstorm` counter, `2..` = save slots of temporaries (`save_slot`).
pub const EXT_SLOTS: u16 = 9;

/// The extension slot of the "first iteration" flag of a rolled trace with entry-check candidates (see [`EntryKind`]).
const FIRST_SLOT_K: u16 = 8;
/// N2c: the extension slot of the segment oracle (the entry `CallInfo`).
pub const ORACLE_SLOT_K: u16 = 9;

/// Section 59 (`budhoist`): the extension slot of the chunk bias (above [`EXT_SLOTS`]: the plan requires the room itself).
const BH_SLOT_K: u16 = 10;

/// Section 59 (`budhoist`): the hoisted budget of a call-free counted loop (`cloop` shape). The loop runs in *chunks*: at the loop entry (`setup`, with
/// the count register holding the true FORLOOP count `c`, i.e. `c + 1` iterations remain) a chunk of `k = min(c + 1, kmax)` iterations is charged at once
/// (`budget -= k * n`; when the budget cannot pay `k` iterations, a chunk of one iteration if it can pay one, else the exit of the loop's `BUDGET` guard
/// in the state where that guard would fail), the count register runs the chunk (`k - 1 .. 0`) and the bias slot holds `c + 1 - k` (true count = count
/// register + bias). The body has no `BUDGET` (and with `pollk` no `POLL`). When the chunk ends and the bias is nonzero the next head's true count is put
/// back and control returns to `setup`. Every exit of the body goes through a trampoline: `budget += (cnt + extra) * n` (the iterations of the chunk the
/// per-iteration charge would not have taken yet; `extra = 1` in front of the body's `BUDGET` position) and `cnt += bias` (the true count of the
/// snapshot), so every exit sees exactly the budget and the count of the per-iteration form.
#[derive(Clone, Copy, Debug)]
struct BhPlan {
    loop_idx: usize,
    poll_idx: usize,
    budget_idx: usize,
    cnt: V,
    n: i32,
    kmax: i64,
    drop_poll: bool,
    skip_init_poll: bool,
    setup: L,
}

/// Wave 12 (`poll_clamp`): for any non-`cloop` loop without impure calls or `Hshape` guards,
/// clamp the budget register `r` to `kn = kmax * n` and store the excess `true_budget - r` in
/// `[BH_SLOT_K]`. Then each iteration only runs `sub r, n; jl refill` (zero per-iteration `POLL`!),
/// and every body exit trampoline restores `r += [BH_SLOT_K]` before entering its stub.
#[derive(Clone, Copy, Debug)]
struct PollClampPlan {
    loop_idx: usize,
    poll_idx: usize,
    budget_idx: usize,
    n: i32,
    kmax: i64,
    skip_init_poll: bool,
    refill: L,
    resume: L,
}

/// Section 111B.6 (`recx` bit 5): native returns assembled with the foreign-caller tail (statistics, tests).
pub static RECX_FOREIGN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 111B.8 (`budhoist` bit 1): loops with barrier calls that passed the call test of the budget hoist (statistics, tests).
pub static BH_TBAR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 111B.7 (`topstub`): exits at a consumer of a multiple-result sequence that got an inline stub (statistics, tests).
pub static TOPSTUB_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 63: loops assembled with the hoisted budget (diagnostics: `[trace] budhoist:` of `RUSTYNAIL_JIT_VERBOSE=1`).
pub static BH_HOISTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 102.3 (`cloop` bit 1): counted tails assembled with their back-edge moves in front (verbose statistics).
pub static CLOOP_MV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 63: eligible loops kept in the per-iteration form by `bhmin`.
pub static BH_KEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The spill slot that counts loop iterations when [`AsmEnv::count_iterations`] is on (one below the cycle scratch).
pub const ITER_SLOT: u16 = SCRATCH_SPILL - 1;

/// The pseudo slot of the running closure (`record::FUNC_SLOT`).
const FUNC_SLOT: u16 = u16::MAX;

/// What the assembler needs from the runtime (all addresses are absolute; the program is otherwise position
/// independent).
#[derive(Clone, Copy, Debug)]
pub struct AsmEnv {
    /// `TrId::slot` of the trace (`ExitArea.trace_id` of generic stubs).
    pub trace_id: u32,
    /// Exit counters (`ExitMeta::counters`): `ir.snaps.len()` `u32` words, or `0` for no counting (and no hot diverts).
    pub counters: u64,
    /// `exit_hot`: the inline stub diverts to the generic stub when its counter would reach this value (`>= 1`).
    pub hot_exit: u32,
    /// Address of a shared exit routine (a per-arena copy), or `0`: the program embeds its own.
    pub shared_exit: u64,
    /// Section 80.1 (`gexit`): the address of the state's shared exit routine; non-zero (and `shared_exit == 0`): the trace's shared label is a
    /// trampoline into it instead of an embedded copy.
    pub shared_global: u64,
    /// Section 80.1 (`gexit` bit 1): generic stubs are `mov V7, exitno; jmp shared` and the trampoline stores the numbers (needs `shared_global`).
    pub compact_exits: bool,
    /// `jit_tr_exit` (for the embedded shared routine).
    pub exit_handler: u64,
    /// Offset of the stack data pointer inside the `Thread` (`ReloadFrame` of the shared routine).
    pub stack_off: i32,
    /// `pcl[H]`: where entry failures continue (tier 1, pre-count label of the head).
    pub pcl_h: u64,
    /// Address of the head's `HeadData` (entry counters, 3.3), or `0`: no entry bookkeeping.
    pub head: u64,
    /// The head's pc (argument of `jit_tr_entry_fail`).
    pub head_pc: u32,
    /// Section 82.1: the head's index + 1 (second argument of `jit_tr_entry_fail`: a family member shares its pc with the main head), 0 = unknown.
    pub head_ix: u32,
    /// `cache::jit_tr_entry_fail`.
    pub entry_fail_fn: u64,
    /// `cache::jit_tr_ci_spare` (CP1: allocates the spare `CallInfo` nodes of a natively entered frame, instead of a tier-1 fall-back), or 0: none.
    pub ci_spare_fn: u64,
    /// K4 (`cispare`): `cache::jit_tr_ci_spare_root`, the in-place repair of the TR6b check at the entry of a root (a frame of tier 1 whose
    /// `CallInfo` chain GC shrank or tier 1 never extended), or 0: the failure books an entry failure as before.
    pub ci_spare_root_fn: u64,
    /// The pure-helper bracket target (`jit_tr_calln` or a test double).
    pub calln: u64,
    /// The write-barrier helper (`jit_tr_barrier` or a test double).
    pub barrier: u64,
    /// Address of `Heap::gc.grayagain` for inline table backward barriers (0 = use `barrier` helper).
    pub grayagain: u64,
    /// Offset from `r15` to the per-state naked leaf `tbar_back` stub (0 = inline fallback / helper).
    pub tbar_stub_off: i32,
    /// F3: the class-A helper (`jit_tr_alloc` or a test double): `TNEW`, `NEWREF`, `TLEN`.
    pub alloc: u64,
    /// Address of `INTERRUPT` (`jit_hooks::interrupt_flag_addr`).
    pub interrupt: u64,
    /// `+exitstorm=N`: every guard fails every N-th execution (the trace-wide counter lives in an extension slot).
    pub exitstorm: Option<u32>,
    /// Every exit uses the generic stub (tests: exercises the shared routine and the Rust restore for all exits).
    pub generic_only: bool,
    /// Counts loop iterations of every trace in `ExitArea.spill[ITER_SLOT]` (tests: proves that the trace ran).
    pub count_iterations: bool,
    /// PIa: keep the budget `vb` in this general register (`ra::BUDGET_GPR`, which the allocation must have reserved
    /// with `RaOpts::reserve_gpr`) instead of in the budget word. The entry loads the word into it, `BUDGET` is
    /// `Br Lt r, n; Sub r, n`, every exit stores it back (`ExitMeta::vb = Loc::G(r)`, see [`AsmEnv::vb`]). `None`:
    /// the memory form (`ExitMeta::vb = Loc::None`).
    pub budget_reg: Option<u8>,
    /// Natively run paths count exactly (`JitData::exact_count`).
    pub exact_count: bool,
    /// F2a (TR8): base address of the exit cells (`ExitMeta::cells`, one word per snapshot). Nonzero: the inline stub of
    /// every frameless snapshot continues through its cell (`Mov V7, &cell[k]; Ld V7, [V7]; JmpR V7`) instead of an
    /// embedded tier-1 address; `0`: the embedded address (tests, prototype shape).
    pub exit_cells: u64,
    /// Section 52 (`resink`): the replay cells of the exits (`snaps.len()` words, `cache::alloc_exit_rcells`), or 0: the stub of a replayable exit with
    /// a sunk table copies the field values into the replay words and skips the materialisation when the side trace its cell enters is the one its
    /// replay cell names.
    pub exit_rcells: u64,
    /// F2a: assemble a **side trace** (7.8): entered with the state of a tier-1 label restored, no head bookkeeping, no
    /// loop; ends with a link to another trace head through its dispatch cell.
    pub side: Option<SideEnv>,
    /// A2: the stack tags the parent chain guarantees at the entry of a side trace (`record::SideInfo::entry_tags`; all `0xFD` otherwise).
    pub entry_tags: [u8; 256],
    /// G1: the guard diet (`TrLimits::guarddiet`).
    pub guarddiet: bool,
    /// G1: the room (stack extent, spare `CallInfo` nodes) a side trace's chain guarantees at its end: its own entry checks' or its parent's
    /// (`max(parent, own)`: the trace either needs no more than the parent promised or checks its own).
    pub room_have: (u16, u8),
    /// S0 (allocation sinking): address of the virtual-byte counter (`Heap::virtual_cell`); `TVIRT` adds its bytes to it
    /// (P-L: the only cell; the collector-visible total is the real bytes plus this counter). `0`: none (tests without
    /// sinking).
    pub vcell: u64,
    /// The cells of the collector debt check (`Heap::jit_gc_cells`; `total == 0`: none, the helper does the check) and the heap's two fixed
    /// strings of `math.type` (`"integer"`, `"float"`): the inline form of `LIB TYPENAME` for those.
    pub gc_cells: rn_core::gc::JitGcCells,
    /// Base pointer of `Heap::onebyte` (256 fixed interned one-byte strings) for inline 1-byte `string.sub`.
    pub onebyte: usize,
    /// See `gc_cells`.
    pub num_names: [u64; 2],
    /// P-M3: the continuation heads a native `RETURN1` continues at: (address of the instruction after the `CALL` = the
    /// caller's `savedpc`, address of the head's native-entry cell, register `A` of that `CALL`), `rec_nsites` valid entries.
    pub rec_sites: [(u64, u64, u8); super::cache::MAX_CONT_SITES],
    /// P-M3: number of valid entries of `rec_sites`.
    pub rec_nsites: u8,
    /// P-M3: nonzero: a native self-call continues through this dispatch cell (the function-entry head's) instead of
    /// the loop top of the trace itself (a continuation trace).
    pub rec_link_cell: u64,
    /// Section 111B.6 (`recx` bit 5): the native return of an eager family also returns into a caller that is not one of its continuation
    /// sites (any Lua frame that called for this number of results): the generic resume of tier 1's `RETURN` after the pop.
    pub rec_foreign: bool,
    /// P-M3: `maxstacksize` of the root prototype (the inner entry of a native-recursion trace skips the room checks the
    /// running frame already satisfies).
    pub root_maxstack: u16,
    /// S1: a side trace entered with virtual frames: no TR6a/b entry checks (the parent's guarantee covers it, the recorder
    /// refused any trace that needs more) and no entry-failure landing.
    pub no_room_checks: bool,
    /// R2: a frameful side trace that needs more stack / spare `CallInfo` nodes than its parent guarantees checks them itself at
    /// its start (failure: an ordinary exit through the start snapshot of its first budget charge) instead of the `side-room` abort.
    pub side_room: bool,
    /// S1: the exits whose snapshot has virtual-able frames ([`ExitSnap::frame_side_ok`]) have an exit cell that starts at 0
    /// and get an inline stub that continues through the cell once a side trace is attached (0: the generic twin, which
    /// restores the frames). Set by the pipeline for the traces whose cells it initialised that way.
    pub frame_cells: bool,
    /// P3 (`chainre`): the exits whose snapshot is used by a callee identity guard (`EQREF`) divert to the handler every [`exit::CHAIN_EXITS`]-th exit while a side trace is
    /// attached (the chain re-order check, `cache::chain_check`).
    pub chain: bool,
    /// H2: the root prototype's `code` pointer (`ExitMeta::root_code`): nonzero lets the inline stub of a frameful exit rebuild
    /// the frames itself (`exit::frame_mat_ops`) while its cell is 0 instead of calling the handler. `0`: always the handler.
    pub root_code: u64,
    /// S1: the snapshot of a linking exit (never has a frame cell), `u32::MAX` for none.
    pub frame_link_snap: u32,
    /// A1: `setmetatable(t, mt)` (`LIB` kind `SETMT`) stores the metatable inline when nothing needs the helper (see `Asm::setmt_fast`).
    pub setmt_inline: bool,
    /// BUNDLE-M (`tnextinl` bit 1): `TNEXT` scans the array part and the hash part inline from the control key (the helper is the slow path).
    pub tnext_inline: bool,
    /// BUNDLE-N (`randinl`): `math.random` draws inline (see `Asm::random_fast`; the helper is the slow path).
    pub rand_inline: bool,
    /// BUNDLE-M: address of the heap's traversal hint (`Heap::next_hint`, a `u32`), read by the inline `TNEXT` of a hash-part control key.
    pub next_hint_cell: u64,
    /// B2: scaled array addressing (`b2arr`).
    pub b2_arr: bool,
    /// B2: skip the node tag store when the tag is known (`b2tag`).
    pub b2_tag: bool,
    /// B2: `HREFK` with displacements and a `lea` (`b2hk`).
    pub b2_hk: bool,
    /// S4 (`shapemin`): a node vector whose shape guard covers fewer than this many distinct keys in the trace gets no guard (its `HREFK`s compare their keys).
    pub shape_min: u32,
    /// B4-1: stores of nil / false / true write the tag byte only (`nopay`).
    pub nopay: bool,
    /// H3-F (`hk64`): `HREFK` compares the key address with one 64-bit compare (`cmp [m], r`) instead of two 32-bit halves.
    pub hk_key64: bool,
    /// Section 93.1 (`peep`): bit 1 `TBAR` colour tests with `test byte [m], imm`; bit 2 the `TBAR` slow path out of line; bit 3 `HMISS` without the
    /// key-tag compare; bit 4 no loop-head pad in a trace that ends in a native push through the dispatch cell (bit 0, the fused field
    /// compares, is the allocator's `fcfuse`).
    pub peep: u32,
    /// B4-3: an `HREFK` followed by the `HLOAD` of its node checks the key tag and the value tag with one 16-bit compare (`hkfuse`).
    pub hk_fuse: bool,
    /// N1d (`leaadd`): an integer `ADD a, #imm` into another register is `lea d, [a + imm]` (one instruction instead of `mov d, a; add d, imm`).
    pub lea_add: bool,
    /// N1c (`cloop`): the counted-loop back-edge of a peeled loop is `add idx, step; sub cnt, 1; jae head`, the loop-ending `NE count, #0` guard exits through
    /// a fall-through that undoes the two updates.
    pub cloop: bool,
    /// Section 102.3 (`cloop` bit 1): `cloop` also with back-edge moves (see [`Cx::cloop_plan`]).
    pub cloop_mv: bool,
    /// Section 102.3 (`cloop` bit 2): ... also in a body with a float rounding op.
    pub cloop_fmv: bool,
    /// Section 110.4 (`cloop` bit 3): ... also with back-edge moves of a register into a spill slot.
    pub cloop_sp: bool,
    /// Section 59 (`budhoist`): a call-free counted loop of the `cloop` shape charges its budget once per chunk of iterations at the loop entry instead of
    /// `sub r, n; jl` per iteration; every exit of the body refunds the iterations not yet run (see [`BhPlan`]).
    pub budhoist: bool,
    /// Section 111B.8 (`budhoist` bit 1): bodies whose only helper calls are `TBAR` are hoisted too.
    pub bh_tbar: bool,
    /// Section 59 (`pollk`): with `budhoist`, nonzero: the per-iteration poll of such a loop is dropped and the chunk is at most `pollk` iterations (the poll
    /// runs at every chunk start). 0: the body keeps its poll.
    pub pollk: u32,
    /// Section 179AN (`entrytrim`): bit 0 = a hoisted loop's zero-bias fall-through skips the refund trampoline, bit 1 = the memory form of the `entry_ok` count.
    pub entrytrim: u32,
    /// Section 63 (`bhmin`): `budhoist` applies only to loops whose recorded FORLOOP count ([`TraceIr::rec_trip`]) is at least `bhmin` (0: every loop).
    pub bhmin: u32,
    /// B4-4: `//` and `%` by a constant use multiplication (`divmagic`).
    pub divmagic: bool,
    /// F2: `string.byte(s, i)` with `1 <= i <= #s` is inline loads (the helper call is the slow path) (`f2byte`).
    pub f2_byte: bool,
    /// L1 (`bytext`): the inline `string.byte` also reads long strings with external bytes (`LSTRFIX` / `LSTRMEM`) through their pointer.
    pub f2_byte_ext: bool,
    /// Section 110.2 (`strtoinl`): `STRTO` in tonumber mode converts short strings of 1..9 decimal digits inline.
    pub strto_inline: bool,
    /// Section 110.3 (`purebx`): a `LIB BYTE` with `F_PUREB` of a short string is one unchecked load.
    pub byte_pure: bool,
    /// Section 163V (`bytenopush` bits 1 and 2, shifted down): bit 0 = a `LIB BYTE` with `F_PUREB` addresses its byte with one indexed load
    /// (`[s + i + off]`); bit 1 = a `LIB BYTE` with `F_PUREB` whose only user is an `ADD #-1` leaves the `+ 1` of the helper's answer out and the
    /// `ADD` is a move.
    pub byte_pure_x: u32,
    /// Section 111A-L: bit 0 (`streqx`): the inline long-string `==` is fused with its outcome guard; bit 1 (`bhcall`): the hoisted budget
    /// admits loops whose only call sites are barriers and string comparisons.
    pub libx: u32,
    /// Section 111B-P (`denc`): the compact generic exit stubs (and the patchable `nop` of the deferred ones) are one [`Op::ExitStub`] each.
    pub denc: bool,
    /// Section 113D (`be2`): bit 2: a trace the fused pass did not take is encoded while its instructions are walked (no micro-op
    /// program); bit 3: so is a deferred stub. (Bits 0 / 1 are the fused pass's own: `fuse::body`.)
    pub be2: u8,
    /// BUNDLE-D (`ccalls`): the C-stack check of `LIB CCALLS` is inline (the helper is the slow path).
    pub ccalls_inline: bool,
    /// BUNDLE-P P2 (`f2ifl`): `F2I_EXACT` of an `FFLOOR` result is `cvttsd2si; cmp r, 1; jo` ([`Op::F2IFloor`]).
    pub f2ifl: bool,
    /// Section 100.4 (`headoff`): the loop head's offset inside its 64-byte line ([`HEAD_OFFSET`] by default).
    pub head_off: u8,
    /// BUNDLE-F (`fibdiet`): the pieces of the slimmer native-recursion protocol (bit mask).
    pub fibdiet: u32,
    /// BUNDLE-K L1 (`lazyci`): the root prototype is lazy-aware: natively pushed frames are lazy (`ExitArea::lazy_root`), a native return of a
    /// lazy frame has no `CIST_*` guards, and every path out of the trace completes the chain first (docs/JIT_TRACE_REF.md "BUNDLE-K").
    pub lazy: bool,
    /// Section 124B.1: a lazy-aware side trace whose parent is not lazy-aware (`SideStart::parent_lazy`): no region is running when it is
    /// entered (every frame is complete), so it starts one at its entry like a root (stores `lazy_root`, checks the region's entry
    /// invariants) instead of completing the parent's.
    pub side_region: bool,
    /// N2c (`+verify`, the segment oracle): the trace stores its entry `CallInfo` to an extension slot at the entry, and its exits after a `RETF`
    /// go through the Rust handler, which checks that `r13` is that `CallInfo` popped `k` times (`ExitMeta::seg_oracle`).
    pub seg_oracle: bool,
    /// N3b (`TrLimits::retf` bit 1): the frame-linking exit of a side trace rebuilds its frames in an inline stub and jumps through the head's cell.
    pub link_mat: bool,
    /// BUNDLE-K L1: the side trace is a prelude (entered from the head's dispatch cell with a complete frame, like a root trace).
    pub prelude: bool,
    /// BUNDLE-K L1: `exit::jit_tr_lazy_leave` (or a test double).
    pub lazy_leave_fn: u64,
    /// Test knob `lazypoison` (docs/JIT_TRACE.md section 36.1): every lazy push also clears `kcache` and `callstatus` of the frame it pushes.
    pub lazy_poison: bool,
    /// E6 (`dlink` bit 0, docs/JIT_TRACE.md section 36.3): mark the exits a side trace may take a direct link to (`Asm::dl_ok`).
    pub dlink_snaps: bool,
    /// Section 187AV (`dj`): bit 0: the proven link of a side trace (`link2`) starts at a labelled, patchable site; bit 1: so does the jump through a
    /// `rec` cell of a lazy native push / return (`Asm::dj_sites`).
    pub dj: u32,
    /// Section 201BJ (`nfroot`, `TrLimits::nfroot`): bit 0: the second inner entry of a native-frame root, and the proof of the frame a native push creates.
    pub nfroot: u32,
    /// Section 50 (`slink` bits 0 / 1): mark the exits of a trace that is not lazy-aware that a side trace may take a carry link / plain link to (`Asm::dl_ok`).
    pub slink_snaps: bool,
    /// E6 (`dlink` bit 1): a native push / return of a lazy-aware family keeps the budget in its register when it jumps through a `rec` cell (an inner
    /// entry continues with the register); the word is stored on the null-cell path, the only one that leaves.
    pub rec_vb_keep: bool,
    /// Section 89.1 (`lzretf` bit 2): a lazy `RETF` whose caller is suspended at another continuation site returns natively there.
    pub lzretf_alt: bool,
    /// T4 (`t4` bit 0, docs/JIT_TRACE.md section 46): the guards of a native return run at the end of the trace (failing through the snapshot of the
    /// `RETURN`) instead of in front of the first charge (failing through the start snapshot).
    pub rec_late: bool,
    /// Section 75 (`retfuse`): a late native `RETURN0` (no writeback) whose guards need no saved registers dispatches from its guards' site chain
    /// straight into one tail per site (no second load of `previous` / `savedpc`, no second site chain).
    pub rec_fuse: bool,
    /// Section 79.2 (`pushtag`): the writeback of a native push skips tag stores its `SLOAD`s prove ([`exit::wb_ents_push`]).
    pub push_tags: bool,
    /// Section 79.6 (`retremat`): the fused `RETURN0` guards rematerialise pointer constants and unmodified `SLOAD`s on their failure path
    /// instead of saving the registers.
    pub ret_remat: bool,
    /// Section 79.12 (`retpad`): no loop-head padding in a trace that ends in a native return.
    pub ret_nopad: bool,
    /// Section 83.1 (`lzinner`): a root of a lazy-aware family at a continuation head gets the inner entry even when it ends in neither a native push
    /// nor a native return (a loop trace).
    pub lz_inner: bool,
    /// Section 83.1 (`predl`): pre-roll exits that are not type-guard sites may take E6's direct link (in the traces `lz_inner` applies to).
    pub pre_dl: bool,
    /// Section 75.15 (`retfuse` bit 1): the fused native return also when the late guards saved live registers (the success path needs none of them).
    pub rec_fuse_saved: bool,
    /// BUNDLE-K L1: `callstatus` (`C` operand) shared by every `CALL` of the root prototype: a lazy frame is then completed by an in-line loop; `None`: by the helper.
    pub lazy_cs: Option<u32>,
    /// Lazy family contains a `TAILCALL`: clear `callstatus` on lazy push and preserve `CIST_TAIL` on `lazy_leave`.
    pub lazy_tail: bool,
    /// Bitmask of continuation sites `k` in `rec_sites` whose `CALL` has `C == 0` (open results).
    pub rec_open_mask: u16,
    /// BUNDLE-K L1: `numparams` of the root prototype (the end of the arguments of a frame just pushed natively).
    /// E2 (`idfold`, docs/JIT_TRACE.md section 34): the self upvalue of the family whose identity the region's checked entries verify (`None`: no
    /// region check). Set for every trace of a lazy-aware family while folding is on or a folded trace of it is installed: the outer entry checks
    /// `upvalue n of the running closure == the running closure` (and TR15: its value is not in the root frame) with the room checks, and a return
    /// of the region root continues through the plain dispatch cell (an outer entry) instead of the inner entry.
    pub idfold_uv: Option<u8>,
    /// E5 (`midfold`, docs/JIT_TRACE.md section 35.4): the constant index of the family's method key whose lookup the region's checked entries
    /// verify (`None`: no method check): the outer entry calls `midfold_fn(thread, ci, kidx)` with the room checks, a return of the region root
    /// calls it for the caller in line (failing: the plain dispatch cell).
    pub midfold_kidx: Option<u32>,
    /// E5: `cache::jit_tr_midfold_check`.
    pub midfold_fn: u64,
    pub lazy_nparams: u16,
    /// HDRSUB: `LIB sub` calls the lean entry [`jit_tr_lib_sub`] (`libsub`).
    pub lean_sub: bool,
    /// Section 111A-T (`TrLimits::tnewfast`): bit 0 = `TNEW` calls the lean entry [`jit_tr_tnew`], bit 1 = inline allocation of co-allocated sizes
    /// ([`Cx::tnew_fast`], needs `tnew_cells`).
    pub tnew_fast: u32,
    /// Section 111A-T: the heap's cells of the inline `TNEW` (`Heap::jit_tnew_cells`; `free == 0`: none).
    pub tnew_cells: rn_core::gc::JitTnewCells,
    /// BUNDLE-H (`libcall`): bit 1 = lean direct entries of the `LIB` helpers, bit 2 = inline `type` / string compares / `random` (`TrLimits::libcall`).
    pub libcall: u32,
    /// Section 68 (`regcall`, `TrLimits::regcall`): bit 0 = `LIB` calls through `Op::CallD` and the register entries ([`libd_entry`]).
    pub regcall: u32,
    /// J1-2 (`sinkstub`): frameless exits that materialise sunk tables are restored by their inline stub (slot stores, then a `CallH` of
    /// `mat_fn`, then the jump through the exit cell) instead of the generic stub and the exit handler.
    pub sink_stub: bool,
    /// Section 111B.7 (`topstub`): a frameless exit whose snapshot carries the interpreter's `top` (the instruction is a consumer of a
    /// multiple-result sequence) is restored by its inline stub, which stores `thread.top` itself, instead of the exit handler.
    pub top_stub: bool,
    /// Section 52 (`sinkmm`): the sunk-frame stub also takes exits with metamethod frames that have a frame cell (`exit::sunk_frame_stub_mm_ok`).
    pub sink_mm: bool,
    /// J1-2: `exit::jit_tr_mat` (or a test double).
    pub mat_fn: u64,
    /// P2-3a (`budsub`): with `budget_reg`, `BUDGET` is `sub r, n; jl stub` and the cold stub refunds `n` (`add r, n`) before it reaches the exit
    /// (2 instructions in the loop instead of `cmp; jl; sub`).
    pub budget_sub: bool,
    /// P2-3b (`pollr15`): displacement of the poll word from `r15` (the poll word is within +-2 GiB of the per-state data): the poll is
    /// `cmp byte [r15 + disp], 0; jne` (no address in a register). `None`: the address is built in `V7`.
    pub poll_off: Option<i32>,
    /// P2-3c (`fpool`): address of the per-state float-constant pool ([`super::FPool`], inside the area behind `r15`), or `0`: constants
    /// are built in registers (`movabs; movq`).
    pub fpool: u64,
    /// P2-3c: displacement from `r15` of `FPool::bits[0]`.
    pub fpool_off: i32,
    /// R1 (`regcarry`): address of the `HeadData` of the head a side trace's link ends at, when a register-carrying link may be compiled
    /// (`carry_sig != 0`); 0 otherwise.
    pub carry_head: u64,
    /// R1: the interned [`exit::CarryInfo`] of the root the head had when the side trace was compiled (0: none): the link carries values
    /// only while `HeadData::e3sig` still holds it.
    pub carry_sig: u32,
    /// R1: address of `HeadData::stale` of this root, when its snapshots have dense entries (`TraceIr::carry`): the inline exit stubs store those only behind a test of it; 0 otherwise.
    pub stale_flag: u64,
    /// R1: the inline stubs of this trace first look at the carry cell of their exit (`exit_cells + 8 * (snaps + k)`): a side trace compiled for
    /// register-carried entry has put its carry entry there, and the stub jumps to it with the values still in the registers of the exit map, without
    /// storing them to the stack.
    pub carry_exits: bool,
    /// R1 (half A): the side trace may have a carry entry (it needs no more room than the checks of its parent guarantee: that entry skips the room checks).
    pub carry_entry: bool,
    /// S1 (`lazystub`, docs/JIT_TRACE.md section 31): an exit whose stub would have an inline part gets a 5-byte `nop` and a generic stub tagged
    /// [`exit::EXIT_DEFER`] instead; the exit handler assembles the real stub at the first exit ([`assemble_deferred`]), patches the `nop` into a `jmp` to it
    /// and resumes in it. Off: every stub is assembled with the trace.
    pub defer: bool,
    /// Section 114D (stage X, `xdefer`): every exit of a guard is deferred and its stub decided at the first exit (the heads carry no scan:
    /// `exit::HEAD_UNSCANNED`).
    pub xdefer: bool,
    /// Section 122B.1 (`gcdefer` bit 2): each poll records the address behind it ([`Asm::poll_back`]), so that the exit handler of a poll that only had a
    /// deferred collector step to take can resume the trace right there (the shared exit routine's resume path: needs `defer`).
    pub pollgc: bool,
    /// Guard-free `e2` cell for a proven `link_mat_stub` (`frame_link_snap`); 0 = unused.
    pub frame_link_e2_cell: u64,
    /// Expected `e2sig` for `frame_link_e2_cell`.
    pub frame_link_e2_sig: u32,
    /// Emit 4-wide AVX2 vectorized pre-loop for eligible counted float reduction loops.
    pub avx2_vec: bool,
    /// Section 121D (`coent` bit 10): the switch stub of a trace that ends before a coroutine switch ([`CoEnd`]); `None` for every other trace.
    pub co: Option<CoEnd>,
}

/// Section 121D (`coent` bit 10, `record::Recorded::co_end`): the exits of a root trace at the pc of its final `CALL` of `coroutine.yield`
/// (`kind` 1) or of a `coroutine.wrap` function (`kind` 2) get the switch stub ([`Cx::co_stub`]): the slots and the budget stored as the
/// inline stub stores them (every value of the trace is in the frame: nothing lives in a register across the helper, which may run Lua
/// code and the collector), `savedpc` / `top` set as tier 1's `CALL` sets them, then the helper. Yield: `jit_t1_yield_x` pushes the
/// yield's frame and the stub leaves compiled code with the yield exit code. Wrap: the helper (`jit_tr_cowrap`: the direct switch inside
/// the exit-handler bracket, so no trace is freed while its stub waits for the switch) resumes the coroutine; done, the stub continues in
/// tier 1 behind the `CALL` through that pc's label cell (a set hook or no label: the interpreter continues there). A refusal (`H_EXIT`,
/// nothing changed) lands at the `CALL` like the plain exit; an error leaves with `JitExit::Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoEnd {
    /// The pc of the `CALL` (root frame).
    pub pc: u32,
    /// 1 = `coroutine.yield`, 2 = a `coroutine.wrap` function, 3 = `coroutine.resume`.
    pub kind: u8,
    /// The `CALL` instruction.
    pub instr: u32,
    /// The address of the instruction behind the `CALL` (`ci.savedpc` for the call).
    pub savedpc: u64,
    /// The tier-1 label cell of the pc behind the `CALL` (kind 2 / 3).
    pub next_cell: u64,
    /// The helper.
    pub helper: u64,
    /// The address of `coroutine.yield` (kind 1) or `coroutine.resume` (kind 3).
    pub yield_fn: u64,
    /// Offset from `r15` (`JitData`) of `co_thunk` (`0` = disabled).
    pub co_thunk_off: i32,
    /// Offset from `r15` (`JitData`) of `enabled`.
    pub co_enabled_off: i32,
}

/// The room checks of the inner entry of a native-frame root (see the comment at its use): also those of the second inner entry (section 201BJ).
/// When `func_reg` is `Some(f)`, `f` already holds `ci.func` (eliminates the store-to-load forwarding stall from the caller's lazy push).
fn inner_room_from(cx: &mut Cx, ir: &TraceIr, env: &AsmEnv, func_reg: Option<V>, rec_fail: L) {
    let own_only = ir.depth == 0
        && env.head_pc != 0
        && usize::from(ir.extent) <= usize::from(env.root_maxstack)
        && env.root_maxstack != 0;
    if own_only || mutants::active("rec_inner_room_skip") {
        // nothing to check
    } else if ir.depth <= 1 && env.root_maxstack != 0 && env.head_pc != 0 {
        // (a continuation trace: the frame has called before, so its `next` exists; the entry trace's inner entry
        // is reached by a fresh frame whose `next` may be null)
        match func_reg {
            Some(f) => cx.room_stack_check_from(f, rec_fail),
            None => cx.room_stack_check(rec_fail),
        }
    } else {
        match func_reg {
            Some(f) => cx.room_stack_check_from(f, rec_fail),
            None => cx.room_stack_check(rec_fail),
        }
        cx.room_ci_check_rec(rec_fail);
    }
}

fn inner_room(cx: &mut Cx, ir: &TraceIr, env: &AsmEnv, rec_fail: L) {
    inner_room_from(cx, ir, env, None, rec_fail);
}

/// Section 187AV (`dj`): what a patchable site jumps to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DjKind {
    /// The second entry of the root of the head the proven link goes to (`HeadData::e2`).
    E2,
    /// The same past the room checks (`HeadData::e2n`).
    E2n,
    /// Wave 11B: a prelude's own link to its root's second entry (`HeadData::e2_code`, offered even while `HeadData::pre != 0`).
    PreE2,
    /// Wave 11B: the same past the room checks (`HeadData::e2n_code`).
    PreE2n,
    /// The inner entry a native push / return jumps to (`HeadData::rec`).
    Rec,
    /// Section 201BJ (`nfroot`): a native push that proves the slot tags of its new frame ([`DjAt::facts`]): the second inner entry (`HeadData::rec2`) while the
    /// head's root leaves out no more checks than the push proves, else as `Rec`.
    RecF,
}

impl DjKind {
    /// A site that reads the `rec` cell of its head.
    pub fn is_rec(self) -> bool {
        matches!(self, DjKind::Rec | DjKind::RecF)
    }
}

/// Section 187AV (`dj`): a patchable site of the assembled trace: the label of its first instruction (a `mov` of a 64-bit immediate), what it jumps to,
/// and for [`DjKind::Rec`] the address of the `rec` cell.
#[derive(Clone, Copy, Debug)]
pub struct DjAt {
    pub label: L,
    pub kind: DjKind,
    pub cell: u64,
    /// Section 201BJ: the interned facts of a [`DjKind::RecF`] site (`exit::facts_intern`), else 0.
    pub facts: u32,
}

/// The link at the end of a side trace (7.8, TR22).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SideEnv {
    /// Address of `cell[H]` of the head the trace ends at (the trace entry of its root trace while it exists, tier 1's
    /// counting stub or `pcl[H]` otherwise: whatever tier 1's own back-edge would reach).
    pub link_cell: u64,
    /// Snapshot of the poll before the link (the empty map at `H`, uncharged).
    pub link_snap: u32,
    /// A2: address of `HeadData::e2` of the target head (the guard-free second entry of its root, `HeadData::e2sig` follows at
    /// `head_off::E2SIG - head_off::E2`), or 0: the link always goes through `link_cell`. Set only when the chain of this trace proves the
    /// entry guards of the root the head had when the trace was compiled (`exit::link_proof`).
    pub link2_cell: u64,
    /// A2: the signature of those entry guards (`exit::e2_intern`): the link takes the second entry only while the cell holds it.
    pub link2_sig: u32,
    /// Same-family lazy link: address of `HeadData::rec` of the target head (0 if foreign/non-lazy).
    pub link_rec_cell: u64,
    /// If the lazy link lands at an open `CALL C=0` continuation, `thread.top - ci.func` to restore on fallback.
    pub link_open_top: Option<i32>,
}

impl AsmEnv {
    /// Where the budget is at an exit: the `ExitMeta::vb` of a trace assembled with this environment.
    pub fn vb(&self) -> Loc {
        match self.budget_reg {
            Some(r) => Loc::G(r),
            None => VB,
        }
    }
}

impl Default for AsmEnv {
    fn default() -> AsmEnv {
        AsmEnv {
            trace_id: 0,
            counters: 0,
            hot_exit: 16,
            shared_exit: 0,
            shared_global: 0,
            compact_exits: false,
            exit_handler: 0,
            stack_off: 0,
            pcl_h: 0,
            head: 0,
            head_pc: 0,
            head_ix: 0,
            entry_fail_fn: 0,
            ci_spare_fn: 0,
            ci_spare_root_fn: 0,
            calln: 0,
            barrier: 0,
            grayagain: 0,
            tbar_stub_off: 0,
            alloc: 0,
            interrupt: 0,
            exitstorm: None,
            generic_only: false,
            count_iterations: false,
            budget_reg: None,
            exact_count: false,
            exit_cells: 0,
            exit_rcells: 0,
            side: None,
            entry_tags: [0xFD; 256],
            guarddiet: false,
            room_have: (0, 0),
            vcell: 0,
            gc_cells: Default::default(),
            onebyte: 0,
            num_names: [0; 2],
            rec_sites: [(0, 0, 0); super::cache::MAX_CONT_SITES],
            rec_nsites: 0,
            rec_link_cell: 0,
            rec_foreign: false,
            root_maxstack: 0,
            no_room_checks: false,
            side_room: false,
            frame_cells: false,
            chain: false,
            root_code: 0,
            frame_link_snap: u32::MAX,
            setmt_inline: false,
            tnext_inline: false,
            rand_inline: false,
            next_hint_cell: 0,
            b2_arr: false,
            b2_tag: false,
            b2_hk: false,
            shape_min: 0,
            nopay: false,
            divmagic: false,
            cloop: false,
            cloop_mv: false,
            cloop_fmv: false,
            cloop_sp: false,
            budhoist: false,
            bh_tbar: false,
            pollk: 0,
            entrytrim: 0,
            bhmin: 0,
            lea_add: false,
            hk_fuse: false,
            hk_key64: false,
            peep: 0,
            f2_byte: false,
            f2_byte_ext: false,
            strto_inline: false,
            byte_pure: false,
            byte_pure_x: 0,
            libx: 0,
            denc: false,
            be2: 0,
            ccalls_inline: false,
            f2ifl: false,
            head_off: HEAD_OFFSET,
            fibdiet: 0,
            lazy: false,
            side_region: false,
            seg_oracle: false,
            link_mat: false,
            prelude: false,
            lazy_leave_fn: 0,
            lazy_poison: false,
            dlink_snaps: false,
            dj: 0,
            nfroot: 0,
            slink_snaps: false,
            rec_vb_keep: false,
            lzretf_alt: false,
            rec_late: false,
            rec_fuse: false,
            push_tags: false,
            ret_remat: false,
            ret_nopad: false,
            lz_inner: false,
            pre_dl: false,
            rec_fuse_saved: false,
            lazy_cs: None,
            lazy_tail: false,
            rec_open_mask: 0,
            lazy_nparams: 0,
            idfold_uv: None,
            midfold_kidx: None,
            midfold_fn: 0,
            lean_sub: false,
            tnew_fast: 0,
            tnew_cells: Default::default(),
            libcall: 0,
            regcall: 0,
            sink_stub: false,
            top_stub: false,
            sink_mm: false,
            mat_fn: 0,
            budget_sub: false,
            poll_off: None,
            fpool: 0,
            fpool_off: 0,
            carry_head: 0,
            carry_sig: 0,
            stale_flag: 0,
            carry_exits: false,
            carry_entry: false,
            defer: false,
            xdefer: false,
            pollgc: false,
            frame_link_e2_cell: 0,
            frame_link_e2_sig: 0,
            avx2_vec: false,
            co: None,
        }
    }
}

/// Why assembly failed (nothing is installed; the recording aborts with `Compile(reason)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AsmError {
    /// The IR uses something this assembler does not lower (message).
    Unsupported(String),
    /// The allocation or the exit table does not match the IR (message).
    Inconsistent(String),
    /// Too many spill slots for the extension slots.
    Spill,
}

fn unsup<T>(s: impl Into<String>) -> Result<T, AsmError> {
    Err(AsmError::Unsupported(s.into()))
}

/// `(tag byte offset, payload offset)` of element `u` (a constant index, 0-based) from the array base: `Unsupported`
/// when an offset does not fit the 32-bit displacement (`u >= 2^28 - 1`) instead of overflowing.
fn const_index_offsets(u: u64) -> Result<(i32, i32), AsmError> {
    let off = |u: u64| -> Option<(i32, i32)> {
        let u = i64::try_from(u).ok()?;
        let t = i32::try_from(i64::from(table::ARRAY_TAG_BASE as i32) + u).ok()?;
        let p = i32::try_from(-8i64.checked_mul(u.checked_add(1)?)?).ok()?;
        Some((t, p))
    };
    off(u).map_or_else(
        || unsup("constant array index too large for a displacement"),
        Ok,
    )
}

fn incons<T>(s: impl Into<String>) -> Result<T, AsmError> {
    Err(AsmError::Inconsistent(s.into()))
}

/// The assembled trace.
#[derive(Debug)]
pub struct Asm {
    /// The micro-ops.
    pub prog: Program,
    /// The trace entry.
    pub entry: L,
    /// Where the loop (rolled: `TOP`, peeled: `LOOP`) is.
    pub loop_label: L,
    /// Section 103.2 (`headfit`): the index of the loop head's `Pad` op in `prog` (a looping trace placed by `head_pad`) and the label behind its
    /// back-edge, and whether that back-edge is the counted loop's `SubJae` (`cloop`: no `POLL` / `BUDGET` at the head).
    pub head_pad: Option<(usize, L, bool)>,
    /// Number of exit stubs emitted (inline + generic).
    pub stubs: usize,
    /// J1-1: number of `HREFK`+`HLOAD` pairs whose tag checks were fused (`hkfuse`).
    pub hk_fused: u32,
    /// J1-1: how many of them have two exits (the type guard has its own snapshot).
    pub hk_split: u32,
    /// P3: snapshots whose exit counter counts twice per exit (the `mat_stub` of a frameful exit with a frame cell: see there).
    pub dbl: Vec<u32>,
    /// E6 (`dlink`): the deferred snapshots a side trace may take a direct link to (`exit::DeferInfo::dl_ok`).
    pub dl_ok: Vec<u32>,
    /// E6 (`dlink`): the link entry of a side trace assembled with a [`DlinkIn`]: the parent's exit map stored, the exit's refund added to the budget
    /// register, then the code behind the plain entry's budget load. `None`: no link entry.
    pub entry_dl: Option<L>,
    /// Section 187AV (`dj`): the labels of the first instruction of the jump sequences the run time may overwrite with a `jmp rel32` ([`DjAt`]).
    pub dj_sites: Vec<DjAt>,
    /// P-M3: the inner entry of a native-recursion root (room checks only; the entry bookkeeping and the budget load are
    /// skipped: a native return / self-call has stored the budget word and keeps the budget register), `None` if the trace
    /// has none.
    pub inner: Option<L>,
    /// Section 201BJ (`nfroot`): the second inner entry of the root (see `HeadData::rec_inner2_code`) and the type checks it leaves out.
    pub inner2: Option<L>,
    /// See `inner2`.
    pub i2_req: Vec<(u16, Ty)>,
    /// A2: the guard-free second entry of a root trace: the entry bookkeeping, the budget charge and the leading run of `SLOAD`s without
    /// their type checks (a link whose chain proves them jumps here; the poll was done by the link), then a jump behind the run.
    pub entry2: Option<L>,
    /// A2: the type checks `entry2` skips (`exit::lead_run`).
    pub e2_req: Vec<(u16, Ty)>,
    /// G1: the guard-free second entry past its room checks (`entry2`'s sibling for links whose chain proves at least the room it needs).
    pub entry2n: Option<L>,
    /// R1 (`regcarry`): the third entry of a root: the point behind the leading `SLOAD` run (a carrying link has put the run's values where the allocation
    /// holds them, [`Asm::carry`], charged the budget and done the entry bookkeeping). `None` unless `carry` is not empty.
    pub entry3: Option<L>,
    /// R1 (half A): the carry entry of a side trace whose parent's exit hands values over in registers (`TraceIr::carry_in`): moves them to where the allocation holds
    /// the carried loads, then joins the plain entry behind its loads. `None`: the trace has no carried loads or cannot be entered like that.
    pub entry_c: Option<L>,
    /// R1: where the run's live values are at `entry3`.
    pub carry: Vec<exit::CarryDst>,
    /// R1: the `n` of the root's `BUDGET` (the carrying link charges it).
    pub carry_budget: u16,
    /// S1 (`lazystub`): what the exit handler needs to assemble a deferred stub later (`None`: no stub was deferred).
    pub defer: Option<DeferCtx>,
    /// S1: the deferred snapshots with the label of their patchable `nop` (the stub label).
    pub defer_g: Vec<(u32, L)>,
    /// S1: the label of the embedded shared exit routine (the generic twins of the deferred stubs jump to it), if the program has one.
    pub shared_label: Option<L>,
    /// Section 122B.1 (`AsmEnv::pollgc`): per poll, its stub's snapshot and the label bound right behind its branch.
    pub poll_back: Vec<(u32, L)>,
    /// Debugging aid (`RUSTYNAIL_JIT_ASMMAP=1`): per IR instruction, the label bound before its code (the offsets give the attribution of
    /// machine code to IR ops; the labels are peephole barriers, so the code differs slightly from a normal build).
    pub irmap: Vec<(u32, L)>,
    /// Section 122B.1 (`AsmEnv::pollgc`): per shape guard's handler exit, its snapshot and the label of the cold path's key compares.
    pub shape_back: Vec<(u32, L)>,
    /// Section 113D (`be2` bit 1): the trace was encoded while it was selected: `prog` is empty, [`crate::benc::Direct::link`] gives the code.
    pub direct: Option<Box<crate::benc::Direct>>,
}

/// S1 (`lazystub`): the inputs of the stub decision and emission that the main assembly derived from the IR, kept with the exit metadata so that the
/// exit handler can assemble the stub of a deferred snapshot exactly as [`assemble`] would have ([`assemble_deferred`]).
#[derive(Clone, Debug)]
pub struct DeferCtx {
    pub env: AsmEnv,
    pub pre_snaps: Vec<bool>,
    pub chain_snaps: Vec<bool>,
    pub sites: Vec<super::cache::ExitSite>,
    /// The trace allocated `V10` (`r14`): every `JmpR V7` out of a stub reloads the constants register first (as in the trace).
    pub reload_k: bool,
}

/// S1 (`lazystub`): the blocks the deferred stubs of one trace share (frame rebuild chains by key and root code, the two lazy leave blocks), with their
/// addresses: the first deferred stub that needs one emits it, the later ones jump to it.
#[derive(Clone, Debug, Default)]
pub struct DeferShared {
    chains: Vec<(Vec<MatKey>, u64, bool, u64)>,
    leave: [u64; 2],
}

static NO_SHARED: DeferShared = DeferShared {
    chains: Vec::new(),
    leave: [0; 2],
};

/// Section 114D (`xdefer`): the error of [`assemble_deferred`] for an exit whose stub is the generic one (it stays with the handler).
pub const XDEFER_GENERIC: &str = "xdefer: generic stub";

/// S1: a deferred stub assembled by [`assemble_deferred`].
pub struct DeferredStub {
    pub prog: Program,
    pub entry: L,
    /// Section 114D (`xdefer`): the stub counts the exit twice (`Asm::dbl` of the eager decision).
    pub dbl: bool,
    /// Section 114D (`xdefer`): a side trace attached to the exit may take a direct link (`Asm::dl_ok` of the eager decision).
    pub dl_ok: bool,
    /// The shared blocks this stub emitted (to be recorded in [`DeferShared`] once placed).
    chains: Vec<(Vec<MatKey>, u64, bool, L)>,
    leave: [Option<L>; 2],
    /// Labels whose code jumps to an absolute address (the shared blocks of earlier stubs): a `jmp` / `jcc` to such a label can be retargeted at the
    /// address once the stub's own address is known ([`DeferredStub::relocate`]).
    far: Vec<(L, u64)>,
    /// Section 113D (`be2` bit 3): the stub was encoded while it was selected (`prog` has no ops): [`crate::benc::Direct::link`] gives the code.
    pub direct: Option<Box<crate::benc::Direct>>,
    /// Fast path: forward-encoded stub already linked in-place into pooled `Emitted` buffers (returned via [`recycle_deferred_emitted`]).
    pub linked: Option<Result<crate::x86::Emitted, crate::arch::x86_64::AsmError>>,
    /// True when the stub was produced by the direct encoder (either via `direct` or `linked`).
    pub was_direct: bool,
}

impl DeferredStub {
    /// The labels [`DeferredStub::relocate`] needs the references of (`x86::emit_ex`).
    pub fn far_labels(&self) -> Vec<bool> {
        let mut v = Vec::new();
        for &(l, _) in &self.far {
            if v.len() <= l as usize {
                v.resize(l as usize + 1, false);
            }
            v[l as usize] = true;
        }
        v
    }

    /// Retargets the branches of `em` (this stub's machine code, to be placed at `base`) to the `far` labels at their absolute addresses where a rel32 reaches.
    pub fn relocate(&self, em: &mut crate::x86::Emitted, base: usize) {
        if self.far.is_empty() {
            return;
        }
        for &(l, pos, end) in &em.refs {
            let Some(&(_, addr)) = self.far.iter().find(|f| f.0 == l) else {
                continue;
            };
            let branch = (pos >= 1 && em.code[pos - 1] == 0xE9)
                || (pos >= 2 && em.code[pos - 2] == 0x0F && em.code[pos - 1] & 0xF0 == 0x80);
            if let (true, Ok(rel)) = (
                branch,
                i32::try_from((addr as i64).wrapping_sub((base + end) as i64)),
            ) {
                em.code[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
            }
        }
    }
}

impl DeferShared {
    /// Records the shared blocks of `stub`, placed at `base` with the label offsets `off`.
    pub fn add(&mut self, stub: &DeferredStub, off: &[Option<usize>], base: usize) {
        for (key, code, reload, l) in &stub.chains {
            if let Some(Some(o)) = off.get(*l as usize) {
                self.chains
                    .push((key.clone(), *code, *reload, (base + o) as u64));
            }
        }
        for k in 0..2 {
            if let Some(l) = stub.leave[k] {
                if let Some(Some(o)) = off.get(l as usize) {
                    self.leave[k] = (base + o) as u64;
                }
            }
        }
    }
}

/// S1: the bytes of the patchable `nop` of a deferred exit (`jmp rel32`).
pub const DEFER_PATCH_LEN: usize = 5;

/// S1: marks the next `JmpR V7` as one that must keep `r14` (it does not leave compiled code: the generic twin of a deferred stub jumping to the shared exit
/// routine, the jumps to the shared blocks of earlier deferred stubs, the resume jump of the shared exit routine): [`reload_k_pass`] inserts no `ReloadK` in
/// front of it. Emits nothing.
pub const KEEP_R14: Op = Op::Align(1);

/// P2 bundle 1 (`xregs`): a `ReloadK` in front of every `JmpR V7` that leaves compiled code (see [`KEEP_R14`]).
fn reload_k_pass(p: &mut Program) {
    let old = std::mem::take(&mut p.ops);
    let mut keep = false;
    for o in old {
        // (`JmpR V3` of the shared exit routine and `JmpR V6` of the frame-rebuilding stubs follow their own `SetK`)
        if o == Op::JmpR(7) && (!keep || mutants::active("lazystub_reloadk")) {
            p.ops.push(Op::ReloadK);
        }
        keep = o == KEEP_R14;
        p.ops.push(o);
    }
}

/// S1: what the stub loop emits for one snapshot (decided by [`Cx::stub_plan`]).
#[derive(Clone, Copy, Debug)]
enum StubPlan {
    /// J1-2: the frameful sunk-table stub (`sunk_frame_stub`) and its generic twin.
    SunkFrames {
        site: super::cache::ExitSite,
        frame_cell: bool,
    },
    /// N3b: the linking exit of a side trace (`link_mat_stub`) and its generic twin.
    LinkMat,
    /// The inline stub (`inline_stub`, `mat_stub` when `mat` is set), with its generic twin when `twin`.
    Inline {
        frame_cell: bool,
        mat: Option<super::cache::ExitSite>,
        twin: bool,
    },
    /// The generic stub only.
    Generic,
}

/// J1-1: the cold disambiguator of a fused `HREFK`+`HLOAD` pair with two exits.
#[derive(Clone, Copy)]
struct HkCold {
    label: L,
    /// the node register and the displacement of the key tag byte
    m: M,
    hrefk_exit: L,
    hload_exit: L,
}

/// Where the budget is at an exit in the memory form: the budget word (`ExitMeta::vb`); see [`AsmEnv::vb`].
pub const VB: Loc = Loc::None;

// ---- helper entry points ------------------------------------------------------------------------------------------

/// The pure helpers of `Calln` (`aux`: 0 `pow_lua`, 1 `fmod_lua`, 2 `floor`) on bit patterns. The result is returned
/// **bit for bit** (NaN sign and payload included): the VM's `pow_lua` / `fmod_lua` pass them through and `fmt_g`
/// prints the sign (`nan` / `-nan`), so canonicalising would change the output.
pub fn calln_core(which: u32, x: u64, y: u64) -> u64 {
    let (x, y) = (f64::from_bits(x), f64::from_bits(y));
    match which {
        CALLN_POW => pow_lua(x, y),
        CALLN_FMOD => fmod_lua(x, y),
        CALLN_FLOOR => x.floor(),
        CALLN_CFMOD => x % y,
        CALLN_SIN => {
            if mutants::active("f1_sin_cos_swap") {
                x.cos()
            } else {
                x.sin()
            }
        }
        CALLN_COS => x.cos(),
        CALLN_EXP => x.exp(),
        CALLN_LOG => x.ln(),
        CALLN_CLOCK => rn_std::lib_os::jit_clock_secs(),
        _ => f64::NAN,
    }
    .to_bits()
}

extern "C" fn calln_pow_c(x: f64, y: f64) -> f64 {
    pow_lua(x, y)
}
extern "C" fn calln_fmod_c(x: f64, y: f64) -> f64 {
    fmod_lua(x, y)
}
extern "C" fn calln_floor_c(x: f64) -> f64 {
    x.floor()
}
extern "C" fn calln_cfmod_c(x: f64, y: f64) -> f64 {
    x % y
}
extern "C" fn calln_sin_c(x: f64) -> f64 {
    x.sin()
}
extern "C" fn calln_cos_c(x: f64) -> f64 {
    x.cos()
}
extern "C" fn calln_exp_c(x: f64) -> f64 {
    x.exp()
}
extern "C" fn calln_log_c(x: f64) -> f64 {
    x.ln()
}
extern "C" fn calln_clock_c(_x: f64) -> f64 {
    rn_std::lib_os::jit_clock_secs()
}

fn calln_direct(which: u32) -> Option<(u64, bool)> {
    Some(match which {
        CALLN_POW => (calln_pow_c as *const () as usize as u64, true),
        CALLN_FMOD => (calln_fmod_c as *const () as usize as u64, true),
        CALLN_FLOOR => (calln_floor_c as *const () as usize as u64, false),
        CALLN_CFMOD => (calln_cfmod_c as *const () as usize as u64, true),
        CALLN_SIN => (calln_sin_c as *const () as usize as u64, false),
        CALLN_COS => (calln_cos_c as *const () as usize as u64, false),
        CALLN_EXP => (calln_exp_c as *const () as usize as u64, false),
        CALLN_LOG => (calln_log_c as *const () as usize as u64, false),
        CALLN_CLOCK => (calln_clock_c as *const () as usize as u64, false),
        _ => return None,
    })
}

/// `jit_tr_calln(thread, ci, which, 0)`: runs a pure helper on `ExitArea.args[0..2]` (bit patterns) and leaves the
/// result in `args[0]`. Needs no allocation and cannot run Lua code (TR1, class N).
///
/// # Safety
/// Called only from trace code with the running thread; the exit area follows the budget word of its state.
pub unsafe extern "C" fn jit_tr_calln(
    th: *mut rn_core::state::Thread,
    _ci: *mut rn_core::state::CallInfo,
    which: u32,
    _b: u32,
) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: the area follows the budget word inside the per-state data (P4b), with provenance over it.
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<super::ExitArea>()
    };
    area.args[0] = calln_core(which, area.args[0], area.args[1]);
    0
}

/// Calls of the barrier helper by kind (Y5 coverage counters: `[0]` the back barrier of a table store, `[1]` the forward barrier of an upvalue
/// store (`b` = 1): the inline test of the trace calls the helper only when the container is black and the value white, so a nonzero count proves
/// that a real run reached the slow path). Process-wide; printed by the `[trace]` summary.
pub static BARRIER_CALLS: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// `jit_tr_barrier(thread, ci, tag, 0)`: `barrier_back(table = args[0], value = (tag, args[1]))` (the inline test of
/// the trace has already established "table black and value white", the call is the slow path of 7.5). Class S, no
/// allocation, no Lua code.
///
/// # Safety
/// As [`jit_tr_calln`]; `args[0]` is a live table of this state and `(tag, args[1])` a live collectable value.
pub unsafe extern "C" fn jit_tr_barrier(
    th: *mut rn_core::state::Thread,
    _ci: *mut rn_core::state::CallInfo,
    tag: u32,
    b: u32,
) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: as in `jit_tr_calln`.
    let area = unsafe {
        &*budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<super::ExitArea>()
    };
    let (t, payload) = (area.args[0], area.args[1]);
    BARRIER_CALLS[(b & 1) as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if b & 2 != 0 {
        // SAFETY: `t` is a live table owned by this heap (passed from a trace barrier stub).
        unsafe {
            st.heap()
                .barrier_back_table(t as *mut rn_core::gc::GcHeader)
        };
        return 0;
    }
    if b & 1 != 0 {
        // BUNDLE-V V2: the barrier of an upvalue (`args[0]` = the `UpVal`): `luaC_barrier(uv, v)`, the forward barrier of `OP_SETUPVAL`
        // SAFETY: as below.
        let v: rn_core::value::Value = unsafe {
            std::mem::transmute::<[u64; 2], rn_core::value::Value>([u64::from(tag & 0xff), payload])
        };
        st.heap().barrier(t as *mut rn_core::gc::GcHeader, &v);
        return 0;
    }
    // SAFETY: `Value` is `repr(C)` `{ tag word, payload }` (jit_layout::value); the pair is a value that was stored to
    // the table's array part by the trace (a collectable value of a live object).
    let v: rn_core::value::Value = unsafe {
        std::mem::transmute::<[u64; 2], rn_core::value::Value>([u64::from(tag & 0xff), payload])
    };
    st.heap().barrier_back(t as *mut rn_core::gc::GcHeader, &v);
    0
}

/// `jit_tr_alloc` operations (the low byte of the first immediate; the rest of it and the second immediate are
/// per-operation arguments).
pub const ALLOC_TNEW: u32 = 0;
/// `NEWREF`: `args[0]` = table, `args[1]` = address of the interned short-string key.
pub const ALLOC_NEWREF: u32 = 1;
/// `TLEN`: `args[0]` = table (second immediate 0) or string (1).
pub const ALLOC_TLEN: u32 = 2;
/// `TSET`: `args[0]` = table, `args[1]` = integer key (or, T5, the address of an object key whose tag byte is `a >> 16`; 0 = integer),
/// `args[2]` = payload of the value whose tag is `a >> 8` (low byte).
pub const ALLOC_TSET: u32 = 3;
/// `TNEXT`: `args[0]` = table, `args[1]` = payload of the control value whose tag is `a >> 8`; the result is the address of
/// the pseudo node `args[1..4]` (node layout: value payload, value tag byte, key tag byte, key payload) or 0.
pub const ALLOC_TNEXT: u32 = 4;
/// `SNEW`: `args[0]` = the payload of the number to convert; `a >> 8` = 0 for an integer, 1 for a float.
pub const ALLOC_SNEW: u32 = 5;
/// `CONCAT`: `args[0..n]` = the string operands (addresses); `a >> 8` bits 0..3 = operand `k` is a long string, bit 3 = three
/// operands, bit 4 = the result must be a long string.
pub const ALLOC_CONCAT: u32 = 6;
/// `STRTO`: `args[0]` = the string (address); `a >> 8` bit 0 = long string, bit 1 = round up (ceil) instead of down; the result
/// is the pseudo node `args[1..4]` with the integer in its value fields, or 0. BUNDLE-A (`libnum`): `a >> 8` bit 2 = tonumber mode: the
/// string is converted like `tonumber(s)` (`number::str2num`: integer or float, any numeral syntax), the value field holds the number with
/// its tag byte (integer or float); no numeral gives 0. Nothing is allocated and no table is touched.
pub const ALLOC_STRTO: u32 = 7;
/// P-B `LIB`: `a >> 8` low byte = the [`lib`] kind, then flag bits (bit 8: operand 0 is a long string, bit 9: the result is expected to be
/// a long string, bit 10: the number operand is a float); `args[0..3]` = the operands (see [`lib_core`]).
pub const ALLOC_LIB: u32 = 8;
/// B3-4: `CONCAT` with number operands (the `bits` of [`ALLOC_CONCAT`] plus 5..8 = operand `k` is an integer, 8..11 = a float;
/// `args[k]` is then the number's payload, not an address): the helper formats the numbers itself.
pub const ALLOC_CONCATN: u32 = 9;

/// Argument `k` of a class-A helper. The generated code stores the arguments with separate 8-byte stores: a compiler-merged 16-byte load of
/// two neighbours (`[args[0], args[1], ..]` copied as a unit) cannot be forwarded from them and stalls for the length of a store-forwarding
/// failure on every call (F1), so each word is read on its own.
#[inline(always)]
fn arg(area: &super::ExitArea, k: usize) -> u64 {
    // SAFETY: a plain read of an initialised word of the exit area.
    unsafe { std::ptr::read_volatile(&area.args[k]) }
}

/// `ALLOC_TNEXT` of [`jit_tr_alloc`] on its own (F1): the traversal step is the hottest class-A helper, so it has its own lean frame
/// (the big `match` of `jit_tr_alloc` makes a large frame and saves every callee-saved register on each call).
///
/// # Safety
/// As [`jit_tr_alloc`] with `ALLOC_TNEXT`; `x` = the control tag.
#[inline(never)]
unsafe fn tnext_entry(th: *mut rn_core::state::Thread, x: u32) {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: as in `jit_tr_calln`.
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<super::ExitArea>()
    };
    // SAFETY: a live table; `Value` is `repr(C)` `{ tag word, payload }`, the pair is a value the trace holds (a collectable
    // payload is a live object, possibly a dead key of the table).
    let (t, ctl) = unsafe {
        (
            rn_core::table::TableRef::from_raw(arg(area, 0) as *mut rn_core::table::Table),
            std::mem::transmute::<[u64; 2], rn_core::value::Value>([
                u64::from(x as u8),
                arg(area, 1),
            ]),
        )
    };
    let mut hint = st.heap().next_hint;
    let r = t.next_hinted(&ctl, &mut hint);
    st.heap().next_hint = hint;
    area.args[0] = match r {
        Ok(r) => {
            let (k, v) = r.unwrap_or((rn_core::value::Value::NIL, rn_core::value::Value::NIL));
            // SAFETY: `Value` is a plain 16-byte `repr(C)` pair of words.
            let (kw, vw) = unsafe {
                (
                    std::mem::transmute::<rn_core::value::Value, [u64; 2]>(k),
                    std::mem::transmute::<rn_core::value::Value, [u64; 2]>(v),
                )
            };
            area.args[1] = vw[1];
            area.args[2] = (vw[0] & 0xFF) | (kw[0] & 0xFF) << 8;
            area.args[3] = kw[1];
            std::ptr::addr_of!(area.args[1]) as u64
        }
        Err(_) => 0,
    };
}

/// `jit_tr_alloc` for `ALLOC_TNEXT` only (F1: the traversal step is the hottest class-A helper, and the general function's frame costs
/// more than the step itself); the generated code calls this entry for `TNEXT` when the class-A helper is the real one.
///
/// # Safety
/// As [`jit_tr_alloc`] with `a = ALLOC_TNEXT | tag << 8`.
pub unsafe extern "C" fn jit_tr_tnext(
    th: *mut rn_core::state::Thread,
    _ci: *mut rn_core::state::CallInfo,
    a: u32,
    _y: u32,
) -> u32 {
    // SAFETY: the contract above.
    unsafe { tnext_entry(th, a >> 8) };
    0
}

/// Section 111A-T (`tnewfast` bit 1): `TNEW`s assembled with the inline allocation (process-wide, for `RUSTYNAIL_JIT_VERBOSE` and the tests).
pub static TNEW_INLINE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Section 111A-T (`tnewfast` bit 0): lean entry of `jit_tr_alloc` for `ALLOC_TNEW` (`a = ALLOC_TNEW | B << 8`, `y` = `C`): [`tnew_core`]
/// without the dispatch frame of the general helper (six saved registers, the jump table, the result classification).
///
/// # Safety
/// As [`jit_tr_alloc`] with `ALLOC_TNEW`.
pub unsafe extern "C" fn jit_tr_tnew(
    th: *mut rn_core::state::Thread,
    _ci: *mut rn_core::state::CallInfo,
    a: u32,
    y: u32,
) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: as in `jit_tr_calln`.
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<super::ExitArea>()
    };
    // (MUTANT `tnewlean_sizes_swapped`: the hash and array operands change places)
    let t = if mutants::active("tnewlean_sizes_swapped") {
        tnew_core_inl(&mut st, y, a >> 8)
    } else {
        tnew_core_inl(&mut st, a >> 8, y)
    };
    area.args[0] = t;
    if t == 0 {
        // N3b: the trace is about to leave at this allocation
        rn_core::jit_hooks::note_alloc_refusal();
    }
    0
}

/// Lean entries of `jit_tr_alloc` for the table-insertion helpers (P-TINS6, same idea as [`jit_tr_tnext`]): the general function's
/// frame (six saved registers, 0x88 bytes of stack, a jump table) cost more than a `TLEN`/`TSET` step itself. Generated code calls
/// them when the class-A helper is the real one; the work is the matching arm of `jit_tr_alloc`, unchanged.
///
/// # Safety
/// As [`jit_tr_alloc`] with `a = ALLOC_TLEN` (`y == 0`: `args[0]` a live table).
pub unsafe extern "C" fn jit_tr_tlen(
    th: *mut rn_core::state::Thread,
    _ci: *mut rn_core::state::CallInfo,
    _a: u32,
    _y: u32,
) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: as in `jit_tr_calln`.
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<super::ExitArea>()
    };
    // SAFETY: the contract above.
    let t =
        unsafe { rn_core::table::TableRef::from_raw(area.args[0] as *mut rn_core::table::Table) };
    area.args[0] = t.len(st.heap());
    0
}

/// HDRSUB: lean entry of `jit_tr_alloc` for `LIB sub` (`a = ALLOC_LIB | (SUB | flags << 8) << 8`, `args` = string, i, j): the arm
/// of [`lib_core`] without the dispatch frame. No collector step, no table is touched.
///
/// # Safety
/// As [`jit_tr_alloc`] with `ALLOC_LIB`, kind `SUB`: `args[0]` is a live string of the kind flag bit 0 says.
pub unsafe extern "C" fn jit_tr_lib_sub(
    th: *mut rn_core::state::Thread,
    _ci: *mut rn_core::state::CallInfo,
    a: u32,
    _y: u32,
) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: as in `jit_tr_calln`.
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<super::ExitArea>()
    };
    let fl = (a >> 8) >> 8;
    let tag = if fl & 1 != 0 {
        rn_core::value::ctb(rn_core::value::LUA_VLNGSTR)
    } else {
        rn_core::value::ctb(rn_core::value::LUA_VSHRSTR)
    };
    // SAFETY: the contract above; `Value` is `repr(C)` `{ tag word, payload }`.
    let v: rn_core::value::Value = unsafe {
        std::mem::transmute::<[u64; 2], rn_core::value::Value>([u64::from(tag), area.args[0]])
    };
    // MUTANT `libsub_lean_args_swapped`: the bounds are passed the wrong way round
    let args = if mutants::active("libsub_lean_args_swapped") {
        [area.args[0], area.args[2], area.args[1]]
    } else {
        [area.args[0], area.args[1], area.args[2]]
    };
    area.args[0] = match v.as_strref() {
        Some(s) => sub_piece(&mut st, s.get().as_bytes(), fl, args),
        None => 0,
    };
    0
}

/// # Safety
/// As [`jit_tr_alloc`] with `a = ALLOC_TSET | tag << 8`.
pub unsafe extern "C" fn jit_tr_tset(
    th: *mut rn_core::state::Thread,
    _ci: *mut rn_core::state::CallInfo,
    a: u32,
    _y: u32,
) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: as in `jit_tr_calln`.
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<super::ExitArea>()
    };
    // SAFETY: as the `ALLOC_TSET` arm of `jit_tr_alloc`.
    let (t, v) = unsafe {
        (
            rn_core::table::TableRef::from_raw(area.args[0] as *mut rn_core::table::Table),
            std::mem::transmute::<[u64; 2], rn_core::value::Value>([
                u64::from((a >> 8) as u8),
                area.args[2],
            ]),
        )
    };
    area.args[0] = u64::from(tset_core(&mut st, t, a >> 16, area.args[1], &v));
    0
}

/// `TSET`: the table's own raw set of the integer key `key` (`ktag == 0`) or of the object whose tag byte is `ktag` and whose address is `key`
/// (T5; rehash, key write barrier and metamethod-cache invalidation included). `true` when it succeeded.
/// The integer key inline, the object key out of line: with both arms in one function `set_int` lost its inlining into
/// `jit_tr_tset` (lib/tinsert_idx +4.8 % instructions, docs/JIT_TRACE.md section 56).
#[inline(always)]
fn tset_core(
    st: &mut rn_core::state::State,
    t: rn_core::table::TableRef,
    ktag: u32,
    key: u64,
    v: &rn_core::value::Value,
) -> bool {
    if ktag as u8 == 0 {
        return t.set_int(st.heap(), key as i64, v).is_ok();
    }
    tset_obj(st, t, ktag, key, v)
}

/// T5: [`tset_core`] of an object key.
#[inline(never)]
fn tset_obj(
    st: &mut rn_core::state::State,
    t: rn_core::table::TableRef,
    ktag: u32,
    key: u64,
    v: &rn_core::value::Value,
) -> bool {
    // SAFETY: `Value` is `repr(C)` `{ tag word, payload }` and the pair is an object the trace holds (live: it is a key of a store the
    // interpreter just made a step before).
    let kv = unsafe {
        std::mem::transmute::<[u64; 2], rn_core::value::Value>([u64::from(ktag as u8), key])
    };
    t.set(st.heap(), &kv, v).is_ok()
}

/// # Safety
/// As [`jit_tr_alloc`] with `a = ALLOC_NEWREF`.
pub unsafe extern "C" fn jit_tr_newref(
    th: *mut rn_core::state::Thread,
    _ci: *mut rn_core::state::CallInfo,
    a: u32,
    _y: u32,
) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: as in `jit_tr_calln`.
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<super::ExitArea>()
    };
    // SAFETY: the contract above: live table, live interned short string.
    area.args[0] = unsafe { newref_entry(&mut st, a >> 8, arg(area, 0), arg(area, 1)) };
    0
}

/// `NEWREF` (`x == 0`) or its P1 presizing form (`x` = the node-count exponent of the final hash part).
///
/// # Safety
/// As [`newref_core`].
#[inline(always)]
unsafe fn newref_entry(st: &mut rn_core::state::State, x: u32, t: u64, key: u64) -> u64 {
    if x == 0 {
        // SAFETY: forwarded.
        return unsafe { newref_core(st, t, key) };
    }
    // SAFETY: forwarded.
    unsafe { newref_presize_core(st, x, t, key) }
}

/// The P1 arm of [`newref_entry`], out of line.
///
/// # Safety
/// As [`newref_core`].
#[inline(never)]
unsafe fn newref_presize_core(st: &mut rn_core::state::State, x: u32, t: u64, key: u64) -> u64 {
    // SAFETY: forwarded caller contract (as in `newref_core`).
    let (t, key) = unsafe {
        let kv: rn_core::value::Value = std::mem::transmute::<[u64; 2], rn_core::value::Value>([
            u64::from(rn_core::value::ctb(rn_core::value::LUA_VSHRSTR)),
            key,
        ]);
        (
            rn_core::table::TableRef::from_raw(t as *mut rn_core::table::Table),
            kv.as_strref().expect("short string key"),
        )
    };
    t.newref_presize(st.heap(), key, x as u8)
        .map_or(0, |ix| t.node_addr(ix) as u64)
}

/// BUNDLE-A (`libnum`): the conversion of `STRTO` in tonumber mode: what `tonumber(s)` of the string value `v` returns as `(payload, tag byte)`
/// (an integer or a float numeral), `None` for a non-numeral or another type. Nothing is allocated.
pub fn strto_tonumber(v: &rn_core::value::Value) -> Option<(u64, u8)> {
    match rn_core::number::str2num(v.as_strref()?.get().as_bytes())? {
        rn_core::number::Number::Int(i) => Some((i as u64, rn_core::value::LUA_VNUMINT)),
        rn_core::number::Number::Float(f) => Some((f.to_bits(), rn_core::value::LUA_VNUMFLT)),
    }
}

/// `jit_tr_alloc(thread, ci, which | x << 8, y)`: the class-A helpers of TR1 (docs/JIT_TRACE.md 6.9). They allocate
/// **without** a GC step and decide first whether the interpreter's `check_gc` right after the same allocation would
/// step (or the allocation could fail): then they do **nothing** and report it (`args[0] = 0`), the trace exits before
/// the instruction and tier 1 allocates, steps or raises exactly like the interpreter. No Lua code runs, nothing can
/// move the stack.
///
/// * `ALLOC_TNEW` (`x` = the `NEWTABLE` operand `B`, `y` = `C`): `args[0]` = the new table, or 0.
/// * `ALLOC_NEWREF`: inserts the short-string key `args[1]` (absent from the table) with the placeholder `true` through
///   the table's own `set` (rehash, barrier on the key, metamethod-cache invalidation) and returns the address of the
///   node in `args[0]`; 0 (nothing done) if the key is present (also with a nil value) or the insertion failed (memory
///   limit: the table is left intact, as `luaH_resize` guarantees).
/// * `ALLOC_TLEN`: `args[0]` = the border of the table (or the length of the string), `luaH_getn` exactly.
///
/// # Safety
/// As [`jit_tr_calln`]; `args[0]` is a live table (`ALLOC_NEWREF`, `ALLOC_TLEN` with `y == 0`) or string (`y == 1`) of
/// this state, `args[1]` a live interned short string.
pub unsafe extern "C" fn jit_tr_alloc(
    th: *mut rn_core::state::Thread,
    _ci: *mut rn_core::state::CallInfo,
    a: u32,
    y: u32,
) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: as in `jit_tr_calln`.
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<super::ExitArea>()
    };
    let x = a >> 8;
    area.args[0] = match a & 0xFF {
        ALLOC_TNEW => tnew_core_inl(&mut st, x, y),
        ALLOC_NEWREF => {
            // SAFETY: the contract above: live table, live interned short string.
            unsafe { newref_entry(&mut st, x, arg(area, 0), arg(area, 1)) }
        }
        ALLOC_TSET => {
            // SAFETY: the contract above: a live table; `Value` is `repr(C)` `{ tag word, payload }` and the pair is a
            // value the trace holds (a collectable payload is a live object).
            let (t, v) = unsafe {
                (
                    rn_core::table::TableRef::from_raw(area.args[0] as *mut rn_core::table::Table),
                    std::mem::transmute::<[u64; 2], rn_core::value::Value>([
                        u64::from(x as u8),
                        area.args[2],
                    ]),
                )
            };
            u64::from(tset_core(&mut st, t, x >> 8, area.args[1], &v))
        }
        ALLOC_TNEXT => {
            // (generated code calls `jit_tr_tnext` directly; this is the route of test doubles that only know `alloc`)
            // SAFETY: the contract above.
            unsafe { tnext_entry(th, x) };
            arg(area, 0)
        }
        ALLOC_STRTO => {
            let tag = if x & 1 != 0 {
                rn_core::value::ctb(rn_core::value::LUA_VLNGSTR)
            } else {
                rn_core::value::ctb(rn_core::value::LUA_VSHRSTR)
            };
            // SAFETY: the contract above: a live string of the kind `x` says; `Value` is `repr(C)` `{ tag word, payload }`.
            let v: rn_core::value::Value = unsafe {
                std::mem::transmute::<[u64; 2], rn_core::value::Value>([
                    u64::from(tag),
                    area.args[0],
                ])
            };
            let mode = if x & 2 != 0 {
                rn_core::number::F2I::Ceil
            } else {
                rn_core::number::F2I::Floor
            };
            if x & 4 != 0 && !mutants::active("tonum_mode_ignored") {
                // BUNDLE-A: tonumber mode (`base_tonumber` of a string argument)
                match strto_tonumber(&v) {
                    Some((bits, tg)) => {
                        area.args[1] = bits;
                        area.args[2] = u64::from(tg);
                        area.args[3] = 0;
                        std::ptr::addr_of!(area.args[1]) as u64
                    }
                    None => 0,
                }
            } else {
                match rn_core::arith::to_integer(&v, mode) {
                    Some(i) => {
                        area.args[1] = i as u64;
                        area.args[2] = u64::from(rn_core::value::LUA_VNUMINT);
                        area.args[3] = 0;
                        std::ptr::addr_of!(area.args[1]) as u64
                    }
                    None => 0,
                }
            }
        }
        ALLOC_LIB => {
            if x & 0xFF == lib::TONUM_BASE {
                let fl = x >> 8;
                let tag = if fl & 1 != 0 {
                    rn_core::value::ctb(rn_core::value::LUA_VLNGSTR)
                } else {
                    rn_core::value::ctb(rn_core::value::LUA_VSHRSTR)
                };
                // SAFETY: caller contract: a live string of the kind `fl` says.
                let v: rn_core::value::Value = unsafe {
                    std::mem::transmute::<[u64; 2], rn_core::value::Value>([
                        u64::from(tag),
                        area.args[0],
                    ])
                };
                let base = area.args[1] as i64;
                let parsed = if (2..=36).contains(&base) {
                    v.as_strref().and_then(|s| {
                        rn_std::lib_base::jit_str2int_base(s.get().as_bytes(), base as u32)
                    })
                } else {
                    None
                };
                match parsed {
                    Some(i) => {
                        area.args[1] = i as u64;
                        area.args[2] = u64::from(rn_core::value::LUA_VNUMINT);
                        area.args[3] = 0;
                        std::ptr::addr_of!(area.args[1]) as u64
                    }
                    None => 0,
                }
            } else {
                // SAFETY: the contract above: the operands are live objects of the types the kind says.
                unsafe { lib_core(&mut st, x, [arg(area, 0), arg(area, 1), arg(area, 2)]) }
            }
        }
        ALLOC_SNEW => {
            let n = if x & 1 != 0 {
                rn_core::number::Number::Float(f64::from_bits(area.args[0]))
            } else {
                rn_core::number::Number::Int(area.args[0] as i64)
            };
            snew_core(&mut st, n)
        }
        ALLOC_CONCATN => {
            // SAFETY: the contract above: string operands are live strings of the kinds `x` says, the others numbers.
            unsafe { concat_core_num(&mut st, x, [arg(area, 0), arg(area, 1), arg(area, 2)]) }
        }
        ALLOC_CONCAT => {
            // SAFETY: the contract above: the operands are live strings of the kinds `x` says.
            unsafe { concat_core(&mut st, x, [arg(area, 0), arg(area, 1), arg(area, 2)]) }
        }
        ALLOC_TLEN => {
            if y == 0 {
                // SAFETY: the contract above.
                let t = unsafe {
                    rn_core::table::TableRef::from_raw(area.args[0] as *mut rn_core::table::Table)
                };
                t.len(st.heap())
            } else {
                // SAFETY: the contract above: a live string object; `Value` is `repr(C)` `{ tag word, payload }`.
                let v: rn_core::value::Value = unsafe {
                    std::mem::transmute::<[u64; 2], rn_core::value::Value>([
                        u64::from(if y == 1 {
                            rn_core::value::ctb(rn_core::value::LUA_VSHRSTR)
                        } else {
                            rn_core::value::ctb(rn_core::value::LUA_VLNGSTR)
                        }),
                        area.args[0],
                    ])
                };
                v.as_strref().map_or(0, |s| s.get().len() as u64)
            }
        }
        _ => 0,
    };
    if area.args[0] == 0
        && matches!(
            a & 0xFF,
            ALLOC_TNEW | ALLOC_SNEW | ALLOC_CONCAT | ALLOC_CONCATN | ALLOC_LIB
        )
    {
        // N3b: the trace is about to leave at this allocation (a collector step is due, or the call needs the interpreter)
        rn_core::jit_hooks::note_alloc_refusal();
    }
    0
}

/// `setmetatable(t, mt)` of the `SETMT` library kind: 1 when done, 0 (nothing changed) when the interpreter must run the call.
///
/// # Safety
/// `t` is a live table, `mt` a live table or 0.
pub(crate) unsafe fn setmt_core(st: &mut rn_core::state::State, t: u64, mt: u64) -> u64 {
    use rn_core::table::{Table, TableRef};
    use rn_core::value::Value;
    // SAFETY: the contract above.
    let t = unsafe { TableRef::from_raw(t as *mut Table) };
    // SAFETY: the contract above.
    let mt = (mt != 0).then(|| unsafe { TableRef::from_raw(mt as *mut Table) });
    // `base_setmetatable`: a protected old metatable is an error (the interpreter raises it)
    if let Some(old) = t.metatable() {
        if setmt_protected(st.heap(), old) && !mutants::active("setmt_protect_skip") {
            return 0;
        }
    }
    // `luaC_checkfinalizer` would move the table to `finobj`: the interpreter does that
    if mt.is_some_and(|m| st.heap().fast_tm(Some(m), rn_core::meta::Tm::Gc).is_some())
        && !mutants::active("setmt_gc_skip")
    {
        return 0;
    }
    // (the barrier, the store and `check_finalizer`, which has nothing to do for a metatable without `__gc`)
    if mutants::active("setmt_barrier_skip") {
        t.set_metatable(mt);
    } else {
        st.set_metatable(&Value::table(t), mt);
    }
    1
}

/// `NEWTABLE B C` without the GC step: 0 when a step would be due afterwards or the allocation could fail.
pub fn tnew_core(st: &mut rn_core::state::State, b: u32, c: u32) -> u64 {
    tnew_core_inl(st, b, c)
}

/// [`tnew_core`], inlined into the two helper entries (section 111A-T: the lean entry is the allocation path of every table a trace does
/// not allocate inline; a call into a shared body cost `programs/binary_trees` 2 % of its instructions).
#[inline(always)]
fn tnew_core_inl(st: &mut rn_core::state::State, b: u32, c: u32) -> u64 {
    let hsize = if b > 0 { 1u32 << (b - 1) } else { 0 };
    // MUTANT `tnew_bytes_small`: the node vector is left out of the bound
    let counted_hsize = if mutants::active("tnew_bytes_small") {
        0
    } else {
        hsize
    };
    let Some(bytes) = rn_core::table::new_table_bytes(c, counted_hsize) else {
        return 0;
    };
    let heap = st.heap();
    // MUTANT `tnew_no_gc_check`: allocate even when the collector would step right after the allocation
    if !mutants::active("tnew_no_gc_check") && !heap.jit_alloc_ok(bytes) {
        return 0;
    }
    // (T1, section 111A-T: a small hash part and its header as one block)
    if c == 0 && hsize != 0 {
        if let Some(t) = heap.new_table_co(hsize) {
            return t.as_ptr() as u64;
        }
    }
    // (172AG-B: an array size and no hash size: header and array block without the resize layers)
    // MUTANT `tnew_arr_drops_hash`: the path is taken for a constructor with a hash size too
    if (hsize == 0 || mutants::active("tnew_arr_drops_hash")) && c != 0 {
        if let Some(t) = heap.new_table_arr(c) {
            return t.as_ptr() as u64;
        }
    }
    let Ok(t) = heap.new_table() else {
        return 0;
    };
    if (b != 0 || c != 0) && t.resize(heap, c, hsize).is_err() {
        return 0; // the empty table stays behind as garbage
    }
    t.as_ptr() as u64
}

/// `SNEW` without the GC step: the string `luaO_tostring` makes of `n`, or 0 when a step would be due after the allocation
/// (or it could fail, or it would grow the string table).
pub fn snew_core(st: &mut rn_core::state::State, n: rn_core::number::Number) -> u64 {
    rn_core::number::with_tostring(n, |b| {
        short_core_impl::<true, false>(
            st,
            b,
            mutants::active("snew_bytes_small"),
            mutants::active("snew_no_gc_check"),
        )
    })
}

/// P-B: the interned short string `s` (at most 40 bytes) with ONE hash and one chain walk (the probe of
/// [`rn_core::heap::Heap::jit_str_probe`] and its commit), or 0 when a step would be due after the allocation, it could fail or the
/// string table would grow. `small` / `nogc` are the names of the two mutants of the caller (`*_bytes_small`, `*_no_gc_check`). `FRESH`: the bytes were written by
/// byte stores just before (a formatted number, an assembled concatenation): the hash is read byte by byte (BUNDLE-P P3, [`rn_core::string::fast_hash_fresh`]).
#[inline(always)]
fn short_core<const FRESH: bool>(
    st: &mut rn_core::state::State,
    s: &[u8],
    small: bool,
    nogc: bool,
) -> u64 {
    short_core_impl::<FRESH, FRESH>(st, s, small, nogc)
}

fn short_core_impl<const FRESH: bool, const USE_SFC: bool>(
    st: &mut rn_core::state::State,
    s: &[u8],
    small: bool,
    nogc: bool,
) -> u64 {
    let heap = st.heap();
    let slen = s.len();
    if USE_SFC {
        if slen == 1 {
            if !nogc && !heap.jit_alloc_ok(0) {
                return 0;
            }
            let hit = heap.jit_onebyte(s[0]);
            if !hit.is_null() {
                return hit as u64;
            }
        } else if (2..=8).contains(&slen) {
            // SAFETY: `2 <= slen <= 8`.
            let hit = unsafe {
                if FRESH {
                    heap.jit_sfc_lookup_fresh(s)
                } else {
                    heap.jit_sfc_lookup(s)
                }
            };
            if !hit.is_null() {
                if !nogc && !heap.jit_alloc_ok(0) {
                    return 0;
                }
                if !mutants::active("sfc_hit_no_revive") {
                    // SAFETY: `hit` is an interned string of this heap.
                    unsafe { heap.jit_revive(hit) };
                }
                return hit as u64;
            }
        }
    }
    let (h, found, bytes) = if FRESH {
        heap.jit_str_probe_fresh(s)
    } else {
        heap.jit_str_probe(s)
    };
    let Some(bytes) = bytes else {
        return 0;
    };
    let bytes = if small { 0 } else { bytes };
    if !nogc && !heap.jit_alloc_ok(bytes) {
        return 0;
    }
    // SAFETY: nothing allocated, collected or changed the string table since the probe, which said no growth is needed.
    let r = unsafe { heap.jit_str_commit(s, h, found) }.map_or(0, |s| s.as_ptr() as u64);
    // Only promote reused strings (`!found.is_null()`) while not cooling so unique/thrashing loops skip `jit_sfc_note`.
    if USE_SFC && r != 0 && !found.is_null() && (2..=8).contains(&slen) {
        let heap = st.heap();
        if !FRESH || !heap.jit_sfc_fresh_cooling() {
            // SAFETY: `r` is the live interned string of the bytes `s` (`2 <= slen <= 8`).
            unsafe { heap.jit_sfc_note(s, r as *mut rn_core::string::LuaString) };
        }
    }
    r
}

/// `CONCAT` of two or three non-empty strings without the GC step (see [`jit_tr_alloc`], `ALLOC_CONCAT`): the string
/// `luaV_concat` makes (interned when it has at most 40 bytes), or 0 when nothing may be done: an operand is empty (the
/// interpreter returns another operand: its general path), the result has the other kind than the trace expects, a step
/// would be due after the allocation, it could fail, or creating it would grow the string table.
///
/// # Safety
/// The operands `ops[..n]` are live strings (addresses of `LuaString`s of the kinds `bits` says).
pub unsafe fn concat_core(st: &mut rn_core::state::State, bits: u32, ops: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VLNGSTR, LUA_VSHRSTR};
    let n = if bits & 8 != 0 { 3 } else { 2 };
    let mut parts: [Option<rn_core::string::StrRef>; 3] = [None; 3];
    let mut tl = 0usize;
    for k in 0..n {
        let tag = if bits >> k & 1 != 0 {
            ctb(LUA_VLNGSTR)
        } else {
            ctb(LUA_VSHRSTR)
        };
        // SAFETY: caller contract; `Value` is `repr(C)` `{ tag word, payload }`.
        let v: Value = unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), ops[k]]) };
        let Some(s) = v.as_strref() else {
            return 0;
        };
        let l = s.get().len();
        if l == 0 || l > (1usize << 40) {
            return 0;
        }
        tl += l;
        parts[k] = Some(s);
    }
    // MUTANT `concat_kind_skip`: the result kind is not compared with the recorded one
    if (tl > rn_core::string::MAX_SHORT_LEN) != (bits & 16 != 0)
        && !mutants::active("concat_kind_skip")
    {
        return 0;
    }
    let bytes_of = |k: usize| parts[k].expect("operand").get().as_bytes();
    if tl <= rn_core::string::MAX_SHORT_LEN {
        let mut short = [0u8; rn_core::string::MAX_SHORT_LEN];
        let mut off = 0;
        for k in 0..n {
            let b = bytes_of(k);
            short[off..off + b.len()].copy_from_slice(b);
            off += b.len();
        }
        return short_core::<true>(
            st,
            &short[..tl],
            mutants::active("concat_bytes_small"),
            mutants::active("concat_no_gc_check"),
        );
    }
    let heap = st.heap();
    let Some(bytes) = heap.jit_str_bytes_long(tl) else {
        return 0;
    };
    // MUTANT `concat_bytes_small`: the object size is left out of the bound
    let bytes = if mutants::active("concat_bytes_small") {
        0
    } else {
        bytes
    };
    // MUTANT `concat_no_gc_check`: allocate even when the collector would step right after the allocation
    if !mutants::active("concat_no_gc_check") && !heap.jit_alloc_ok(bytes) {
        return 0;
    }
    // SAFETY: the closure initialises all `tl` bytes (the operands' bytes in order); nothing allocates inside.
    let r = unsafe {
        heap.new_long_str_with(tl, |dst| {
            let mut off = 0;
            for k in 0..n {
                let b = bytes_of(k);
                std::ptr::copy_nonoverlapping(b.as_ptr(), dst.add(off), b.len());
                off += b.len();
            }
        })
    };
    r.map_or(0, |s| s.as_ptr() as u64)
}

/// B3-4: [`concat_core`] with number operands (the text of each is made here: one string-table probe for the whole result).
///
/// # Safety
/// As [`concat_core`]; operand `k` is an integer / float payload where bit `5 + k` / `8 + k` is set.
#[inline(never)]
unsafe fn concat_core_num(st: &mut rn_core::state::State, bits: u32, ops: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VLNGSTR, LUA_VSHRSTR};
    let n = if bits & 8 != 0 { 3 } else { 2 };
    // section 121D: a short result of strings and integers (no float) is assembled straight into one buffer: each integer's text is
    // copied in place, no per-operand text buffers, no zeroed staging copies (the general path below copies each part twice)
    if bits & (7 << 8) == 0 && bits & 16 == 0 && concat_fast_on() {
        // SAFETY: the caller's contract (live strings for the string operands).
        return unsafe { concat_short_fast(st, bits, n, ops) };
    }
    // B3-4: bits 5..7 = operand k is an integer, bits 8..10 = a float (its bits): the text is made here, no `SNEW` before
    let mut texts = [[0u8; 32]; 3];
    let mut parts: [(*const u8, usize); 3] = [(std::ptr::null(), 0); 3];
    let mut tl = 0usize;
    for k in 0..n {
        let num = if bits >> (5 + k) & 1 != 0 {
            Some(rn_core::number::Number::Int(ops[k] as i64))
        } else if bits >> (8 + k) & 1 != 0 {
            Some(rn_core::number::Number::Float(f64::from_bits(ops[k])))
        } else {
            None
        };
        let (p, l) = if let Some(num) = num {
            let t = &mut texts[k];
            let l = rn_core::number::with_tostring(num, |b| {
                t[..b.len()].copy_from_slice(b);
                b.len()
            });
            (t.as_ptr(), l)
        } else {
            let tag = if bits >> k & 1 != 0 {
                ctb(LUA_VLNGSTR)
            } else {
                ctb(LUA_VSHRSTR)
            };
            // SAFETY: caller contract; `Value` is `repr(C)` `{ tag word, payload }`.
            let v: Value =
                unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), ops[k]]) };
            let Some(s) = v.as_strref() else {
                return 0;
            };
            let b = s.get().as_bytes();
            (b.as_ptr(), b.len())
        };
        if l == 0 || l > (1usize << 40) {
            return 0;
        }
        tl += l;
        parts[k] = (p, l);
    }
    // MUTANT `concat_kind_skip`: the result kind is not compared with the recorded one
    if (tl > rn_core::string::MAX_SHORT_LEN) != (bits & 16 != 0)
        && !mutants::active("concat_kind_skip")
    {
        return 0;
    }
    // SAFETY (all `bytes_of` uses): each part is `l` live bytes: a live string of the caller's contract, or `texts`.
    let bytes_of = |k: usize| unsafe { std::slice::from_raw_parts(parts[k].0, parts[k].1) };
    if tl <= rn_core::string::MAX_SHORT_LEN {
        let mut short = [0u8; rn_core::string::MAX_SHORT_LEN];
        let mut off = 0;
        for k in 0..n {
            let b = bytes_of(k);
            short[off..off + b.len()].copy_from_slice(b);
            off += b.len();
        }
        return short_core::<true>(
            st,
            &short[..tl],
            mutants::active("concat_bytes_small"),
            mutants::active("concat_no_gc_check"),
        );
    }
    let heap = st.heap();
    let Some(bytes) = heap.jit_str_bytes_long(tl) else {
        return 0;
    };
    // MUTANT `concat_bytes_small`: the object size is left out of the bound
    let bytes = if mutants::active("concat_bytes_small") {
        0
    } else {
        bytes
    };
    // MUTANT `concat_no_gc_check`: allocate even when the collector would step right after the allocation
    if !mutants::active("concat_no_gc_check") && !heap.jit_alloc_ok(bytes) {
        return 0;
    }
    // SAFETY: the closure initialises all `tl` bytes (the operands' bytes in order); nothing allocates inside.
    let r = unsafe {
        heap.new_long_str_with(tl, |dst| {
            let mut off = 0;
            for k in 0..n {
                let b = bytes_of(k);
                std::ptr::copy_nonoverlapping(b.as_ptr(), dst.add(off), b.len());
                off += b.len();
            }
        })
    };
    r.map_or(0, |s| s.as_ptr() as u64)
}

/// Section 121D: [`concat_core_num`]'s fast path is on (`RUSTYNAIL_CONCATFAST=0` turns it off, for the A/B).
fn concat_fast_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("RUSTYNAIL_CONCATFAST").map_or(true, |v| v != "0"))
}

/// Section 121D: [`concat_core_num`] for a short result (`bits & 16 == 0`) whose operands are strings and integers: the same string or 0.
///
/// # Safety
/// As [`concat_core_num`].
#[inline(never)]
unsafe fn concat_short_fast(
    st: &mut rn_core::state::State,
    bits: u32,
    n: usize,
    ops: [u64; 3],
) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VLNGSTR, LUA_VSHRSTR};
    const CAP: usize = rn_core::string::MAX_SHORT_LEN;
    // (room for one more integer behind a full buffer: the length test comes after the write)
    let mut buf = std::mem::MaybeUninit::<[u8; CAP + 24]>::uninit();
    let base = buf.as_mut_ptr().cast::<u8>();
    // Fast path for the most common 2-operand `short_str .. int` form (e.g. `"key" .. i`).
    if n == 2 && bits == (1 << 6) {
        let p0 = ops[0] as *const rn_core::string::LuaString;
        if p0.is_null() {
            return 0;
        }
        // SAFETY: caller contract guarantees `ops[0]` is a live short string; `base` has `CAP + 24` bytes.
        let b0 = unsafe { rn_core::string::LuaString::short_bytes_raw(p0) };
        let l0 = b0.len();
        if l0 == 0 || l0 > CAP {
            return 0;
        }
        // SAFETY: `l0 <= CAP`, and `write_rev` writes at most 20 bytes right before `end` (`l0 + l1 <= CAP + 20 <= CAP + 24`).
        // Writing directly into the tail of `buf` eliminates the `tmp` buffer copy and its 2-byte->4-byte STLF stall.
        let end = unsafe { base.add(CAP + 24) };
        let l1 = unsafe { rn_core::number::IntBuf::write_rev(ops[1] as i64, end) };
        let off = l0 + l1;
        if off > CAP && !mutants::active("concat_fast_len") {
            return 0;
        }
        // SAFETY: `off <= CAP + 20 <= CAP + 24`, so `start >= base`; `b0` and the digits are contiguous in `[start .. end)`.
        let s = unsafe {
            let start = end.sub(off);
            std::ptr::copy_nonoverlapping(b0.as_ptr(), start, l0);
            std::slice::from_raw_parts(start, off)
        };
        return short_core::<true>(
            st,
            s,
            mutants::active("concat_bytes_small"),
            mutants::active("concat_no_gc_check"),
        );
    }
    let mut off = 0usize;
    for k in 0..n {
        let l = if bits >> (5 + k) & 1 != 0 {
            // SAFETY: `off <= CAP` here and an integer has at most 20 characters (`CAP + 20 <= CAP + 24`).
            unsafe { rn_core::number::IntBuf::write_to(ops[k] as i64, base.add(off)) }
        } else {
            let tag = if bits >> k & 1 != 0 {
                ctb(LUA_VLNGSTR)
            } else {
                ctb(LUA_VSHRSTR)
            };
            // SAFETY: caller contract; `Value` is `repr(C)` `{ tag word, payload }`.
            let v: Value =
                unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), ops[k]]) };
            let Some(s) = v.as_strref() else {
                return 0;
            };
            let b = s.get().as_bytes();
            if b.len() > CAP - off {
                return 0; // (the result would be long: the trace expected a short one)
            }
            // SAFETY: `off + len <= CAP`.
            unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), base.add(off), b.len()) };
            b.len()
        };
        if l == 0 {
            return 0;
        }
        off += l;
        // MUTANT `concat_fast_len`: the length test is skipped (a long result would be interned as a short string)
        if off > CAP && !mutants::active("concat_fast_len") {
            return 0;
        }
    }
    // SAFETY: the first `off` bytes were written above.
    let s = unsafe { std::slice::from_raw_parts(base, off.min(CAP + 24)) };
    short_core::<true>(
        st,
        s,
        mutants::active("concat_bytes_small"),
        mutants::active("concat_no_gc_check"),
    )
}

/// Direct register entry (`Op::CallD`) for short string/integer `TOp::Concat` (`ALLOC_CONCATN`
/// with no float operands and short result): bypasses `ExitArea` spills and `jit_tr_alloc` dispatch.
///
/// # Safety
/// As [`concat_core_num`]; `th` is the live thread.
pub unsafe extern "C" fn jit_tr_concatd_short(
    a0: u64,
    a1: u64,
    a2: u64,
    bits: u64,
    th: *mut rn_core::state::Thread,
) -> u64 {
    let bits = bits as u32;
    let n = if bits & 8 != 0 { 3 } else { 2 };
    // SAFETY: `th` is the live thread pinned in `r12`; caller contract for operands.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    unsafe { concat_short_fast(&mut st, bits, n, [a0, a1, a2]) }
}

/// Direct register entry (`Op::CallD`) for `TOp::Newref`: passes `(t, key, _, presize_x, th)`
/// directly in C argument registers and returns the node pointer (or 0) in `rax`.
///
/// # Safety
/// As [`jit_tr_newref`]; `th` is the live thread.
pub unsafe extern "C" fn jit_tr_newrefd(
    a0: u64,
    a1: u64,
    _a2: u64,
    x: u64,
    th: *mut rn_core::state::Thread,
) -> u64 {
    // SAFETY: `th` is the live thread pinned in `r12`; caller contract for `t` and `key`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    unsafe { newref_entry(&mut st, x as u32, a0, a1) }
}

/// The string made of the bytes `s` (any length) without the GC step: a short one is interned (one probe, see [`short_core`]), a long
/// one is a new object; 0 when a step would be due, the allocation could fail or the string table would grow.
fn bytes_core(st: &mut rn_core::state::State, s: &[u8]) -> u64 {
    // section 157K (`internfast`): a string of 2..=8 bytes is first looked up in the front cache of the string table
    if s.len() <= 8 {
        return bytes_core_small(st, s);
    }
    if s.len() <= rn_core::string::MAX_SHORT_LEN {
        return short_core::<false>(
            st,
            s,
            mutants::active("lib_bytes_small"),
            mutants::active("lib_no_gc_check"),
        );
    }
    bytes_core_long(st, s)
}

/// [`bytes_core`] for a long result (kept out of line so that `bytes_core` stays small enough to be inlined into its callers).
#[inline(never)]
fn bytes_core_long(st: &mut rn_core::state::State, s: &[u8]) -> u64 {
    let heap = st.heap();
    let Some(bytes) = heap.jit_str_bytes_long(s.len()) else {
        return 0;
    };
    let bytes = if mutants::active("lib_bytes_small") {
        0
    } else {
        bytes
    };
    if !mutants::active("lib_no_gc_check") && !heap.jit_alloc_ok(bytes) {
        return 0;
    }
    // SAFETY: the closure initialises all `s.len()` bytes; nothing allocates inside.
    unsafe {
        heap.new_long_str_with(s.len(), |dst| {
            std::ptr::copy_nonoverlapping(s.as_ptr(), dst, s.len())
        })
    }
    .map_or(0, |r| r.as_ptr() as u64)
}

/// [`bytes_core`] for at most 8 bytes: the one-byte strings are the fixed ones, the front cache of the string table (`internfast`) answers a string of 2..=8
/// bytes that was found before; anything else is [`short_core`] and its result enters the cache.
#[inline(never)]
fn bytes_core_small(st: &mut rn_core::state::State, s: &[u8]) -> u64 {
    let heap = st.heap();
    let n = s.len();
    let p = if n >= 2 {
        // SAFETY: `2 <= n <= 8`.
        unsafe { heap.jit_sfc_lookup(s) }
    } else if n == 1 {
        heap.jit_onebyte(s[0])
    } else {
        std::ptr::null_mut()
    };
    if !p.is_null() {
        // what `short_core` does for a string it found: the GC check (no bytes), then the commit that revives a dead but unswept string
        // MUTANT `lib_no_gc_check`: allocate even when the collector would step right after the allocation
        if !mutants::active("lib_no_gc_check") && !heap.jit_alloc_ok(0) {
            return 0;
        }
        // MUTANT `sfc_hit_no_revive`: the string is returned as found, a dead but unswept one is not revived
        if mutants::active("sfc_hit_no_revive") {
            return p as u64;
        }
        // SAFETY: `p` is the interned string of `s` (the cache holds live strings of the table only); nothing was allocated or swept since.
        unsafe { heap.jit_revive(p) };
        return p as u64;
    }
    bytes_core_small_miss(st, s)
}

/// [`bytes_core_small`] for a string the cache does not hold (out of line: the hit path stays a leaf with no saved registers).
#[inline(never)]
fn bytes_core_small_miss(st: &mut rn_core::state::State, s: &[u8]) -> u64 {
    let n = s.len();
    let r = short_core::<false>(
        st,
        s,
        mutants::active("lib_bytes_small"),
        mutants::active("lib_no_gc_check"),
    );
    if r != 0 && n >= 2 {
        // SAFETY: `r` is the live interned string of the bytes `s`.
        unsafe {
            st.heap()
                .jit_sfc_note(s, r as *mut rn_core::string::LuaString)
        };
    }
    r
}

/// N3b: whether the metatable `old` has a non-nil `__metatable` field (`get_metafield` of `base_setmetatable`), without creating the
/// name: a name that is not interned cannot be a key of any table.
pub(crate) fn setmt_protected(heap: &rn_core::heap::Heap, old: rn_core::table::TableRef) -> bool {
    let (_, found, _) = heap.jit_str_probe(b"__metatable");
    if found.is_null() {
        return false;
    }
    // SAFETY: `found` is a live interned short string (a probe result with no allocation since); `Value` is `repr(C)` `{ tag word, payload }`.
    let v: rn_core::value::Value = unsafe {
        std::mem::transmute::<[u64; 2], rn_core::value::Value>([
            u64::from(rn_core::value::ctb(rn_core::value::LUA_VSHRSTR)),
            found as u64,
        ])
    };
    match v.as_strref() {
        Some(k) => !old.get_short_str(k).is_nil(),
        None => false,
    }
}

/// P-O: C-stack levels kept free below `LUAI_MAXCCALLS` by the `CCALLS` helper (the real `pcall` nests `ccall`s; an exit lets it raise).
const CCALLS_MARGIN: u64 = 8;

/// `string.sub` of the bytes `b` for `args` = (string, i, j) (flag bits as in [`lib_core`]): the substring, or 0 (see [`bytes_core`] and
/// the kind check of flag bit 9). Shared by [`lib_core`] and the lean entry [`jit_tr_lib_sub`].
#[inline(always)]
pub(crate) fn sub_piece(st: &mut rn_core::state::State, b: &[u8], fl: u32, args: [u64; 3]) -> u64 {
    let l = b.len();
    let (a1, a2) = (args[1] as i64, args[2] as i64);
    let piece: &[u8] =
        if a1 > 0 && a2 >= a1 && (a2 as usize) <= l && !mutants::active("sub_start_off") {
            &b[a1 as usize - 1..a2 as usize]
        } else {
            let posrelat = |pos: i64| -> usize {
                if pos > 0 {
                    pos as usize
                } else if pos == 0 || pos < -(l as i64) {
                    1
                } else {
                    l.wrapping_add(pos as usize).wrapping_add(1)
                }
            };
            let endpos = |pos: i64| -> usize {
                if pos > l as i64 {
                    l
                } else if pos >= 0 {
                    pos as usize
                } else if pos < -(l as i64) {
                    0
                } else {
                    l.wrapping_add(pos as usize).wrapping_add(1)
                }
            };
            let start = if mutants::active("sub_start_off") {
                posrelat(a1) + 1
            } else {
                posrelat(a1)
            };
            let end = endpos(a2);
            if start <= end {
                &b[start - 1..end]
            } else {
                b""
            }
        };
    if (piece.len() > rn_core::string::MAX_SHORT_LEN) != (fl & 2 != 0)
        && !mutants::active("lib_kind_skip")
    {
        return 0;
    }
    bytes_core(st, piece)
}

thread_local! {
    /// BUNDLE-C (`tfmt`): the reusable output buffer of the `FMT` helper.
    static FMT_BUF: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
    /// BUNDLE-H (`libcall`): the reusable result buffer of the `LOWER` / `UPPER` / `REVERSE` / `REP` helpers.
    static STR_BUF: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
    /// BUNDLE-C (`tfmt`): the trailing arguments the `FMTX` op left for the next extended `FMT` op, and their number.
    static FMT_STASH: std::cell::Cell<([rn_core::value::Value; 3], usize)> = const { std::cell::Cell::new(([rn_core::value::Value::NIL; 3], 0)) };
}

/// The elements `1 ..= n` of `t` (with `sep` between them when `SEP`) appended to `out`: false for an element that is not a string
/// or a number, or a result above [`lib::REP_MAX`] bytes.
#[inline(always)]
fn tconcat_fill<const SEP: bool>(
    t: rn_core::table::TableRef,
    n: i64,
    sep: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    for i in 1..=n {
        // (the array part is read directly, as `tconcat` does; the rest by the raw lookup)
        let v = match t.get_int_arr(i) {
            Some(v) => v,
            None => t.get_int(i),
        };
        // MUTANT `tconcat_sep_first`: a separator also before the first element
        if SEP && (i > 1 || mutants::active("tconcat_sep_first")) {
            out.extend_from_slice(sep);
        }
        if let Some(s) = v.as_string() {
            let b = s.as_bytes();
            if b.len() == 1 {
                out.push(b[0]);
            } else {
                out.extend_from_slice(b);
            }
        } else if let Some(x) = v.as_number() {
            rn_core::number::with_tostring(x, |b| out.extend_from_slice(b));
        } else {
            return false;
        }
        if out.len() > lib::REP_MAX {
            return false;
        }
    }
    true
}

/// `LIB CONCAT`: `table.concat(t [, sep])` for a table without a metatable (see [`lib::CONCAT`]): 0 for anything else.
///
/// # Safety
/// `args[0]` is a live table.
unsafe fn tconcat_core(st: &mut rn_core::state::State, fl: u32, args: [u64; 3]) -> u64 {
    // SAFETY: caller contract.
    let t = unsafe { rn_core::table::TableRef::from_raw(args[0] as *mut rn_core::table::Table) };
    if t.metatable().is_some() && !mutants::active("tconcat_mt_skip") {
        return 0;
    }
    // the separator (operand `b`: a string, 0 for none; flag bit 3: long)
    let sep = if args[1] == 0 {
        None
    } else {
        let tag = if fl & 8 != 0 {
            rn_core::value::ctb(rn_core::value::LUA_VLNGSTR)
        } else {
            rn_core::value::ctb(rn_core::value::LUA_VSHRSTR)
        };
        // SAFETY: caller contract: a live string (the trace's type guard); `Value` is `repr(C)` `{ tag word, payload }`.
        let v: rn_core::value::Value = unsafe {
            std::mem::transmute::<[u64; 2], rn_core::value::Value>([u64::from(tag), args[1]])
        };
        v.as_strref()
    };
    // MUTANT `tconcat_sep_drop`: the separator is left out
    let sep = match &sep {
        Some(s) if !mutants::active("tconcat_sep_drop") => s.get().as_bytes(),
        _ => b"",
    };
    let n = t.len(&st.g().heap) as i64;
    let mut out = STR_BUF.with(std::cell::Cell::take);
    out.clear();
    // MUTANT `tconcat_last_skip`: the last element is left out
    let n = if mutants::active("tconcat_last_skip") {
        n - 1
    } else {
        n
    };
    // (two copies of the loop: the one without a separator stays as tight as it was)
    let ok = if sep.is_empty() {
        tconcat_fill::<false>(t, n, sep, &mut out)
    } else {
        tconcat_fill::<true>(t, n, sep, &mut out)
    };
    // MUTANT `tconcat_kind_skip`: the result's length class is not compared with the recorded one
    let r = if ok
        && ((out.len() > rn_core::string::MAX_SHORT_LEN) == (fl & 2 != 0)
            || mutants::active("tconcat_kind_skip"))
    {
        bytes_core(st, &out)
    } else {
        0
    };
    out.clear();
    out.shrink_to(1 << 16);
    STR_BUF.with(|c| c.set(out));
    r
}

thread_local! {
    /// The packed captures the last `MATCHN` op found, for the `MATCHCAP` ops right behind it.
    static MATCH_STASH: std::cell::Cell<[u64; lib::MATCH_CAPS]> = const { std::cell::Cell::new([0; lib::MATCH_CAPS]) };
}

/// `LIB MATCHN` (see [`lib::MATCHN`]) and, with `find`, `LIB FINDN` (see [`lib::FINDN`]).
fn matchn_core(find: bool, fl: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VLNGSTR, LUA_VSHRSTR};
    let strv = |p: u64, long: bool| -> Option<rn_core::string::StrRef> {
        let tag = if long {
            ctb(LUA_VLNGSTR)
        } else {
            ctb(LUA_VSHRSTR)
        };
        // SAFETY: caller contract of `lib_core`; `Value` is `repr(C)` `{ tag word, payload }`.
        let v: Value = unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), p]) };
        v.as_strref()
    };
    let (Some(x), Some(y)) = (strv(args[0], fl & 1 != 0), strv(args[1], fl & 8 != 0)) else {
        return 0;
    };
    let (x, y) = (x.get().as_bytes(), y.get().as_bytes());
    if x.len() >= 1 << 31 || y.len() >= 1 << 31 {
        return 0;
    }
    let mut spans = [0u64; lib::MATCH_CAPS];
    let r = rn_std::pattern::find_with(x, y, args[2] as i64, find, false, |ms, s1, end| {
        let ms = ms?;
        // (`find`: the whole match is word 0, the pattern's captures follow)
        let first = usize::from(find);
        let nc = first + ms.ncaptures(!find);
        if !(2..=lib::MATCH_CAPS).contains(&nc) {
            return None;
        }
        let mut positions = 0u32;
        if find {
            spans[0] = (end as u64) << 32 | (s1 as u64 + 2);
        }
        for (i, span) in spans.iter_mut().enumerate().take(nc).skip(first) {
            *span = match ms.get_onecapture(i - first, s1, end).ok()? {
                rn_std::pattern::Cap::Str(sl) => {
                    let off = (sl.as_ptr() as usize).wrapping_sub(x.as_ptr() as usize);
                    if off > x.len() {
                        return None;
                    }
                    ((off + sl.len()) as u64) << 32 | (off as u64 + 2)
                }
                rn_std::pattern::Cap::Pos(p) => {
                    positions |= 1 << i;
                    (1u64 << 63) | p as u64
                }
            };
        }
        Some(lib::matchn_code(nc, positions))
    });
    match r {
        Ok(Some(Some(code))) => {
            MATCH_STASH.with(|c| c.set(spans));
            code
        }
        Ok(None) => 1,
        _ => 0,
    }
}

/// `LIB MATCHCAP` (see [`lib::MATCHCAP`]).
fn matchcap_core(args: [u64; 3]) -> u64 {
    // MUTANT `matchcap_first`: every capture is the first one
    let i = if mutants::active("matchcap_first") {
        0
    } else {
        args[1] as usize
    };
    MATCH_STASH.with(|c| c.get().get(i).copied().unwrap_or(0))
}

/// `LIB GSUB` (see [`lib::GSUB`]).
///
/// # Safety
/// `args` are live strings of the kinds the flags say.
unsafe fn gsub_core(st: &mut rn_core::state::State, fl: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VLNGSTR, LUA_VSHRSTR};
    let strv = |p: u64, long: bool| -> Option<rn_core::string::StrRef> {
        let tag = if long {
            ctb(LUA_VLNGSTR)
        } else {
            ctb(LUA_VSHRSTR)
        };
        // SAFETY: caller contract of `lib_core`; `Value` is `repr(C)` `{ tag word, payload }`.
        let v: Value = unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), p]) };
        v.as_strref()
    };
    let (Some(s), Some(p), Some(r)) = (
        strv(args[0], fl & 1 != 0),
        strv(args[1], fl & 8 != 0),
        strv(args[2], fl & 16 != 0),
    ) else {
        return 0;
    };
    let (sb, pb, rb) = (s.get().as_bytes(), p.get().as_bytes(), r.get().as_bytes());
    let mut out = STR_BUF.with(std::cell::Cell::take);
    out.clear();
    // MUTANT `gsub_max_one`: only the first match is replaced
    let max_s = if mutants::active("gsub_max_one") {
        1
    } else {
        sb.len() as i64 + 1
    };
    // MUTANT `gsub_kind_skip`: the result's length class is not compared with the recorded one
    let kind = |n: usize| {
        (n > rn_core::string::MAX_SHORT_LEN) == (fl & 2 != 0) || mutants::active("gsub_kind_skip")
    };
    let res = match rn_std::lib_string::jit_gsub(sb, pb, rb, max_s, &mut out) {
        // MUTANT `gsub_unchanged_pat`: an unchanged subject answers the pattern
        Some(false) if kind(sb.len()) => args[usize::from(mutants::active("gsub_unchanged_pat"))],
        Some(true) if out.len() <= lib::REP_MAX && kind(out.len()) => bytes_core(st, &out),
        _ => 0,
    };
    out.clear();
    out.shrink_to(1 << 16);
    STR_BUF.with(|c| c.set(out));
    res
}

/// BUNDLE-C (`tfmt`): the values of the up to three operands of an `FMT` / `FMTX` op from the type fields of its flags (2 bits each from bit 4:
/// 0 integer, 1 short string, 2 long string, 3 none), and their number; `max` > 0 limits it (the extended form reads two). `None` for a
/// string operand that is not one.
fn fmt_values(
    fl: u32,
    args: [u64; 3],
    strv: &dyn Fn(u64, bool) -> Option<rn_core::string::StrRef>,
    max: usize,
) -> Option<([rn_core::value::Value; 3], usize)> {
    use rn_core::value::Value;
    let mut vals = [Value::NIL; 3];
    let mut n = 0;
    for j in 0..3 {
        if max != 0 && j == max {
            break;
        }
        vals[j] = match fl >> (4 + 2 * j) & 3 {
            // MUTANT `tfmt_float_as_int`: a float argument is read as an integer
            0 if fl >> (10 + j) & 1 != 0 && !mutants::active("tfmt_float_as_int") => {
                Value::float(f64::from_bits(args[j]))
            }
            0 => Value::int(args[j] as i64),
            c @ (1 | 2) => Value::string(strv(args[j], c == 2)?),
            _ => break,
        };
        n += 1;
    }
    Some((vals, n))
}

/// BUNDLE-H: the string of `kind` (`CHAR`, `CHAR2`, `CHAR3`) from the codes in `args`, or 0 above 255. Shared by [`lib_core`] and the lean entry [`jit_tr_lib_char`].
#[inline(always)]
fn char_core(st: &mut rn_core::state::State, kind: u32, args: [u64; 3]) -> u64 {
    let n = match kind {
        lib::CHAR => 1,
        lib::CHAR2 => 2,
        _ => 3,
    };
    let mut buf = [0u8; 3];
    for j in 0..n {
        // MUTANT `charn_range_skip`: a code above 255 is truncated
        if args[j] > 255 && !(kind != lib::CHAR && mutants::active("charn_range_skip")) {
            return 0;
        }
        buf[j] = args[j] as u8;
    }
    // MUTANT `charn_order`: the bytes come out reversed
    if kind != lib::CHAR && mutants::active("charn_order") {
        buf[..n].reverse();
    }
    // `buf` was just written by byte stores: the fresh variant reads it byte by byte (a wider load stalls on the store forwarding)
    short_core::<true>(
        st,
        &buf[..n],
        mutants::active("lib_bytes_small"),
        mutants::active("lib_no_gc_check"),
    )
}

/// `math.random(low, up)` (`RANDOM`: `args` = closure, low, up; the drawn integer plus one, 0 = nothing done) or `math.random()` (`RANDF`: the top 53
/// bits of the draw plus one). Shared by [`lib_core`] and the lean entry [`jit_tr_lib_random`].
///
/// # Safety
/// `args[0]` is a live C closure.
#[inline(always)]
unsafe fn random_core(kind: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VCCL};
    // SAFETY: caller contract; `Value` is `repr(C)` `{ tag word, payload }`.
    let v: Value =
        unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(ctb(LUA_VCCL)), args[0]]) };
    if kind == lib::RANDF {
        return match rn_std::lib_math::jit_random_float(&v) {
            // MUTANT `randf_plus_zero`: the result convention's `+ 1` is missing
            Some(m) => {
                if mutants::active("randf_plus_zero") {
                    m
                } else {
                    m + 1
                }
            }
            None => 0,
        };
    }
    let (low, up) = (args[1] as i64, args[2] as i64);
    // MUTANT `random_range_off`: the upper bound is one less
    let up = if mutants::active("random_range_off") {
        up.wrapping_sub(1)
    } else {
        up
    };
    match rn_std::lib_math::jit_random_range(&v, low, up) {
        Some(x) => (x as u64).wrapping_add(1),
        None => 0,
    }
}

/// BUNDLE-A: `FIND` / `FINDS` (the plain search, no allocation, no table touched). Shared by [`lib_core`] and the lean entry [`jit_tr_lib_find`].
#[inline(always)]
fn find_core(kind: u32, fl: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VLNGSTR, LUA_VSHRSTR};
    let strv = |p: u64, long: bool| -> Option<rn_core::string::StrRef> {
        let tag = if long {
            ctb(LUA_VLNGSTR)
        } else {
            ctb(LUA_VSHRSTR)
        };
        // SAFETY: caller contract of `lib_core`; `Value` is `repr(C)` `{ tag word, payload }`.
        let v: Value = unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), p]) };
        v.as_strref()
    };
    let (Some(x), Some(y)) = (strv(args[0], fl & 1 != 0), strv(args[1], fl & 8 != 0)) else {
        return 0;
    };
    let (x, y) = (x.get().as_bytes(), y.get().as_bytes());
    // MUTANT `find_specials_skip`: a non-plain call is searched plainly even when the pattern has specials now
    if kind == lib::FINDS
        && !mutants::active("find_specials_skip")
        && !rn_std::pattern::nospecials(y)
    {
        return 0;
    }
    // MUTANT `find_init_neg_skip`: a negative start counts from 1
    let init = if mutants::active("find_init_neg_skip") && (args[2] as i64) < 0 {
        1
    } else {
        args[2] as i64
    };
    let found = if init == 1 {
        rn_std::pattern::memfind(x, y)
    } else {
        rn_std::pattern::find_plain_pos(x, y, init)
    };
    match found {
        Some(pos) => pos as u64 + 2,
        None => 1,
    }
}

/// T8: `FINDP` (see [`lib::FINDP`]): the library's matcher on a pattern without captures. No allocation, no table touched.
#[inline(always)]
fn findp_core(fl: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VLNGSTR, LUA_VSHRSTR};
    let strv = |p: u64, long: bool| -> Option<rn_core::string::StrRef> {
        let tag = if long {
            ctb(LUA_VLNGSTR)
        } else {
            ctb(LUA_VSHRSTR)
        };
        // SAFETY: caller contract of `lib_core`; `Value` is `repr(C)` `{ tag word, payload }`.
        let v: Value = unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), p]) };
        v.as_strref()
    };
    let (Some(x), Some(y)) = (strv(args[0], fl & 1 != 0), strv(args[1], fl & 8 != 0)) else {
        return 0;
    };
    let (x, y) = (x.get().as_bytes(), y.get().as_bytes());
    if x.len() >= 1 << 31 || y.len() >= 1 << 31 {
        return 0;
    }
    // MUTANT `findp_init_skip`: the start argument is ignored (a search from 1)
    let init = if mutants::active("findp_init_skip") {
        1
    } else {
        args[2] as i64
    };
    let r = rn_std::pattern::find_with(x, y, init, true, false, |ms, s1, end| match ms {
        Some(ms) => {
            // MUTANT `findp_caps_skip`: a pattern with captures is answered with the whole match
            if mutants::active("findp_caps_skip") || ms.captures(None).is_ok_and(|c| c.is_empty()) {
                Some((s1 as u64 + 1, end as u64))
            } else {
                None
            }
        }
        None => Some((s1 as u64 + 1, end as u64)),
    });
    match r {
        // MUTANT `findp_end_off`: the end is one too small
        Ok(Some(Some((start, end)))) => {
            let end = if mutants::active("findp_end_off") {
                end.wrapping_sub(1)
            } else {
                end
            };
            end << 32 | (start + 1)
        }
        Ok(None) => 1,
        _ => 0,
    }
}

/// T8: `FINDM` (see [`lib::FINDM`]): the span of the result of `string.match` for a pattern with no capture or one string capture, packed as `FINDP` does.
#[inline(always)]
fn findm_core(fl: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VLNGSTR, LUA_VSHRSTR};
    let strv = |p: u64, long: bool| -> Option<rn_core::string::StrRef> {
        let tag = if long {
            ctb(LUA_VLNGSTR)
        } else {
            ctb(LUA_VSHRSTR)
        };
        // SAFETY: caller contract of `lib_core`; `Value` is `repr(C)` `{ tag word, payload }`.
        let v: Value = unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), p]) };
        v.as_strref()
    };
    let (Some(x), Some(y)) = (strv(args[0], fl & 1 != 0), strv(args[1], fl & 8 != 0)) else {
        return 0;
    };
    let (x, y) = (x.get().as_bytes(), y.get().as_bytes());
    if x.len() >= 1 << 31 || y.len() >= 1 << 31 {
        return 0;
    }
    // Fast path for the common whitespace-skip idiom `string.match(s, "%s*()", init)`.
    if y == b"%s*()" {
        let init = rn_std::pattern::posrelat_i(args[2] as i64, x.len()) - 1;
        if init > x.len() {
            return 1;
        }
        let mut i = init;
        while i < x.len() && (x[i] == b' ' || (x[i] >= 0x09 && x[i] <= 0x0d)) {
            i += 1;
        }
        return (1u64 << 63) | ((i + 1) as u64);
    }
    let r = rn_std::pattern::find_with(x, y, args[2] as i64, false, false, |ms, s1, end| {
        // the first capture only, no `captures()` vector (an allocation per call: real_dis_ppc +5 % instructions, docs/JIT_TRACE.md section 56)
        let ms = ms?;
        let nc = ms.ncaptures(true);
        // MUTANT `findm_caps_skip`: the first of several captures is the result
        if nc == 0 || (nc != 1 && !mutants::active("findm_caps_skip")) {
            return None;
        }
        match ms.get_onecapture(0, s1, end).ok()? {
            rn_std::pattern::Cap::Str(sl) => {
                let off = (sl.as_ptr() as usize).wrapping_sub(x.as_ptr() as usize);
                (off <= x.len()).then(|| (off as u64, (off + sl.len()) as u64, false))
            }
            rn_std::pattern::Cap::Pos(p) => Some((p as u64, 0, true)),
        }
    });
    match r {
        Ok(Some(Some((pos, _, true)))) => (1u64 << 63) | pos,
        // MUTANT `findm_span_off`: the span starts one byte late
        Ok(Some(Some((off, end, false)))) => {
            let start = if mutants::active("findm_span_off") {
                off + 2
            } else {
                off + 1
            };
            end << 32 | (start + 1)
        }
        Ok(None) => 1,
        _ => 0,
    }
}

/// `a == b`, `a < b`, `a <= b` of two strings (`STREQ` / `STRLT` / `STRLE`; flag bits 0 / 3 = `a` / `b` long): 2 when true, 1 when false, 0 for a bad
/// operand. Shared by [`lib_core`] and the lean entry [`jit_tr_lib_cmp`].
///
/// # Safety
/// The operands are live strings of the kinds the flags say.
#[inline(always)]
unsafe fn cmp_core_raw(kind: u32, fl: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VLNGSTR, LUA_VSHRSTR};
    // section 156I (`strcmpfast`): `<` / `<=` of two short strings: no kind decoding, word compares instead of libc `memcmp`
    if kind != lib::STREQ
        && fl & 9 == 0
        && super::cache::strcmpfast_on()
        && !mutants::active("strcmp_lt_as_le")
    {
        // SAFETY: the flags say both operands are live short strings (caller contract).
        let (x, y) = unsafe {
            (
                rn_core::string::LuaString::short_bytes_raw(
                    args[0] as *const rn_core::string::LuaString,
                ),
                rn_core::string::LuaString::short_bytes_raw(
                    args[1] as *const rn_core::string::LuaString,
                ),
            )
        };
        // MUTANT `strcmpfast_le_as_lt`: `<=` answers like `<`
        let r = if kind == lib::STRLT || mutants::active("strcmpfast_le_as_lt") {
            rn_core::string::bytes_lt_fast(x, y)
        } else {
            rn_core::string::bytes_le_fast(x, y)
        };
        return 1 + u64::from(r);
    }
    let strv = |p: u64, long: bool| -> Option<rn_core::string::StrRef> {
        let tag = if long {
            ctb(LUA_VLNGSTR)
        } else {
            ctb(LUA_VSHRSTR)
        };
        // SAFETY: caller contract; `Value` is `repr(C)` `{ tag word, payload }`.
        let v: Value = unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), p]) };
        v.as_strref()
    };
    let (Some(x), Some(y)) = (strv(args[0], fl & 1 != 0), strv(args[1], fl & 8 != 0)) else {
        return 0;
    };
    // section 120D (S3, `lfp`): different fingerprints decide `==` from the headers
    if kind == lib::STREQ && rn_core::string::LuaString::fp_differ(&x.get(), &y.get()) {
        return 1;
    }
    let (x, y) = (x.get().as_bytes(), y.get().as_bytes());
    let fast = super::cache::strcmpfast_on();
    let r = match kind {
        lib::STREQ => x == y,
        lib::STRLT if fast => rn_core::string::bytes_lt_fast(x, y),
        lib::STRLT => x < y,
        _ if fast => rn_core::string::bytes_le_fast(x, y),
        _ => x <= y,
    };
    // MUTANT `strcmp_lt_as_le`: `<` answers like `<=`
    let r = if kind == lib::STRLT && mutants::active("strcmp_lt_as_le") {
        x <= y
    } else {
        r
    };
    1 + u64::from(r)
}

#[inline(always)]
fn cmp_core(kind: u32, fl: u32, args: [u64; 3]) -> u64 {
    // SAFETY: the contract of [`lib_core`].
    unsafe { cmp_core_raw(kind, fl, args) }
}

/// Section 111A-L (`caseid`): the switch of the trace helpers' `lower` / `upper` identity: bit 256 of `RUSTYNAIL_STR_FAST` (rn-std's
/// `strfast::CASEID`, read here because rn-jit does not depend on rn-std; the same default), read once per process.
pub fn caseid_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("RUSTYNAIL_STR_FAST") {
        Ok(v) => {
            let v = v.trim();
            match v.strip_prefix("0x") {
                Some(h) => u32::from_str_radix(h, 16).ok(),
                None => v.parse().ok(),
            }
            .map_or(CASEID_DEFAULT, |m| m & 256 != 0)
        }
        Err(_) => CASEID_DEFAULT,
    })
}

/// The default of [`caseid_on`] (rn-std's `strfast::DEFAULT` has the same bit).
pub const CASEID_DEFAULT: bool = true;

/// Section 153D.1 (`patsite`): the knob, read from the state's trace configuration (no clone).
#[inline(always)]
fn patsite_on(st: &mut rn_core::state::State) -> bool {
    let dp = crate::rt::data_ptr(st);
    // SAFETY: `data_ptr` is the live per-state data; read only.
    let d = unsafe { &*dp };
    d.tr.cfg.limits.patsite != 0
}

/// Section 153D.2 (`strfntls`): the knob, read from the state's trace configuration.
#[inline(always)]
fn strfntls_on(st: &mut rn_core::state::State) -> bool {
    let dp = crate::rt::data_ptr(st);
    // SAFETY: `data_ptr` is the live per-state data; read only.
    let d = unsafe { &*dp };
    d.tr.cfg.limits.strfntls != 0
}

/// Section 153D.2: the largest subject whose `lower` / `upper` / `reverse` result is built in a stack buffer.
const STRFN_STACK: usize = 128;

/// Section 111A-L (`caseid`, the trace side of rn-std's `STR_FAST` bit): a short string that has no letter of the other case is its own result
/// (the interned string the helper would find again).
#[inline(always)]
fn caseid_identity(kind: u32, fl: u32, b: &[u8]) -> bool {
    // MUTANT `lower_is_upper`: `lower` upper-cases
    if kind != lib::REVERSE && fl & 1 == 0 && caseid_on() && !mutants::active("lower_is_upper") {
        let other = if kind == lib::LOWER {
            rn_std::strfast::any_in_range::<b'A', b'Z'>(b)
        } else {
            rn_std::strfast::any_in_range::<b'a', b'z'>(b)
        };
        return !other || mutants::active("caseid_any");
    }
    false
}

/// BUNDLE-H: `LOWER` / `UPPER` / `REVERSE` / `REP` / `REPS` (see the kinds in `ir::lib`). Shared by [`lib_core`] and the lean entry [`jit_tr_lib_strfn`].
#[inline(always)]
fn strfn_core(st: &mut rn_core::state::State, kind: u32, fl: u32, args: [u64; 3]) -> u64 {
    let raw_bytes = |p: u64, long: bool| -> Option<&[u8]> {
        let p = p as *const rn_core::string::LuaString;
        if p.is_null() {
            return None;
        }
        // SAFETY: caller contract of `lib_core` / `jit_tr_libd_strfn`; `p` is a live short/long string.
        Some(unsafe {
            if long {
                rn_core::string::LuaString::bytes_raw(p)
            } else {
                rn_core::string::LuaString::short_bytes_raw(p)
            }
        })
    };
    let Some(b) = raw_bytes(args[0], fl & 1 != 0) else {
        return 0;
    };
    // section 153D.2 (`strfntls`): `lower` / `upper` / `reverse` of a short subject build the result in a stack buffer: no thread-local scratch
    // vector taken and put back per call
    if kind != lib::REP && kind != lib::REPS && b.len() <= STRFN_STACK && strfntls_on(st) {
        if caseid_identity(kind, fl, b) {
            return args[0];
        }
        let n = b.len();
        let mut sb = [0u8; STRFN_STACK];
        let out = &mut sb[..n];
        match kind {
            // MUTANT `lower_is_upper`: `lower` upper-cases
            lib::LOWER if !mutants::active("lower_is_upper") => {
                for (d, c) in out.iter_mut().zip(b) {
                    *d = c.to_ascii_lowercase();
                }
            }
            lib::LOWER | lib::UPPER => {
                for (d, c) in out.iter_mut().zip(b) {
                    *d = c.to_ascii_uppercase();
                }
            }
            _ => {
                // reverse 8 bytes at a time (a byte-wise `iter().rev()` loop compiled to ~5 instructions per byte under PGO: `lib/reverse`
                // executed 47 % more instructions than with the thread-local vector)
                let mut i = 0;
                while i + 8 <= n {
                    let mut w = [0u8; 8];
                    w.copy_from_slice(&b[n - i - 8..n - i]);
                    out[i..i + 8]
                        .copy_from_slice(&u64::from_le_bytes(w).swap_bytes().to_le_bytes());
                    i += 8;
                }
                while i < n {
                    out[i] = b[n - 1 - i];
                    i += 1;
                }
            }
        }
        // MUTANT `strfntls_len_off`: the last byte of the result is dropped
        let n = if mutants::active("strfntls_len_off") && n > 0 {
            n - 1
        } else {
            n
        };
        return bytes_core(st, &sb[..n]);
    }
    let mut buf = STR_BUF.with(std::cell::Cell::take);
    buf.clear();
    if kind == lib::REP || kind == lib::REPS {
        let sep: &[u8] = if kind == lib::REPS {
            match raw_bytes(args[2], fl & 16 != 0) {
                Some(b) => b,
                None => return 0,
            }
        } else {
            b""
        };
        let n = args[1] as i64;
        let per = b.len() + sep.len();
        let total = if n <= 0 || per == 0 {
            0
        } else {
            match per.checked_mul(n as usize) {
                Some(t) if t - sep.len() <= lib::REP_MAX || mutants::active("rep_cap_skip") => {
                    t - sep.len()
                }
                _ => {
                    STR_BUF.with(|c| c.set(buf));
                    return 0;
                }
            }
        };
        if (total > rn_core::string::MAX_SHORT_LEN) != (fl & 2 != 0)
            && !mutants::active("lib_kind_skip")
        {
            STR_BUF.with(|c| c.set(buf));
            return 0;
        }
        // BUNDLE-R: one copy of `s` + `sep`, then the buffer doubles itself (`extend_from_within`) up to `n * per`, and the last separator
        // is cut off. MUTANT `rep_sep_trailing`: the separator also follows the last copy
        if total != 0 {
            let want = total + sep.len();
            buf.reserve(want);
            if per == 1 {
                buf.resize(want, if b.is_empty() { sep[0] } else { b[0] });
            } else {
                buf.extend_from_slice(b);
                buf.extend_from_slice(sep);
                while buf.len() < want {
                    let k = buf.len().min(want - buf.len());
                    buf.extend_from_within(..k);
                }
            }
            if !mutants::active("rep_sep_trailing") {
                buf.truncate(total);
            }
        }
    } else {
        // section 111A-L (`caseid`, the trace side of rn-std's `STR_FAST` bit): a short string that has no letter of the other case is its
        // own result (the interned string the helper would find again)
        if caseid_identity(kind, fl, b) {
            STR_BUF.with(|c| c.set(buf));
            return args[0];
        }
        match kind {
            // MUTANT `lower_is_upper`: `lower` upper-cases
            lib::LOWER if !mutants::active("lower_is_upper") => {
                buf.extend(b.iter().map(u8::to_ascii_lowercase))
            }
            lib::LOWER | lib::UPPER => buf.extend(b.iter().map(u8::to_ascii_uppercase)),
            _ => buf.extend(b.iter().rev()),
        }
    }
    let r = bytes_core(st, &buf);
    STR_BUF.with(|c| c.set(buf));
    r
}

/// BUNDLE-H (`libcall` bit 1): the common prologue of the lean entries of the `LIB` helpers (as [`jit_tr_lib_sub`]).
macro_rules! lean_lib {
    ($(#[$m:meta])* $name:ident, |$st:ident, $kind:ident, $fl:ident, $args:ident| $body:expr) => {
        $(#[$m])*
        ///
        /// # Safety
        /// As [`jit_tr_alloc`] with `ALLOC_LIB` of a kind the entry serves.
        pub unsafe extern "C" fn $name(
            th: *mut rn_core::state::Thread,
            _ci: *mut rn_core::state::CallInfo,
            a: u32,
            _y: u32,
        ) -> u32 {
            // SAFETY: `th` is the live thread pinned in `r12`.
            let mut $st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
            let budget = crate::rt::cnt_ptr(&mut $st);
            // SAFETY: as in `jit_tr_calln`.
            let area = unsafe { &mut *budget.cast::<u8>().add(exit_area::FROM_R15 as usize).cast::<super::ExitArea>() };
            let ($kind, $fl) = ((a >> 8) & 0xFF, a >> 16);
            let $args = [arg(area, 0), arg(area, 1), arg(area, 2)];
            let _ = ($kind, $fl);
            area.args[0] = $body;
            0
        }
    };
}

lean_lib!(
    /// BUNDLE-H: lean entry of `LIB char` / `char2` / `char3`.
    jit_tr_lib_char,
    |st, kind, _fl, args| char_core(
        &mut st,
        kind,
        if mutants::active("libk_lean_char_args") {
            [args[0], args[0], args[1]]
        } else {
            args
        }
    )
);
lean_lib!(
    /// BUNDLE-H: lean entry of `LIB random` / `randf`.
    jit_tr_lib_random,
    |st, kind, _fl, args| {
        let _ = &st;
        unsafe { random_core(kind, args) }
    }
);
lean_lib!(
    /// BUNDLE-H: lean entry of `LIB streq` / `strlt` / `strle`.
    jit_tr_lib_cmp,
    |st, kind, fl, args| {
        let _ = &st;
        cmp_core(
            kind,
            fl,
            if mutants::active("libk_lean_cmp_swapped") {
                [args[1], args[0], args[2]]
            } else {
                args
            },
        )
    }
);
lean_lib!(
    /// BUNDLE-H: lean entry of `LIB lower` / `upper` / `reverse` / `rep` / `reps`.
    jit_tr_lib_strfn,
    |st, kind, fl, args| strfn_core(&mut st, kind, fl, args)
);
lean_lib!(
    /// BUNDLE-R (`libcall` bit 9): lean entry of `LIB find` / `finds`.
    jit_tr_lib_find,
    |st, kind, fl, args| {
        let _ = &st;
        find_core(
            kind,
            fl,
            if mutants::active("libk_lean_find_swapped") {
                [args[1], args[0], args[2]]
            } else {
                args
            },
        )
    }
);

/// BUNDLE-H (`libcall` bit 1): the lean entry that serves `LIB` kind `kind`, if there is one.
fn lean_lib_entry(kind: u32, libcall: u32) -> Option<u64> {
    Some(match kind {
        lib::CHAR | lib::CHAR2 | lib::CHAR3 => jit_tr_lib_char as *const () as usize as u64,
        lib::RANDOM | lib::RANDF => jit_tr_lib_random as *const () as usize as u64,
        lib::STREQ | lib::STRLT | lib::STRLE => jit_tr_lib_cmp as *const () as usize as u64,
        lib::LOWER | lib::UPPER | lib::REVERSE | lib::REP | lib::REPS => {
            jit_tr_lib_strfn as *const () as usize as u64
        }
        lib::FIND | lib::FINDS if libcall & 512 != 0 => {
            jit_tr_lib_find as *const () as usize as u64
        }
        _ => return None,
    })
}

/// Section 68 (`regcall`): the register entries of the `LIB` helpers, called by `Op::CallD`: `f(a0, a1, a2, x, thread) -> result` with the
/// operands in the C argument registers (`x` = kind | flags << 8, the `a >> 8` of [`ALLOC_LIB`]), the result in `rax`. Each runs exactly the
/// core the lean entry or [`lib_core`] runs for its kind; no exit-area traffic, no `thread -> state -> data` walk for the kinds that do not
/// use the state.
macro_rules! libd {
    ($(#[$m:meta])* $name:ident, |$th:ident, $kind:ident, $fl:ident, $args:ident| $body:expr) => {
        $(#[$m])*
        ///
        /// # Safety
        /// As [`jit_tr_alloc`] with `ALLOC_LIB` of a kind the entry serves; `th` is the live thread.
        pub unsafe extern "C" fn $name(a0: u64, a1: u64, a2: u64, x: u64, $th: *mut rn_core::state::Thread) -> u64 {
            let x = x as u32;
            let ($kind, $fl) = (x & 0xFF, x >> 8);
            // MUTANT `regcall_args_rot`: the register entry takes its operands rotated by one
            let $args = if mutants::active("regcall_args_rot") { [a1, a2, a0] } else { [a0, a1, a2] };
            let _ = ($kind, $fl, $th);
            $body
        }
    };
}

libd!(
    /// Section 68: register entry of `LIB find` / `finds`.
    /// Wave 13: reads raw `LuaString` bytes directly (matching `jit_tr_libd_sub`) and takes a
    /// mutant-free fast path for plain `FIND` with `init == 1`.
    jit_tr_libd_find,
    |th, kind, fl, args| {
        let (px, py) = (
            args[0] as *const rn_core::string::LuaString,
            args[1] as *const rn_core::string::LuaString,
        );
        if px.is_null() || py.is_null() {
            return 0;
        }
        // SAFETY: `px` and `py` are live short/long strings per caller contract (`fl & 1` / `fl & 8`).
        let (x, y): (&[u8], &[u8]) = unsafe {
            let bx = if fl & 1 == 0 {
                rn_core::string::LuaString::short_bytes_raw(px)
            } else {
                rn_core::string::LuaString::bytes_raw(px)
            };
            let by = if fl & 8 == 0 {
                rn_core::string::LuaString::short_bytes_raw(py)
            } else {
                rn_core::string::LuaString::bytes_raw(py)
            };
            (bx, by)
        };
        let init = args[2] as i64;
        if kind == lib::FIND && init == 1 {
            return match rn_std::pattern::memfind(x, y) {
                Some(pos) => pos as u64 + 2,
                None => 1,
            };
        }
        if kind == lib::FINDS
            && !mutants::active("find_specials_skip")
            && !rn_std::pattern::nospecials(y)
        {
            return 0;
        }
        let init = if mutants::active("find_init_neg_skip") && init < 0 {
            1
        } else {
            init
        };
        let found = if init == 1 {
            rn_std::pattern::memfind(x, y)
        } else {
            rn_std::pattern::find_plain_pos(x, y, init)
        };
        match found {
            Some(pos) => pos as u64 + 2,
            None => 1,
        }
    }
);
libd!(
    /// Section 68: register entry of `LIB findp` / `findm`.
    jit_tr_libd_findp,
    |th, kind, fl, args| if kind == lib::FINDP { findp_core(fl, args) } else { findm_core(fl, args) }
);
libd!(
    /// Section 68: register entry of `LIB streq` / `strlt` / `strle`.
    jit_tr_libd_cmp,
    |th, kind, fl, args| cmp_core(kind, fl, args)
);
libd!(
    /// Section 68: register entry of `LIB random` / `randf`.
    jit_tr_libd_random,
    // SAFETY: the contract of the entry (`random_core`'s: a live closure of the kind).
    |th, kind, fl, args| unsafe { random_core(kind, args) }
);
libd!(
    /// Section 68: register entry of `LIB char` / `char2` / `char3`.
    jit_tr_libd_char,
    // SAFETY: `th` is the live thread.
    |th, kind, fl, args| char_core(&mut unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) }, kind, args)
);
libd!(
    /// Section 68: register entry of `LIB lower` / `upper` / `reverse` / `rep` / `reps`.
    jit_tr_libd_strfn,
    // SAFETY: `th` is the live thread.
    |th, kind, fl, args| strfn_core(&mut unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) }, kind, fl, args)
);
libd!(
    /// Section 68: register entry of `LIB sub` (the arm of [`lib_core`], as [`jit_tr_lib_sub`]).
    /// Streamlined fast path: reads raw `LuaString` bytes directly and handles 1-byte (`onebyte`)
    /// and 2..=8-byte (`sfc` front cache) substrings inline without an out-of-line call.
    jit_tr_libd_sub,
    |th, kind, fl, args| {
        let p = args[0] as *const rn_core::string::LuaString;
        if p.is_null() {
            return 0;
        }
        // SAFETY: `p` is a live short/long string per caller contract; `th` is the live thread.
        let b: &[u8] = unsafe {
            if fl & 1 == 0 {
                rn_core::string::LuaString::short_bytes_raw(p)
            } else {
                rn_core::string::LuaString::bytes_raw(p)
            }
        };
        let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
        let l = b.len();
        let (a1, a2) = (args[1] as i64, args[2] as i64);
        if a1 > 0
            && a2 >= a1
            && (a2 as usize) <= l
            && !mutants::active("sub_start_off")
        {
            let piece = &b[a1 as usize - 1..a2 as usize];
            let plen = piece.len();
            if plen <= 8 {
                if (fl & 2 != 0) && !mutants::active("lib_kind_skip") {
                    return 0;
                }
                let heap = st.heap();
                // Wave 35: check GC headroom before hashing/probing the string front cache.
                if !mutants::active("lib_no_gc_check") && !heap.jit_alloc_ok(0) {
                    return 0;
                }
                let hit = if plen >= 2 {
                    // SAFETY: `2 <= plen <= 8`.
                    unsafe { heap.jit_sfc_lookup(piece) }
                } else {
                    heap.jit_onebyte(piece[0])
                };
                if !hit.is_null() {
                    if plen >= 2 && !mutants::active("sfc_hit_no_revive") {
                        // SAFETY: `hit` is an interned string of this heap (1-byte strings are fixed in `Heap::new`).
                        unsafe { heap.jit_revive(hit) };
                    }
                    return hit as u64;
                }
                return bytes_core_small_miss(&mut st, piece);
            }
            if (plen > rn_core::string::MAX_SHORT_LEN) != (fl & 2 != 0)
                && !mutants::active("lib_kind_skip")
            {
                return 0;
            }
            return if plen <= rn_core::string::MAX_SHORT_LEN {
                short_core::<false>(
                    &mut st,
                    piece,
                    mutants::active("lib_bytes_small"),
                    mutants::active("lib_no_gc_check"),
                )
            } else {
                bytes_core_long(&mut st, piece)
            };
        }
        sub_piece(&mut st, b, fl, args)
    }
);
libd!(
    /// Dedicated register entry of `LIB iowrite`: writes a live short/long string directly to
    /// the default output stream without going through `lib_core` dispatch.
    jit_tr_libd_iowrite,
    |th, _kind, fl, args| unsafe {
        let mut st = rn_core::jit_hooks::state_from_thread(th.cast());
        let p = args[0] as *const rn_core::string::LuaString;
        if p.is_null() {
            return 0;
        }
        let bytes: &[u8] = if fl & 1 == 0 {
            rn_core::string::LuaString::short_bytes_raw(p)
        } else {
            let v: rn_core::value::Value = std::mem::transmute::<[u64; 2], rn_core::value::Value>([
                u64::from(rn_core::value::ctb(rn_core::value::LUA_VLNGSTR)),
                args[0],
            ]);
            let Some(sr) = v.as_strref() else {
                return 0;
            };
            sr.get().as_bytes()
        };
        u64::from(rn_std::lib_io::fast_io_write_bytes(&mut st, bytes))
    }
);
libd!(
    /// Dedicated register entry of `LIB iowrite_byte`: fused `io.write(string.char(b))` that
    /// checks `0 <= b <= 255` and appends 1 byte directly without interning a short string.
    jit_tr_libd_iowrite_byte,
    |th, _kind, _fl, args| unsafe {
        if args[0] > 255 {
            return 0;
        }
        let mut st = rn_core::jit_hooks::state_from_thread(th.cast());
        u64::from(rn_std::lib_io::fast_io_write_byte(&mut st, args[0] as u8))
    }
);
#[inline(always)]
unsafe fn gmatch_core(st: &mut rn_core::state::State, fl: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VCCL};
    // SAFETY: caller contract: a live C closure (the trace's type guard on the operand); `Value` is `repr(C)` `{ tag word, payload }`.
    let v: Value =
        unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(ctb(LUA_VCCL)), args[0]]) };
    let want_long = fl & 2 != 0;
    let mut res = 0u64;
    let plus = patsite_on(st);
    let mut with = |b: &[u8]| -> bool {
        if (b.len() > rn_core::string::MAX_SHORT_LEN) != want_long
            && !mutants::active("gm_kind_skip")
        {
            return false;
        }
        res = bytes_core(st, b);
        res != 0
    };
    // MUTANT `gm_no_commit`: the position upvalues stay (the loop never advances)
    let commit = !mutants::active("gm_no_commit");
    match rn_std::lib_string::jit_gmatch_step(&v, commit, plus, &mut with) {
        rn_std::lib_string::GmStep::Yield(_) => res,
        // the iteration is over (state advanced like the C function does): 1, which the guard behind the helper tells from a string
        rn_std::lib_string::GmStep::End => 1,
        _ => 0,
    }
}

#[inline(always)]
unsafe fn gmatch_new_core(st: &mut rn_core::state::State, fl: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VLNGSTR, LUA_VSHRSTR};
    let strv = |p: u64, long: bool| -> Option<rn_core::string::StrRef> {
        let tag = if long {
            ctb(LUA_VLNGSTR)
        } else {
            ctb(LUA_VSHRSTR)
        };
        // SAFETY: caller contract; `Value` is `repr(C)` `{ tag word, payload }`.
        let v: Value = unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), p]) };
        v.as_strref()
    };
    let (Some(sv), Some(pv)) = (strv(args[0], fl & 1 != 0), strv(args[1], fl & 8 != 0)) else {
        return 0;
    };
    // MUTANT `gmnew_swapped`: subject and pattern trade places
    let (sv, pv) = if mutants::active("gmnew_swapped") {
        (pv, sv)
    } else {
        (sv, pv)
    };
    rn_std::lib_string::jit_gmatch_new(st, sv, pv).map_or(0, |c| c.as_ptr() as u64)
}

#[inline(always)]
unsafe fn gmatch_end_core(st: &mut rn_core::state::State, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VCCL};
    // SAFETY: caller contract: a live C closure (the trace's type guard on the operand); `Value` is `repr(C)` `{ tag word, payload }`.
    let v: Value =
        unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(ctb(LUA_VCCL)), args[0]]) };
    let plus = patsite_on(st);
    // a probe without effects first: a match left (the callback refuses it, nothing is committed) or anything else answers 0
    match rn_std::lib_string::jit_gmatch_step(&v, false, plus, &mut |_| false) {
        rn_std::lib_string::GmStep::End => {
            let _ = rn_std::lib_string::jit_gmatch_step(&v, true, plus, &mut |_| false);
            1
        }
        _ => 0,
    }
}

#[inline(always)]
unsafe fn ipairs_end_core(args: [u64; 3]) -> u64 {
    // SAFETY: caller contract: a live table (the trace's type guard on the operand).
    let t = unsafe { rn_core::table::TableRef::from_raw(args[0] as *mut rn_core::table::Table) };
    u64::from(t.get_int(args[1] as i64).is_nil() || mutants::active("gfor_end_always"))
}

#[inline(always)]
fn tostr_core(st: &mut rn_core::state::State, fl: u32, args: [u64; 3]) -> u64 {
    match args[1] {
        0 => {
            if st.type_metatable(rn_core::value::LuaType::Number).is_some()
                && !mutants::active("tostr_meta_skip")
            {
                return 0;
            }
            let n = if fl & 4 != 0 {
                rn_core::number::Number::Float(f64::from_bits(args[0]))
            } else {
                rn_core::number::Number::Int(args[0] as i64)
            };
            rn_core::number::with_tostring(n, |b| {
                short_core::<true>(
                    st,
                    b,
                    mutants::active("lib_bytes_small"),
                    mutants::active("lib_no_gc_check"),
                )
            })
        }
        1 => {
            if st
                .type_metatable(rn_core::value::LuaType::String)
                .is_some_and(|mt| !mt.get_str(st.g().tostring_key).is_nil())
            {
                return 0;
            }
            args[0]
        }
        2 => {
            if st.type_metatable(rn_core::value::LuaType::Nil).is_some() {
                return 0;
            }
            bytes_core(st, b"nil")
        }
        3 => {
            if st
                .type_metatable(rn_core::value::LuaType::Boolean)
                .is_some()
            {
                return 0;
            }
            bytes_core(st, b"false")
        }
        4 => {
            if st
                .type_metatable(rn_core::value::LuaType::Boolean)
                .is_some()
            {
                return 0;
            }
            bytes_core(st, b"true")
        }
        _ => 0,
    }
}

libd!(
    /// Wave 9B-2: dedicated register entry of `LIB gmatch`.
    jit_tr_libd_gmatch,
    // SAFETY: `th` is the live thread; operands meet `gmatch_core`'s contract.
    |th, kind, fl, args| unsafe {
        gmatch_core(&mut rn_core::jit_hooks::state_from_thread(th.cast()), fl, args)
    }
);
libd!(
    /// Wave 9B-2: dedicated register entry of `LIB gmatch_new`.
    jit_tr_libd_gmatch_new,
    // SAFETY: `th` is the live thread; operands meet `gmatch_new_core`'s contract.
    |th, kind, fl, args| unsafe {
        gmatch_new_core(&mut rn_core::jit_hooks::state_from_thread(th.cast()), fl, args)
    }
);
libd!(
    /// Wave 9B-2: dedicated register entry of `LIB gmatch_end`.
    jit_tr_libd_gmatch_end,
    // SAFETY: `th` is the live thread; operands meet `gmatch_end_core`'s contract.
    |th, kind, fl, args| unsafe {
        gmatch_end_core(&mut rn_core::jit_hooks::state_from_thread(th.cast()), args)
    }
);
libd!(
    /// Wave 9B-2: dedicated register entry of `LIB ipairs_end` (no thread/state walk).
    jit_tr_libd_ipairs_end,
    // SAFETY: operands meet `ipairs_end_core`'s contract.
    |th, kind, fl, args| unsafe { ipairs_end_core(args) }
);
libd!(
    /// Wave 9B-2: dedicated register entry of `LIB tostr`.
    jit_tr_libd_tostr,
    // SAFETY: `th` is the live thread.
    |th, kind, fl, args| tostr_core(&mut unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) }, fl, args)
);
libd!(
    /// Section 68: register entry of every other `LIB` kind: [`lib_core`], as `jit_tr_alloc` runs it for `ALLOC_LIB`.
    jit_tr_libd,
    // SAFETY: `th` is the live thread; the operands meet `lib_core`'s contract (the entry's).
    |th, kind, fl, args| unsafe { lib_core(&mut rn_core::jit_hooks::state_from_thread(th.cast()), kind | fl << 8, args) }
);

/// Section 174AI (`regcall` bit 1): the dedicated register entry of `LIB strlt` / `strle` of two short strings (flags `fl & 9 == 0`): no
/// kind or flag decoding, no knob read, a single word-compare core. `LE` selects `<=`.
///
/// # Safety
/// `a0` and `a1` are live short strings.
#[inline(always)]
unsafe fn libd_strord<const LE: bool>(a0: u64, a1: u64) -> u64 {
    // SAFETY: per the contract.
    let (x, y) = unsafe {
        (
            rn_core::string::LuaString::short_bytes_raw(a0 as *const rn_core::string::LuaString),
            rn_core::string::LuaString::short_bytes_raw(a1 as *const rn_core::string::LuaString),
        )
    };
    // MUTANT `strord_le_as_lt`: the `<=` entry answers like `<`
    let r = if !LE || mutants::active("strord_le_as_lt") {
        rn_core::string::bytes_lt_fast(x, y)
    } else {
        rn_core::string::bytes_le_fast(x, y)
    };
    1 + u64::from(r)
}

/// Section 174AI: register entry of `LIB strlt` of two short strings.
///
/// # Safety
/// As [`libd_strord`].
pub unsafe extern "C" fn jit_tr_libd_strlt(
    a0: u64,
    a1: u64,
    _a2: u64,
    _x: u64,
    _th: *mut rn_core::state::Thread,
) -> u64 {
    // SAFETY: the contract of the entry.
    unsafe { libd_strord::<false>(a0, a1) }
}

/// Section 174AI: register entry of `LIB strle` of two short strings.
///
/// # Safety
/// As [`libd_strord`].
pub unsafe extern "C" fn jit_tr_libd_strle(
    a0: u64,
    a1: u64,
    _a2: u64,
    _x: u64,
    _th: *mut rn_core::state::Thread,
) -> u64 {
    // SAFETY: the contract of the entry.
    unsafe { libd_strord::<true>(a0, a1) }
}

/// Register entry of `LIB` `lib::TONUM_BASE` (`tonumber(s, base)`): parses directly into `area.args[1..3]` and returns `&area.args[1]` (or 0 on failure).
///
/// # Safety
/// `a0` is a live string of the kind bit 0 of `x >> 8` specifies; `th` is the live thread.
pub unsafe extern "C" fn jit_tr_libd_tonum_base(
    a0: u64,
    a1: u64,
    _a2: u64,
    x: u64,
    th: *mut rn_core::state::Thread,
) -> u64 {
    let fl = (x as u32) >> 8;
    let base = a1 as i64;
    if !(2..=36).contains(&base) {
        return 0;
    }
    let parsed = if fl & 1 != 0 {
        let tag = rn_core::value::ctb(rn_core::value::LUA_VLNGSTR);
        // SAFETY: caller contract: a live long string.
        let v: rn_core::value::Value =
            unsafe { std::mem::transmute::<[u64; 2], rn_core::value::Value>([u64::from(tag), a0]) };
        v.as_strref()
            .and_then(|s| rn_std::lib_base::jit_str2int_base(s.get().as_bytes(), base as u32))
    } else {
        // SAFETY: caller contract: a live short string.
        let bytes = unsafe {
            rn_core::string::LuaString::short_bytes_raw(a0 as *const rn_core::string::LuaString)
        };
        rn_std::lib_base::jit_str2int_base(bytes, base as u32)
    };
    let Some(i) = parsed else {
        return 0;
    };
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) };
    let budget = crate::rt::cnt_ptr(&mut st);
    // SAFETY: as in `jit_tr_lib_sub`.
    let area = unsafe {
        &mut *budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<super::ExitArea>()
    };
    area.args[1] = i as u64;
    area.args[2] = u64::from(rn_core::value::LUA_VNUMINT);
    area.args[3] = 0;
    std::ptr::addr_of!(area.args[1]) as u64
}

/// Section 68 (`regcall`): the register entry of `LIB` kind `kind`.
fn libd_entry(kind: u32) -> u64 {
    match kind {
        lib::FIND | lib::FINDS => jit_tr_libd_find as *const () as usize as u64,
        lib::SUB => jit_tr_libd_sub as *const () as usize as u64,
        lib::FINDP | lib::FINDM => jit_tr_libd_findp as *const () as usize as u64,
        lib::STREQ | lib::STRLT | lib::STRLE => jit_tr_libd_cmp as *const () as usize as u64,
        lib::RANDOM | lib::RANDF => jit_tr_libd_random as *const () as usize as u64,
        lib::CHAR | lib::CHAR2 | lib::CHAR3 => jit_tr_libd_char as *const () as usize as u64,
        lib::LOWER | lib::UPPER | lib::REVERSE | lib::REP | lib::REPS => {
            jit_tr_libd_strfn as *const () as usize as u64
        }
        lib::IOWRITE => jit_tr_libd_iowrite as *const () as usize as u64,
        lib::IOWRITE_BYTE => jit_tr_libd_iowrite_byte as *const () as usize as u64,
        lib::TONUM_BASE => jit_tr_libd_tonum_base as *const () as usize as u64,
        lib::GMATCH => jit_tr_libd_gmatch as *const () as usize as u64,
        lib::GMATCH_NEW => jit_tr_libd_gmatch_new as *const () as usize as u64,
        lib::GMATCH_END => jit_tr_libd_gmatch_end as *const () as usize as u64,
        lib::IPAIRS_END => jit_tr_libd_ipairs_end as *const () as usize as u64,
        lib::TOSTR => jit_tr_libd_tostr as *const () as usize as u64,
        _ => jit_tr_libd as *const () as usize as u64,
    }
}

/// The library-call helpers of P-B (`TOp::Lib`; `x` = kind | flags << 8, see [`ALLOC_LIB`]): they do exactly what the C function would do
/// for the arguments the recorder has seen, without the GC step, and return 0 ("did nothing": the trace exits and the interpreter runs the
/// call) for everything else.
///
/// * `SUB`: `args` = (string, i, j) -> the substring (`str_sub`); 0 if its kind is not the recorded one (flag bit 9).
/// * `BYTE`: `args` = (string, i) -> the byte plus one when `i` names exactly one byte, else 0.
/// * `CHAR`: `args[0]` = the code -> the one-byte string, 0 if it is above 255.
/// * `STRMETH`: `args[0]` = interned name -> the light C function stored under it in the `__index` table of the string metatable; 0 otherwise.
/// * `TYPE`: `args` = (C closure, type index) -> that upvalue string of the closure if it is `type`'s; 0 otherwise.
/// * `TYPENAME`: `args[0]` = index into [`lib::TYPENAMES`] -> the interned name.
/// * `TOSTR`: `args[0]` = the number bits (flag bit 10: float) -> its string; 0 if numbers have a metatable.
///
/// # Safety
/// The operands are live objects of the types the recorded kind and flags say (strings of the kind in flag bit 8, a live C closure).
pub unsafe fn lib_core(st: &mut rn_core::state::State, x: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value, LUA_VCCL, LUA_VLNGSTR, LUA_VSHRSTR};
    let (kind, fl) = (x & 0xFF, x >> 8);
    let strv = |p: u64, long: bool| -> Option<rn_core::string::StrRef> {
        let tag = if long {
            ctb(LUA_VLNGSTR)
        } else {
            ctb(LUA_VSHRSTR)
        };
        // SAFETY: caller contract; `Value` is `repr(C)` `{ tag word, payload }`.
        let v: Value = unsafe { std::mem::transmute::<[u64; 2], Value>([u64::from(tag), p]) };
        v.as_strref()
    };
    match kind {
        lib::SUB | lib::BYTE => {
            let Some(s) = strv(args[0], fl & 1 != 0) else {
                return 0;
            };
            let b = s.get().as_bytes();
            let l = b.len();
            let posrelat = |pos: i64| -> usize {
                if pos > 0 {
                    pos as usize
                } else if pos == 0 || pos < -(l as i64) {
                    1
                } else {
                    l.wrapping_add(pos as usize).wrapping_add(1)
                }
            };
            let endpos = |pos: i64| -> usize {
                if pos > l as i64 {
                    l
                } else if pos >= 0 {
                    pos as usize
                } else if pos < -(l as i64) {
                    0
                } else {
                    l.wrapping_add(pos as usize).wrapping_add(1)
                }
            };
            if kind == lib::BYTE {
                let i = args[1] as i64;
                let (posi, pose) = (posrelat(i), endpos(i));
                if posi != pose || posi < 1 || posi > l {
                    return 0;
                }
                let byte = u64::from(b[posi - 1]);
                return if mutants::active("byte_plus1_skip") {
                    byte
                } else {
                    byte + 1
                };
            }
            sub_piece(st, b, fl, args)
        }
        lib::STREQ | lib::STRLT | lib::STRLE => cmp_core(kind, fl, args),
        lib::FIND | lib::FINDS => find_core(kind, fl, args),
        lib::FINDP => findp_core(fl, args),
        lib::FINDM => findm_core(fl, args),
        lib::FMTX => {
            // BUNDLE-C: stash the trailing arguments of the extended `FMT` form (see `lib::FMTX`)
            let Some((vals, n)) = fmt_values(fl, args, &strv, 0) else {
                return 0;
            };
            FMT_STASH.with(|c| c.set((vals, n)));
            1
        }
        k if lib::is_fmt(k) => {
            // BUNDLE-C (`tfmt`): the reference format engine on the argument values (see `rn_std::lib_string::jit_format`)
            let fid = ((k - lib::FMT_BASE) & 63) as usize;
            let Some(fmt) = rn_std::lib_string::jit_fmt_get(fid) else {
                return 0;
            };
            let ext = lib::is_fmt_ext(k);
            // the direct arguments: three (normal form) or two (extended form: the third operand is the stash op's result)
            let Some((d, dn)) = fmt_values(fl, args, &strv, if ext { 2 } else { 3 }) else {
                return 0;
            };
            let mut vals = [Value::NIL; 5];
            vals[..dn].copy_from_slice(&d[..dn]);
            let mut n = dn;
            if ext {
                // MUTANT `tfmt_stash_stale`: the stash is not cleared by the `FMT` that used it
                let (sv, sn) = if mutants::active("tfmt_stash_stale") {
                    FMT_STASH.with(|c| c.get())
                } else {
                    FMT_STASH.with(|c| c.replace(([Value::NIL; 3], 0)))
                };
                if sn == 0 || dn != 2 {
                    return 0;
                }
                vals[2..2 + sn].copy_from_slice(&sv[..sn]);
                n += sn;
            }
            // MUTANT `tfmt_args_swap`: the first two arguments swap
            if n >= 2 && mutants::active("tfmt_args_swap") {
                vals.swap(0, 1);
            }
            let mut out = FMT_BUF.with(std::cell::Cell::take);
            out.clear();
            // (section 121D: the compiled format found by its id)
            let ok = rn_std::lib_string::jit_format_id(st, fid, fmt, &vals[..n], &mut out);
            // MUTANT `tfmt_kind_skip`: the result kind is not compared with the recorded one
            let r = if ok
                && ((out.len() > rn_core::string::MAX_SHORT_LEN) == (fl & 2 != 0)
                    || mutants::active("tfmt_kind_skip"))
            {
                bytes_core(st, &out)
            } else {
                0
            };
            FMT_BUF.with(|c| c.set(out));
            r
        }
        // SAFETY: caller contract: a live table (the trace's type guard)
        lib::CONCAT => unsafe { tconcat_core(st, fl, args) },
        // SAFETY: caller contract: live strings (the trace's type guards)
        lib::GSUB => unsafe { gsub_core(st, fl, args) },
        lib::MATCHN => matchn_core(false, fl, args),
        lib::FINDN => matchn_core(true, fl, args),
        lib::MATCHCAP => matchcap_core(args),
        lib::GMATCH => unsafe { gmatch_core(st, fl, args) },
        lib::GMATCH_NEW => unsafe { gmatch_new_core(st, fl, args) },
        lib::ASIZE => {
            // SAFETY: caller contract: a live table (the trace's type guard on the operand; section 84.2: a table the trace created).
            let t = unsafe {
                rn_core::table::TableRef::from_raw(args[0] as *mut rn_core::table::Table)
            };
            // (the recorder emits it only for a size above the current one, as the interpreter's `SETLIST`; anything else is not a growth)
            let n = args[1] as i64;
            if n <= i64::from(t.array_size()) || n > i64::from(u32::MAX) {
                return 0;
            }
            u64::from(t.resize_array(st.heap(), n as u32).is_ok())
        }
        lib::CORO_STATUS => {
            // SAFETY: caller contract: a live thread (the trace's type guard on the operand).
            let v: Value = unsafe {
                std::mem::transmute::<[u64; 2], Value>([
                    u64::from(ctb(rn_core::value::LUA_VTHREAD)),
                    args[0],
                ])
            };
            let Some(bytes) = rn_std::lib_coroutine::jit_coro_status_str(st, v) else {
                return 0;
            };
            short_core::<false>(
                st,
                bytes,
                mutants::active("lib_bytes_small"),
                mutants::active("lib_no_gc_check"),
            )
        }
        lib::GMATCH_END => unsafe { gmatch_end_core(st, args) },
        lib::CCALLS => {
            let used =
                u64::from(rn_core::state::get_ccalls(st.ncalls_raw())) + args[0] + CCALLS_MARGIN;
            u64::from(
                used < u64::from(rn_core::state::LUAI_MAXCCALLS)
                    || mutants::active("ccalls_guard_off"),
            )
        }
        lib::SETMT => {
            // SAFETY: caller contract: `args[0]` a live table (the trace's type guard), `args[1]` a live table or 0.
            unsafe { setmt_core(st, args[0], args[1]) }
        }
        // SAFETY: caller contract: `args[0]` a live prototype (a constant of the trace, whose parent prototype the trace depends on), the values
        // live objects of the types in the flags.
        lib::CLOSURE => unsafe { super::cache::closure_core(st, fl, args) },
        // SAFETY: caller contract: `args[0]` the closure `LIB closure` just built, `args[1]` a live value / `UpVal` of the flags' type.
        lib::CLUPV => unsafe { super::cache::closure_upv_core(st, fl, args) },
        lib::IOWRITE => {
            let Some(s) = strv(args[0], fl & 1 != 0) else {
                return 0;
            };
            u64::from(rn_std::lib_io::fast_io_write_str(st, s))
        }
        lib::IOWRITE_BYTE => {
            if args[0] > 255 {
                return 0;
            }
            u64::from(rn_std::lib_io::fast_io_write_byte(st, args[0] as u8))
        }
        lib::IPAIRS_END => unsafe { ipairs_end_core(args) },
        lib::CHAR | lib::CHAR2 | lib::CHAR3 => char_core(st, kind, args),
        lib::RANDF | lib::RANDOM => {
            // SAFETY: caller contract: a live C closure (its tag is checked by the trace's type guard).
            unsafe { random_core(kind, args) }
        }
        lib::LOWER | lib::UPPER | lib::REVERSE | lib::REP | lib::REPS => {
            strfn_core(st, kind, fl, args)
        }
        lib::STRMETH => {
            let Some(key) = strv(args[0], false) else {
                return 0;
            };
            let Some(mt) = st.type_metatable(rn_core::value::LuaType::String) else {
                return 0;
            };
            let name = st.g().heap.tm_name(rn_core::meta::Tm::Index);
            let Some(ix) = mt.short_str_node(name) else {
                return 0;
            };
            let Some(idxt) = mt.node_value(ix).as_table() else {
                return 0;
            };
            let Some(kx) = idxt.short_str_node(key) else {
                return 0;
            };
            let v = idxt.node_value(kx);
            if v.tag() != rn_core::value::LUA_VLCF {
                return 0;
            }
            v.as_native().map_or(0, |f| f as usize as u64)
        }
        lib::TYPE => {
            // SAFETY: caller contract: a live C closure (its tag is checked by the trace's type guard).
            let v: Value = unsafe {
                std::mem::transmute::<[u64; 2], Value>([u64::from(ctb(LUA_VCCL)), args[0]])
            };
            let Some(c) = v.as_cclosure() else {
                return 0;
            };
            if c.f as usize != rn_core::jit_hooks::type_fn_addr()
                && !mutants::active("type_closure_unchecked")
            {
                return 0;
            }
            let k = args[1] as usize;
            if k >= c.nupvalues() {
                return 0;
            }
            c.upvalue(k).as_strref().map_or(0, |s| s.as_ptr() as u64)
        }
        // `math.type`: the two fixed strings of the heap (no hashing, no allocation), but like every helper that stands for a string push it
        // does nothing when the interpreter's `check_gc` right after the push would step the collector (`jit_alloc_ok(0)`)
        lib::TYPENAME if args[0] == 8 || args[0] == 9 => {
            let heap = st.heap();
            if !mutants::active("lib_no_gc_check") && !heap.jit_alloc_ok(0) {
                return 0;
            }
            heap.num_type_name(args[0] == 9).as_ptr() as u64
        }
        lib::TYPENAME => match lib::TYPENAMES.get(args[0] as usize) {
            Some(n) => short_core::<false>(
                st,
                n.as_bytes(),
                mutants::active("lib_bytes_small"),
                mutants::active("lib_no_gc_check"),
            ),
            None => 0,
        },
        lib::TOSTR => tostr_core(st, fl, args),
        _ => 0,
    }
}

/// The `NEWREF` insertion (see [`jit_tr_alloc`]).
///
/// # Safety
/// `t` is a live table, `key` a live interned short string.
pub unsafe fn newref_core(st: &mut rn_core::state::State, t: u64, key: u64) -> u64 {
    // SAFETY: caller contract; `Value` is `repr(C)` `{ tag word, payload }`.
    let (t, key) = unsafe {
        let kv: rn_core::value::Value = std::mem::transmute::<[u64; 2], rn_core::value::Value>([
            u64::from(rn_core::value::ctb(rn_core::value::LUA_VSHRSTR)),
            key,
        ]);
        (
            rn_core::table::TableRef::from_raw(t as *mut rn_core::table::Table),
            kv.as_strref().expect("short string key"),
        )
    };
    // MUTANT `newref_present_ok`: a key that is already there is "inserted" again (a store of the placeholder)
    let heap = st.heap();
    t.newref_shortstr_ptr(heap, key, mutants::active("newref_present_ok")) as u64
}

/// Deprecated since PIa: `ra::allocate` accepts the recorder's canonical form (`b = NOREF` on `K*`), so this is a
/// no-op kept for callers of the P5b pipeline. Returns 0.
#[deprecated(note = "ra::allocate accepts KPTR with b = NOREF since PIa")]
pub fn normalise_for_ra(_ir: &mut TraceIr) -> usize {
    0
}

// ---- the context ------------------------------------------------------------------------------------------------

fn area_m(off: usize) -> M {
    M {
        base: Base::Cnt,
        off: exit_area::FROM_R15 + off as i32,
    }
}

fn spill_m(s: u16) -> M {
    area_m(exit_area::SPILL + 8 * usize::from(s))
}

fn fm(slot: u16, off: i32) -> M {
    if slot == FUNC_SLOT {
        // the function slot below the root base: payload of the closure at `rbx - 16 + 8`
        return M {
            base: Base::Frame,
            off: off - 16,
        };
    }
    M {
        base: Base::Frame,
        off: i32::from(slot) * 16 + off,
    }
}

/// H2: identity of a frame chain (`FrameRestore` fields that the rebuild code embeds).
type MatKey = (u16, i16, u32, usize, usize, u16, bool);

fn rm(r: V, off: i32) -> M {
    M {
        base: Base::Reg(r),
        off,
    }
}

fn fits(v: i64) -> Option<i32> {
    i32::try_from(v).ok()
}

fn neg_cc(cc: Cc) -> Cc {
    match cc {
        Cc::Eq => Cc::Ne,
        Cc::Ne => Cc::Eq,
        Cc::Lt => Cc::Ge,
        Cc::Le => Cc::Gt,
        Cc::Gt => Cc::Le,
        Cc::Ge => Cc::Lt,
        Cc::Ult => Cc::Uge,
        Cc::Uge => Cc::Ult,
    }
}

fn collectable(t: Ty) -> bool {
    matches!(
        t,
        Ty::ShrStr | Ty::LngStr | Ty::Tab | Ty::Lcf | Ty::Ccl | Ty::Udata | Ty::Thread
    )
}

/// S4 (`shapemin`): the node vector references of the `HSHAPE`s of `ir` that cover fewer than `min` distinct `(node index, key)` pairs through covered `HREFK`s: such a guard saves
/// less than it costs (one compare per table visit against about two instructions per covered key) and makes the trace depend on the whole layout of the table.
pub(crate) fn shape_dropped(ir: &TraceIr, min: u32) -> Vec<Ref> {
    let mut out = Vec::new();
    if min == 0 {
        return out;
    }
    // (section 114D: one flat list of (node, key) pairs, sorted, instead of a key vector per node)
    let mut nodes: Vec<Ref> = Vec::new();
    for h in &ir.ins {
        if h.op == TOp::Hshape && !nodes.contains(&h.a) {
            nodes.push(h.a);
        }
    }
    if nodes.is_empty() {
        return out;
    }
    let mut keys: Vec<(u16, u32, Ref)> = Vec::new();
    for h in &ir.ins {
        if h.op == TOp::Hrefk && aux_bits(h.aux) & HREFK_COVERED != 0 {
            if let Some(n) = nodes.iter().position(|&x| x == h.a) {
                keys.push((n as u16, hrefk_idx(aux_bits(h.aux)), h.b));
            }
        }
    }
    keys.sort_unstable();
    keys.dedup();
    for (n, &node) in nodes.iter().enumerate() {
        let c = keys.iter().filter(|k| usize::from(k.0) == n).count();
        if (c as u32) < min {
            out.push(node);
        }
    }
    out
}

/// S4: the out-of-line path of an `HSHAPE` whose compare failed (registers as at the compare).
struct ShapeCold {
    label: L,
    /// The register holding the node vector.
    node: V,
    /// The generic stub of the handler exit (`exit::EXIT_SHAPE`).
    stub: L,
    lsizenode: u8,
    /// The ordinary exit of the guard.
    exit: L,
    /// Where the main path continues.
    back: L,
    /// The key (`displacement of the node from the vector start`, key bits) of every `HREFK` the guard covers.
    keys: Vec<(i32, u64)>,
}

struct Stub {
    snap: u32,
    entry: bool,
    /// P-L: the stub of a poll exit (always generic, tagged `exit::EXIT_POLL`).
    poll: bool,
    /// S4: the stub of a shape-guard exit with a zero layout id (always generic, tagged `exit::EXIT_SHAPE`).
    shape: bool,
    label: L,
}

/// Is a guard an entry check (3.3)? Exact, by position: a checked `SLOAD` / `EQREF` with an empty map and no frames
/// that is emitted in the entry segment (peeled layout: before `LOOP`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EntryKind {
    No,
    Yes,
    /// Rolled layout: the code of iteration 1 is the code of every iteration, so the first-iteration flag (extension
    /// slot [`FIRST_SLOT_K`]: set by the entry sequence, cleared at the back-edge) decides at the exit.
    FirstIter,
}

/// A dispatcher stub of a [`EntryKind::FirstIter`] guard: `if first { entry stub } else { plain stub }`.
struct Disp {
    label: L,
    entry: L,
    plain: L,
}

/// Section 114D (stage S): the stub labels of a trace by `(snapshot, kind)` (kind 0 plain, 1 entry check, 2 poll, 3 shape) in a table indexed by
/// the snapshot (a hash map per assembly before; every guard asks).
#[derive(Default, Clone)]
pub(crate) struct LabelTab(Vec<[L; 4]>);

const NO_L: L = L::MAX;

impl LabelTab {
    #[inline]
    fn get(&self, snap: u32, kind: u8) -> Option<L> {
        let l = self.0.get(snap as usize)?[usize::from(kind)];
        (l != NO_L).then_some(l)
    }

    #[inline]
    fn insert(&mut self, snap: u32, kind: u8, l: L) {
        let s = snap as usize;
        if self.0.len() <= s {
            self.0.resize(s + 1, [NO_L; 4]);
        }
        self.0[s][usize::from(kind)] = l;
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum RetSite {
    Any,
    Site(usize),
    Foreign,
}

struct Cx<'a> {
    ir: &'a TraceIr,
    al: &'a Allocation,
    snaps: &'a Snaps,
    env: &'a AsmEnv,
    p: Program,
    stubs: Vec<Stub>,
    /// `stubs` by `(snapshot, kind)`: 0 plain, 1 entry check, 2 poll, 3 shape (the lookups were linear scans: quadratic in the number of exits).
    stub_ix: LabelTab,
    /// `disps` by snapshot.
    disp_ix: LabelTab,
    disps: Vec<Disp>,
    /// The first-iteration flag is maintained (rolled layout, head data, some `FirstIter` guard).
    first_flag: bool,
    ext: u16,
    /// Temp registers saved in extension slots right now (nesting is not needed: one at a time per instruction).
    saved: Vec<(Loc, u16)>,
    nstubs: usize,
    /// `exit::pre_roll_snaps(ir)`.
    pre_snaps: Cow<'a, [bool]>,
    /// P3: snapshots used by a callee identity guard (`exit::guard_kinds` bit 1), empty without `AsmEnv::chain`.
    chain_snaps: Cow<'a, [bool]>,
    /// H2: `exit::site_classes(ir)`.
    sites: Cow<'a, [super::cache::ExitSite]>,
    /// H2: the frame chains whose rebuild code is shared (`mat_stub`), with their labels, and the chains themselves.
    mat_shared: Vec<(Vec<MatKey>, L)>,
    mat_frames: Vec<Vec<exit::FrameRestore>>,
    /// N2a: `(root_code, reload_frame)` of each `mat_frames` chain (`reload_frame == false` uses `AddFrame` instead of `ReloadFrame`).
    mat_codes: Vec<(u64, bool)>,
    /// B2 (`b2tag`): node addresses (refs of `HREFK` / `HREFV`) whose value tag byte is known at this point of the straight-line
    /// code (an earlier checked `HLOAD` of that type or an `HSTORE` of it).
    ktag: Vec<(Ref, u8)>,
    /// B1: the stack tags the trace's `SLOAD`s saw ([`exit::wb_ents`]): a writeback store of the same static tag is redundant.
    wb_ents: Vec<(u16, Ty)>,
    /// A2: the second entry's copy of the entry sequence is being emitted (`entry2_skip_entry_ok`).
    in_e2: bool,
    /// G1: the label to bind past the room checks of the second entry (`entry_checks`).
    e2n: Option<L>,
    /// B4-3 (`hkfuse`): the `HLOAD` (instruction index) whose value-tag check the preceding `HREFK` already did (one 16-bit compare of
    /// the value tag byte and the key tag byte).
    hk_fused: Option<usize>,
    /// J1-1: the fused pairs whose two guards leave through different snapshots: a failed 16-bit compare jumps to a cold
    /// disambiguator (`cmp byte [node + KEY_TT], tag; jne hrefk_exit; jmp hload_exit`), so each guard keeps its own exit (and class).
    hk_cold: Vec<HkCold>,
    /// S4: the cold paths of the `HSHAPE` guards.
    shape_cold: Vec<ShapeCold>,
    /// S4 (`shapemin`): the node vector references whose shape guard is not assembled (nor honoured by their `HREFK`s).
    shape_dropped: Vec<Ref>,
    /// CP1: the out-of-line spare-`CallInfo` repairs of the TR6b checks of natively entered frames: (slow label, resume label).
    rec_ci_cold: Vec<(L, L)>,
    /// K4: the out-of-line spare-`CallInfo` repairs of the TR6b check of a root entry: (slow label, resume label, entry-failure label).
    root_ci_cold: Vec<(L, L, L)>,
    /// P2-3a: the refund stubs of the `sub r, n; jl` budgets: `(label, exit, n)`: `add r, n; jmp exit`.
    bud_cold: Vec<(L, L, i32)>,
    /// Inside a peeled call-free loop body: FP constants hoisted into unused XMM registers before `LOOP`.
    in_loop: bool,
    loop_fconsts: Vec<(u64, X)>,
    /// Section 93.1 (`peep` bit 2): the out-of-line `TBAR` slow paths: (entry label, return label, instruction, call site, operands).
    tbar_cold: Vec<(L, L, usize, CallSite, [Loc; 2])>,
    /// Section 111A-L (`farr`): the out-of-line tag checks of float-array loads whose value was a NaN: (entry label, return label, exit label,
    /// the tag byte's address; section 154G: with a negated index register `n` the cold path first loads `V7 = -n`, the index of the address's `idx`).
    farr_cold: Vec<(L, L, L, Mi, Option<V>)>,
    /// Section 111A-L (`streqx`): the continuation labels of fused long-string compares: (index of the `LIB STREQ`, the label bound behind its
    /// outcome guard, two instructions later).
    streq_cont: Vec<(usize, L)>,
    /// Section 89.1 (`lzretf` bit 2): the native-return tails of lazy `RETF`s: `(label, exit, RETF instruction, its site)`.
    lzretf_alts: Vec<(L, L, usize, u64)>,
    /// Section 59 (`budhoist`): the plan of the hoisted budget of the loop, if any.
    bh: Option<BhPlan>,
    /// Section 59: the refund trampolines of the body exits: `(label, stub, extra)`: `budget += (cnt + extra) * n; cnt += bias; jmp stub`.
    bh_tramps: Vec<(L, L, i32)>,
    /// Section 59: the trampoline of each stub label (one per stub and `extra`).
    bh_tramp_ix: std::collections::HashMap<(L, i32), L>,
    /// Wave 12 (`poll_clamp`): clamped-budget poll elimination for non-`cloop` loops.
    pc: Option<PollClampPlan>,
    pc_tramps: Vec<(L, L)>,
    pc_tramp_ix: std::collections::HashMap<L, L>,
    /// R1: the cold exits of a carrying link: `(label, poll stub, stores)`: the carried writeback entries are stored (they are not on the stack yet), then
    /// control continues in the stub of the poll at the head.
    rc_cold: Vec<(L, L, Vec<(u16, Ref, Loc)>)>,
    /// R1: the cold blocks of the dense stores of the inline exit stubs of a root: `(label, back, stores)`: clear `HeadData::stale` (`V7` holds its address), store, jump back.
    dense_cold: Vec<(L, L, Vec<Op>)>,
    /// R1 (half A): the cold blocks of the carry paths of exit stubs that divert through the exit counter: `(label, generic twin, carry cell, exit map)`.
    carry_slow: Vec<(L, L, u64, ExitSnap)>,
    /// J1-1: number of `HREFK`+`HLOAD` pairs fused (`Asm::hk_fused`).
    hk_fused_n: u32,
    hk_split_n: u32,
    dbl: Vec<u32>,
    /// Section 187AV: `Asm::dj_sites`.
    dj_sites: Vec<DjAt>,
    /// Section 201BJ: the interned facts of the frame the native push at the end of this trace creates (`exit::push_facts`; 0: none).
    push_facts: u32,
    /// E6: `Asm::dl_ok`.
    dl_ok: Vec<u32>,
    /// S1: the deferred snapshots and the labels of their patchable `nop`s (`Asm::defer_g`).
    defer_g: Vec<(u32, L)>,
    /// S1: the label of the embedded shared exit routine (`Asm::shared_label`).
    shared_l: Option<L>,
    /// Section 122B.1: `Asm::poll_back`.
    poll_back: Vec<(u32, L)>,
    /// `Asm::irmap`.
    irmap: Vec<(u32, L)>,
    /// Section 122B.1: `Asm::shape_back`.
    shape_back: Vec<(u32, L)>,
    /// Section 75 (`retfuse`): the per-site tail labels the fused guards of a native return dispatch to (empty: not fused).
    rf_sites: Vec<L>,
    /// Section 75 (`retfuse`): the per-site tails of a frame known to be above the region root (lazy families; empty: none).
    rf_nr: Vec<L>,
    /// Section 79.6 (`retremat`): the registers the fused return's failure path materialises again (register, value).
    rf_remat: Vec<(V, Ref)>,
    /// Fused foreign-return check label (`recx` bit 5): `(foreign_chk, rr, fail)`.
    rf_foreign: Option<(L, RecRet, L)>,
    /// Deferred failure trampoline for late `rec_ret_guards`, emitted after `rec_ret_tail`: `(saved, fail, exit)`.
    rf_tramp: Option<(Vec<(V, u16)>, L, L)>,
    /// S1: assembling a deferred stub ([`assemble_deferred`]): the address of the trace's shared exit routine, which the generic twin jumps to (0: the normal
    /// assembly).
    twin_abs: u64,
    /// S1: the shared blocks the earlier deferred stubs of the trace placed (empty in the normal assembly).
    dshared: &'a DeferShared,
    ext_leave_used: [bool; 2],
    /// S1: labels that jump to such a block.
    tramps: Vec<(L, u64)>,
    /// S1: the emitted ones (`DeferredStub::far`).
    far: Vec<(L, u64)>,
    /// BUNDLE-K L1: labels of the shared leave blocks (`[0]`: plain, `[1]`: the innermost frame was just pushed natively), see [`Cx::lazy_leave_block`].
    lz_leave: [Option<L>; 2],
    /// Section 87 (`asmfuse`): the per-instruction allocation of the fused pass (owned, filled backwards as the pass goes; empty: read `al`).
    fal: super::ra::InsBuf,
    /// Section 87: the snapshot maps of the fused pass (filled when a snapshot's last guard is allocated; read by `hk_same_state`).
    fsnap: super::ra::SnapLocs,
    /// Section 87: the fused pass's free double register for the constant operands of `FCMP` (`Some`: use it instead of the whole-trace scan of `al`:
    /// in a backward pass the registers of the earlier instructions are not known, a register free at this point holds no live value here).
    ffree_x: Option<Option<u8>>,
    /// Section 87: the snapshot exits are not built yet (the fused pass registers stub labels before `build_exits_ex` runs).
    fbody: bool,
    /// Section 87: the call site of the instruction the fused pass is emitting (the registers to save around its helper call).
    fcall: Option<CallSite>,
    /// Section 103.1: the home slots the fused pass handed out so far (its `al` is a placeholder; the final allocation carries them as `homes`).
    fhomes: Vec<(u16, u16)>,
    /// Section 103.2 (`headfit`): the index of the loop head's `Pad` op in the program, and the label bound right behind the loop's back-edge.
    head_pad_at: Option<usize>,
    loop_end: Option<(L, bool)>,
    /// Section 113D (`be2`): the direct encoder of the body (`Some` while the fused pass runs with `be2`: [`Cx::push`] encodes at once),
    /// or (`be2` bit 1) the forward encoder of everything around the body of such a trace.
    enc: Option<Box<crate::benc::BodyEnc>>,
    /// Section 113D (`be2` bit 1): the pieces of the trace in front of the forward encoder's current piece.
    dpieces: Vec<crate::benc::Piece>,
}

/// Section 91: the owned assembler state that the fused pass (`fuse`) hands to [`assemble_fused`]: the body's program and every stub, cold block
/// and label table its emitters created (label numbers continue from it).
macro_rules! cx_state {
    ($($f:ident : $t:ty),* $(,)?) => {
        #[derive(Default)]
        pub(crate) struct CxState {
            $($f: $t),*
        }
        impl Cx<'_> {
            fn take_state(&mut self) -> CxState {
                CxState { $($f: std::mem::take(&mut self.$f)),* }
            }
            fn put_state(&mut self, s: CxState) {
                $(self.$f = s.$f;)*
            }
        }
    };
}

cx_state! {
    p: Program,
    stubs: Vec<Stub>,
    stub_ix: LabelTab,
    disp_ix: LabelTab,
    disps: Vec<Disp>,
    saved: Vec<(Loc, u16)>,
    mat_shared: Vec<(Vec<MatKey>, L)>,
    mat_frames: Vec<Vec<exit::FrameRestore>>,
    mat_codes: Vec<(u64, bool)>,
    hk_fused: Option<usize>,
    hk_cold: Vec<HkCold>,
    shape_cold: Vec<ShapeCold>,
    rec_ci_cold: Vec<(L, L)>,
    root_ci_cold: Vec<(L, L, L)>,
    bud_cold: Vec<(L, L, i32)>,
    // (section 100.5: the two cold lists of sections 93.1 / 89.1 were missing here: a fused body's `TBAR` slow paths and lazy-`RETF` tails were
    // dropped between the passes, `UnboundLabel` for every fused side trace with a cold `TBAR`, e.g. awfy/richards)
    tbar_cold: Vec<(L, L, usize, CallSite, [Loc; 2])>,
    farr_cold: Vec<(L, L, L, Mi, Option<V>)>,
    streq_cont: Vec<(usize, L)>,
    lzretf_alts: Vec<(L, L, usize, u64)>,
    bh_tramps: Vec<(L, L, i32)>,
    bh_tramp_ix: std::collections::HashMap<(L, i32), L>,
    rc_cold: Vec<(L, L, Vec<(u16, Ref, Loc)>)>,
    dense_cold: Vec<(L, L, Vec<Op>)>,
    carry_slow: Vec<(L, L, u64, ExitSnap)>,
    hk_fused_n: u32,
    hk_split_n: u32,
    dbl: Vec<u32>,
    dj_sites: Vec<DjAt>,
    dl_ok: Vec<u32>,
    defer_g: Vec<(u32, L)>,
    shared_l: Option<L>,
    rf_sites: Vec<L>,
    rf_nr: Vec<L>,
    ext_leave_used: [bool; 2],
    tramps: Vec<(L, u64)>,
    far: Vec<(L, u64)>,
    lz_leave: [Option<L>; 2],
    // (section 115D: the fused pass computed it; `assemble_dl_in` does not again)
    shape_dropped: Vec<Ref>,
}

/// Section 91: what the fused pass (`fuse::run`) hands to [`assemble_dl_in`] in place of the per-instruction walk: the assembler state with the
/// body's micro-ops in program order, and per instruction the index of the body op where its code starts behind the R2 room checks (the place of the
/// native return's guards and of the second entry's label).
pub(crate) struct FusedBody {
    pub(crate) st: CxState,
    pub(crate) at: Vec<u32>,
    /// Section 113D (`be2` bit 1): the rest of the trace is encoded directly too (the body is a blob).
    pub(crate) direct: bool,
}

/// Pooled scratch buffers for `Cx` so `assemble_deferred` / `deferred_count` / `assemble_dl_in`
/// reuse their vectors, maps, and `Box<BodyEnc>` across calls.
struct CxScratch {
    ops: Vec<Op>,
    stubs: Vec<Stub>,
    stub_ix: LabelTab,
    disp_ix: LabelTab,
    disps: Vec<Disp>,
    saved: Vec<(Loc, u16)>,
    mat_shared: Vec<(Vec<MatKey>, L)>,
    mat_frames: Vec<Vec<exit::FrameRestore>>,
    mat_codes: Vec<(u64, bool)>,
    ktag: Vec<(Ref, u8)>,
    wb_ents: Vec<(u16, Ty)>,
    hk_cold: Vec<HkCold>,
    shape_cold: Vec<ShapeCold>,
    shape_dropped: Vec<Ref>,
    rec_ci_cold: Vec<(L, L)>,
    root_ci_cold: Vec<(L, L, L)>,
    bud_cold: Vec<(L, L, i32)>,
    loop_fconsts: Vec<(u64, X)>,
    tbar_cold: Vec<(L, L, usize, CallSite, [Loc; 2])>,
    farr_cold: Vec<(L, L, L, Mi, Option<V>)>,
    streq_cont: Vec<(usize, L)>,
    lzretf_alts: Vec<(L, L, usize, u64)>,
    bh_tramps: Vec<(L, L, i32)>,
    bh_tramp_ix: std::collections::HashMap<(L, i32), L>,
    pc_tramps: Vec<(L, L)>,
    pc_tramp_ix: std::collections::HashMap<L, L>,
    rc_cold: Vec<(L, L, Vec<(u16, Ref, Loc)>)>,
    dense_cold: Vec<(L, L, Vec<Op>)>,
    carry_slow: Vec<(L, L, u64, ExitSnap)>,
    dbl: Vec<u32>,
    dj_sites: Vec<DjAt>,
    dl_ok: Vec<u32>,
    defer_g: Vec<(u32, L)>,
    poll_back: Vec<(u32, L)>,
    irmap: Vec<(u32, L)>,
    shape_back: Vec<(u32, L)>,
    rf_sites: Vec<L>,
    rf_nr: Vec<L>,
    rf_remat: Vec<(V, Ref)>,
    tramps: Vec<(L, u64)>,
    far: Vec<(L, u64)>,
    fhomes: Vec<(u16, u16)>,
    dpieces: Vec<crate::benc::Piece>,
    enc: Option<Box<crate::benc::BodyEnc>>,
}

thread_local! {
    static DEFER_POOL: std::cell::Cell<Option<Box<CxScratch>>> = const { std::cell::Cell::new(None) };
    static ASM_POOL: std::cell::Cell<Option<Box<CxScratch>>> = const { std::cell::Cell::new(None) };
    static FUSE_POOL: std::cell::Cell<Option<Box<CxScratch>>> = const { std::cell::Cell::new(None) };
    static DEFER_EM: std::cell::Cell<Option<crate::x86::Emitted>> = const { std::cell::Cell::new(None) };
    static DEFER_WANT: std::cell::Cell<Vec<bool>> = const { std::cell::Cell::new(Vec::new()) };
}

/// Returns a pooled `Emitted` buffer from a finished deferred stub back to `DEFER_EM`.
pub(crate) fn recycle_deferred_emitted(mut em: crate::x86::Emitted) {
    if em.code.capacity() > 65536 || em.label_off.capacity() > 4096 || em.refs.capacity() > 1024 {
        return;
    }
    em.code.clear();
    em.label_off.clear();
    em.refs.clear();
    DEFER_EM.with(|c| c.set(Some(em)));
}

impl CxScratch {
    fn recycle_to(
        mut self: Box<Self>,
        pool: &'static std::thread::LocalKey<std::cell::Cell<Option<Box<CxScratch>>>>,
    ) {
        self.ops.clear();
        self.stubs.clear();
        self.stub_ix.0.clear();
        self.disp_ix.0.clear();
        self.disps.clear();
        self.saved.clear();
        self.mat_shared.clear();
        self.mat_frames.clear();
        self.mat_codes.clear();
        self.ktag.clear();
        self.wb_ents.clear();
        self.hk_cold.clear();
        self.shape_cold.clear();
        self.shape_dropped.clear();
        self.rec_ci_cold.clear();
        self.root_ci_cold.clear();
        self.bud_cold.clear();
        self.loop_fconsts.clear();
        self.tbar_cold.clear();
        self.farr_cold.clear();
        self.streq_cont.clear();
        self.lzretf_alts.clear();
        self.bh_tramps.clear();
        self.bh_tramp_ix.clear();
        self.pc_tramps.clear();
        self.pc_tramp_ix.clear();
        self.rc_cold.clear();
        self.dense_cold.clear();
        self.carry_slow.clear();
        self.dbl.clear();
        self.dj_sites.clear();
        self.dl_ok.clear();
        self.defer_g.clear();
        self.poll_back.clear();
        self.irmap.clear();
        self.shape_back.clear();
        self.rf_sites.clear();
        self.rf_nr.clear();
        self.rf_remat.clear();
        self.tramps.clear();
        self.far.clear();
        self.fhomes.clear();
        self.dpieces.clear();
        pool.with(|c| c.set(Some(self)));
    }
}

/// Returns `ops` (and optional `Box<BodyEnc>`) from a finished `DeferredStub` to `DEFER_POOL`.
pub(crate) fn recycle_deferred_ops(ops: Vec<Op>) {
    if ops.capacity() == 0 || ops.capacity() > 16384 {
        return;
    }
    DEFER_POOL.with(|c| {
        if let Some(mut s) = c.take() {
            let mut ops = ops;
            ops.clear();
            if s.ops.capacity() < ops.capacity() {
                s.ops = ops;
            }
            c.set(Some(s));
        }
    });
}

impl<'a> Cx<'a> {
    /// Take a `Cx` backed by pooled scratch buffers (`DEFER_POOL` or `ASM_POOL`).
    fn from_pool(
        pool: &'static std::thread::LocalKey<std::cell::Cell<Option<Box<CxScratch>>>>,
        ir: &'a TraceIr,
        al: &'a Allocation,
        snaps: &'a Snaps,
        env: &'a AsmEnv,
        cap: usize,
    ) -> Cx<'a> {
        let Some(mut s) = pool.with(|c| c.take()) else {
            return Cx::with_cap(ir, al, snaps, env, cap);
        };
        if s.ops.capacity() < cap {
            s.ops.reserve(cap - s.ops.capacity());
        }
        Cx {
            ir,
            al,
            snaps,
            env,
            p: Program {
                ops: s.ops,
                nlabels: 0,
                blob: None,
            },
            stubs: s.stubs,
            stub_ix: s.stub_ix,
            disp_ix: s.disp_ix,
            disps: s.disps,
            first_flag: false,
            ext: al.nspill,
            saved: s.saved,
            nstubs: 0,
            pre_snaps: Cow::Borrowed(&[]),
            chain_snaps: Cow::Borrowed(&[]),
            sites: Cow::Borrowed(&[]),
            mat_shared: s.mat_shared,
            mat_frames: s.mat_frames,
            mat_codes: s.mat_codes,
            ktag: s.ktag,
            wb_ents: s.wb_ents,
            in_e2: false,
            e2n: None,
            hk_fused: None,
            hk_cold: s.hk_cold,
            shape_cold: s.shape_cold,
            shape_dropped: s.shape_dropped,
            rec_ci_cold: s.rec_ci_cold,
            root_ci_cold: s.root_ci_cold,
            bud_cold: s.bud_cold,
            in_loop: false,
            loop_fconsts: s.loop_fconsts,
            tbar_cold: s.tbar_cold,
            farr_cold: s.farr_cold,
            streq_cont: s.streq_cont,
            lzretf_alts: s.lzretf_alts,
            bh: None,
            bh_tramps: s.bh_tramps,
            bh_tramp_ix: s.bh_tramp_ix,
            pc: None,
            pc_tramps: s.pc_tramps,
            pc_tramp_ix: s.pc_tramp_ix,
            rc_cold: s.rc_cold,
            dense_cold: s.dense_cold,
            carry_slow: s.carry_slow,
            hk_fused_n: 0,
            hk_split_n: 0,
            dbl: s.dbl,
            dj_sites: s.dj_sites,
            push_facts: 0,
            dl_ok: s.dl_ok,
            defer_g: s.defer_g,
            shared_l: None,
            poll_back: s.poll_back,
            irmap: s.irmap,
            shape_back: s.shape_back,
            rf_sites: s.rf_sites,
            rf_nr: s.rf_nr,
            rf_remat: s.rf_remat,
            rf_foreign: None,
            rf_tramp: None,
            twin_abs: 0,
            dshared: &NO_SHARED,
            ext_leave_used: [false; 2],
            tramps: s.tramps,
            far: s.far,
            lz_leave: [None, None],
            fal: super::ra::InsBuf::default(),
            fsnap: Default::default(),
            ffree_x: None,
            fbody: false,
            fhomes: s.fhomes,
            head_pad_at: None,
            loop_end: None,
            fcall: None,
            enc: s.enc,
            dpieces: s.dpieces,
        }
    }

    fn recycle_to(
        self,
        pool: &'static std::thread::LocalKey<std::cell::Cell<Option<Box<CxScratch>>>>,
    ) {
        Box::new(CxScratch {
            ops: self.p.ops,
            stubs: self.stubs,
            stub_ix: self.stub_ix,
            disp_ix: self.disp_ix,
            disps: self.disps,
            saved: self.saved,
            mat_shared: self.mat_shared,
            mat_frames: self.mat_frames,
            mat_codes: self.mat_codes,
            ktag: self.ktag,
            wb_ents: self.wb_ents,
            hk_cold: self.hk_cold,
            shape_cold: self.shape_cold,
            shape_dropped: self.shape_dropped,
            rec_ci_cold: self.rec_ci_cold,
            root_ci_cold: self.root_ci_cold,
            bud_cold: self.bud_cold,
            loop_fconsts: self.loop_fconsts,
            tbar_cold: self.tbar_cold,
            farr_cold: self.farr_cold,
            streq_cont: self.streq_cont,
            lzretf_alts: self.lzretf_alts,
            bh_tramps: self.bh_tramps,
            bh_tramp_ix: self.bh_tramp_ix,
            pc_tramps: self.pc_tramps,
            pc_tramp_ix: self.pc_tramp_ix,
            rc_cold: self.rc_cold,
            dense_cold: self.dense_cold,
            carry_slow: self.carry_slow,
            dbl: self.dbl,
            dj_sites: self.dj_sites,
            dl_ok: self.dl_ok,
            defer_g: self.defer_g,
            poll_back: self.poll_back,
            irmap: self.irmap,
            shape_back: self.shape_back,
            rf_sites: self.rf_sites,
            rf_nr: self.rf_nr,
            rf_remat: self.rf_remat,
            tramps: self.tramps,
            far: self.far,
            fhomes: self.fhomes,
            dpieces: self.dpieces,
            enc: self.enc,
        })
        .recycle_to(pool);
    }

    /// [`Cx::new`] with room for `cap` micro-ops in the program.
    fn with_cap(
        ir: &'a TraceIr,
        al: &'a Allocation,
        snaps: &'a Snaps,
        env: &'a AsmEnv,
        cap: usize,
    ) -> Cx<'a> {
        Cx {
            ir,
            al,
            snaps,
            env,
            p: Program {
                ops: Vec::with_capacity(cap),
                nlabels: 0,
                blob: None,
            },
            stubs: Vec::new(),
            stub_ix: Default::default(),
            disp_ix: Default::default(),
            disps: Vec::new(),
            first_flag: false,
            ext: al.nspill,
            saved: Vec::new(),
            nstubs: 0,
            pre_snaps: Cow::Borrowed(&[]),
            chain_snaps: Cow::Borrowed(&[]),
            sites: Cow::Borrowed(&[]),
            mat_shared: Vec::new(),
            mat_frames: Vec::new(),
            mat_codes: Vec::new(),
            ktag: Vec::new(),
            wb_ents: Vec::new(),
            in_e2: false,
            e2n: None,
            hk_fused: None,
            hk_cold: Vec::new(),
            shape_cold: Vec::new(),
            shape_dropped: Vec::new(),
            rec_ci_cold: Vec::new(),
            root_ci_cold: Vec::new(),
            bud_cold: Vec::new(),
            in_loop: false,
            loop_fconsts: Vec::new(),
            tbar_cold: Vec::new(),
            farr_cold: Vec::new(),
            streq_cont: Vec::new(),
            lzretf_alts: Vec::new(),
            bh: None,
            bh_tramps: Vec::new(),
            bh_tramp_ix: std::collections::HashMap::new(),
            pc: None,
            pc_tramps: Vec::new(),
            pc_tramp_ix: std::collections::HashMap::new(),
            rc_cold: Vec::new(),
            dense_cold: Vec::new(),
            carry_slow: Vec::new(),
            hk_fused_n: 0,
            hk_split_n: 0,
            dbl: Vec::new(),
            dj_sites: Vec::new(),
            push_facts: 0,
            dl_ok: Vec::new(),
            defer_g: Vec::new(),
            shared_l: None,
            poll_back: Vec::new(),
            irmap: Vec::new(),
            shape_back: Vec::new(),
            rf_sites: Vec::new(),
            rf_nr: Vec::new(),
            rf_remat: Vec::new(),
            rf_foreign: None,
            rf_tramp: None,
            twin_abs: 0,
            dshared: &NO_SHARED,
            ext_leave_used: [false; 2],
            tramps: Vec::new(),
            far: Vec::new(),
            lz_leave: [None, None],
            fal: super::ra::InsBuf::default(),
            fsnap: Default::default(),
            ffree_x: None,
            fbody: false,
            fhomes: Vec::new(),
            head_pad_at: None,
            loop_end: None,
            fcall: None,
            enc: None,
            dpieces: Vec::new(),
        }
    }

    /// Places the loop head at a deterministic position inside a 64-byte line: `env.head_off` ([`HEAD_OFFSET`] by default) bytes after a
    /// line start.
    fn head_pad(&mut self) {
        self.push(Op::Align(LINE));
        self.head_pad_at = Some(self.p.ops.len());
        self.push(Op::Pad(self.env.head_off));
    }

    /// Section 103.2 (`headfit`): binds the label behind the loop's back-edge (the end of the loop body for the line count).
    fn bind_loop_end(&mut self, counted: bool) {
        let l = self.label();
        self.bind(l);
        self.loop_end = Some((l, counted));
    }

    #[inline(always)]
    fn push(&mut self, op: Op) {
        let Some(e) = self.enc.as_deref_mut() else {
            self.p.push(op);
            return;
        };
        // (section 115D, stage 2: the frequent kinds straight to their encoder; the kind is known where the micro-op is built)
        match op {
            Op::Ld { dst, w, m } => e.f_ld(dst, w, m),
            Op::St { w, m, src } if w != W::B1 => e.f_st(w, m, src),
            Op::Lea(d, m) => e.f_mreg(0, d, m),
            Op::LdF { dst, m } => e.f_mreg(1, dst, m),
            Op::StF { m, src } => e.f_mreg(2, src, m),
            Op::BrM { cc, w, m, imm, to } => e.f_brm(cc, w, m, imm, to),
            Op::BrM16 { cc, m, imm, to } => e.f_brm16(cc, m, imm, to),
            Op::BrMR { cc, m, src, to } => e.f_brmr(cc, m, src, to),
            Op::MovR(d, s) => e.f_movr(d, s),
            Op::Mov(v, i) => e.f_mov(v, i),
            Op::Add(d, s) => e.f_alu(0, d, s),
            Op::Or(d, s) => e.f_alu(1, d, s),
            Op::And(d, s) => e.f_alu(4, d, s),
            Op::Sub(d, s) => e.f_alu(5, d, s),
            Op::Xor(d, s) => e.f_alu(6, d, s),
            Op::Br { cc, a, b, to } => e.f_br(cc, a, b, to),
            Op::Jmp(l) => e.f_jmp(l),
            Op::Bind(l) => e.f_bind(l),
            Op::ExitStub { exitno, to, nop } => e.f_exitstub(exitno, to, nop),
            _ => self.push_enc(op),
        }
    }

    /// Section 113D (`be2`): the op is encoded at once (the body of a fused trace, or with bit 1 the whole trace).
    #[inline(never)]
    fn push_enc(&mut self, op: Op) {
        if let Some(e) = self.enc.as_mut() {
            // (MUTANT `be2_enc_drop_store`: a byte store of the direct encoder is dropped: the bytes differ from the micro-op path's)
            if mutants::active("be2_enc_drop_store")
                && matches!(
                    op,
                    Op::St {
                        w: crate::ir::W::B1,
                        ..
                    }
                )
            {
                return;
            }
            e.op(op);
        }
    }

    fn label(&mut self) -> L {
        self.p.label()
    }

    /// Section 113D: the body between two cut positions of its blob goes here.
    fn blob_piece(&mut self, from: u32, to: u32) {
        match self.enc.as_mut() {
            Some(e) => {
                let (end, nbind, nfix) = e.fwd_mark();
                e.piece_placed();
                self.dpieces
                    .push(crate::benc::Piece::F { end, nbind, nfix });
                self.dpieces.push(crate::benc::Piece::B { from, to });
            }
            None => self.p.ops.push(Op::Blob { from, to }),
        }
    }

    fn bind(&mut self, l: L) {
        self.push(Op::Bind(l));
    }

    fn ext_slot(&self, k: u16) -> u16 {
        self.ext + k
    }

    fn ld(&mut self, dst: V, w: W, m: M) {
        self.push(Op::Ld { dst, w, m });
    }

    fn st(&mut self, w: W, m: M, src: Src) {
        self.push(Op::St { w, m, src });
    }

    fn br(&mut self, cc: Cc, a: V, b: Src, to: L) {
        self.push(Op::Br { cc, a, b, to });
    }

    // ---- constants and locations ----------------------------------------------------------------------------------

    fn kbits_of(&self, r: Ref) -> u64 {
        kbits(self.ir.kval(r))
    }

    /// The general register of an operand (a constant is materialised into `scratch`).
    fn reg(&mut self, loc: Loc, scratch: V) -> V {
        match loc {
            Loc::G(n) => n,
            Loc::Const(r) => {
                let b = self.kbits_of(r);
                self.push(Op::Mov(scratch, b));
                scratch
            }
            l => panic!("operand location {l:?} is not a general register"),
        }
    }

    /// An integer operand as a `Src` (a constant that does not fit 32 bits is materialised into `scratch`).
    fn src(&mut self, loc: Loc, scratch: V) -> Src {
        match loc {
            Loc::G(n) => Src::V(n),
            Loc::Const(r) => {
                let b = self.kbits_of(r) as i64;
                match fits(b) {
                    Some(i) => Src::Imm(i),
                    None => {
                        self.push(Op::Mov(scratch, b as u64));
                        Src::V(scratch)
                    }
                }
            }
            l => panic!("operand location {l:?} is not an integer operand"),
        }
    }

    fn xreg(loc: Loc) -> X {
        match loc {
            Loc::X(n) => n,
            l => panic!("operand location {l:?} is not a double register"),
        }
    }

    /// P2-3c: the pool cell of the double constant `b` (`[r15 + disp]`), or `None` (pool off or full).
    fn fpool_m(&mut self, b: u64) -> Option<M> {
        if self.env.fpool == 0 {
            return None;
        }
        // SAFETY: `env.fpool` is the address of the live per-state pool (`AsmEnv::fpool`); one assembly runs at a time.
        let pool = unsafe { &mut *(self.env.fpool as *mut super::FPool) };
        let k = pool.intern(if mutants::active("fpool_bits_off") {
            b ^ 1
        } else {
            b
        })?;
        Some(M {
            base: Base::Cnt,
            off: self.env.fpool_off + 8 * k as i32,
        })
    }

    /// Looks up a hoisted FP constant register while assembling a call-free peeled loop body.
    #[inline]
    fn loop_fconst(&self, b: u64) -> Option<X> {
        if !self.in_loop || self.loop_fconsts.is_empty() {
            return None;
        }
        self.loop_fconsts
            .iter()
            .find_map(|&(bits, xr)| (bits == b).then_some(xr))
    }

    /// Loads the double constant `b` into `X` register `dst`: `+0.0` via `xorps`, hoisted XMM reg in a loop, else pool load or `movabs; movq` through `V7`.
    fn ldf_const(&mut self, dst: X, b: u64) {
        if b == 0 {
            self.push(Op::FZero(dst));
            return;
        }
        if let Some(xr) = self.loop_fconst(b) {
            if xr != dst {
                self.push(Op::MovF(dst, xr));
            }
            return;
        }
        match self.fpool_m(b) {
            Some(m) => self.push(Op::LdF { dst, m }),
            None => {
                self.push(Op::Mov(7, b));
                self.push(Op::GtoF(dst, 7));
            }
        }
    }

    /// Double operand into register `dst` (constants through `V7`).
    fn load_x(&mut self, dst: X, loc: Loc) {
        match loc {
            Loc::X(n) => {
                if n != dst {
                    self.push(Op::MovF(dst, n));
                }
            }
            Loc::Const(r) => {
                let b = self.kbits_of(r);
                self.ldf_const(dst, b);
            }
            l => panic!("operand location {l:?} is not a double operand"),
        }
    }

    // ---- saved temporaries ------------------------------------------------------------------------------------------

    fn save_slot(&self, k: usize) -> u16 {
        self.ext_slot(2 + k as u16)
    }

    /// Saves `loc` (a register) into the next free temp slot.
    fn save(&mut self, loc: Loc) {
        let s = self.save_slot(self.saved.len());
        match loc {
            Loc::G(n) => self.st(W::B8, spill_m(s), Src::V(n)),
            Loc::X(n) => self.push(Op::StF {
                m: spill_m(s),
                src: n,
            }),
            _ => unreachable!(),
        }
        self.saved.push((loc, s));
    }

    /// Restores every saved temporary (registers are reloaded; the list is kept for a second path).
    fn restore_all(&mut self) {
        let v = self.saved.clone();
        for (loc, s) in v {
            match loc {
                Loc::G(n) => self.ld(n, W::B8, spill_m(s)),
                Loc::X(n) => self.push(Op::LdF {
                    dst: n,
                    m: spill_m(s),
                }),
                _ => unreachable!(),
            }
        }
    }

    // ---- exits ------------------------------------------------------------------------------------------------------

    /// Is guard `i` an entry check (3.3)? See [`EntryKind`].
    fn entry_kind(&self, i: usize) -> EntryKind {
        let ins = &self.ir.ins[i];
        // (section 114D: without head data no guard is an entry check)
        if ins.flags & F_GUARD == 0 || self.env.head == 0 {
            return EntryKind::No; // (F3: a non-guard's `aux` is not a snapshot index: `TNEW` keeps its array size there)
        }
        let s = &self.ir.snaps[aux_snap(ins.aux) as usize];
        let kind = match ins.op {
            TOp::Sload => aux_bits(ins.aux) & (1 | SLOAD_LAZY) == 1,
            TOp::Eqref => true,
            _ => false,
        };
        // (N2b: a snapshot after a `RETF` is not the state at the head, whatever its map)
        if !(kind && s.seg == 0 && s.map.1 == 0 && s.nframes == 0 && s.frame == 0 && s.top == 0)
            || self.env.head == 0
        {
            return EntryKind::No;
        }
        match self.ir.loop_at {
            None => EntryKind::FirstIter,
            Some(l) if i < (l - REF_BIAS) as usize => EntryKind::Yes,
            Some(_) => EntryKind::No,
        }
    }

    /// The label of the exit stub of guard `i`, with the `+exitstorm` check emitted at the current position.
    /// The exit label of guard `i` without the `+exitstorm` check and without a section-59 trampoline.
    fn plain_guard_label(&mut self, i: usize) -> Result<L, AsmError> {
        let snap = aux_snap(self.ir.ins[i].aux);
        Ok(match self.entry_kind(i) {
            EntryKind::No if self.ir.ins[i].op == TOp::Poll => self.poll_stub_label(snap)?,
            EntryKind::No => self.stub_label(snap, false)?,
            EntryKind::Yes => self.stub_label(snap, true)?,
            EntryKind::FirstIter => self.disp_label(snap)?,
        })
    }

    /// Section 59: the refund trampoline in front of exit label `l` of body guard `i` (or `l` itself outside a hoisted loop body).
    fn bh_wrap(&mut self, i: usize, l: L) -> L {
        if let Some(p) = self.bh {
            if i <= p.loop_idx {
                return l;
            }
            let extra = i32::from(i < p.budget_idx);
            if let Some(&t) = self.bh_tramp_ix.get(&(l, extra)) {
                return t;
            }
            let t = self.label();
            self.bh_tramp_ix.insert((l, extra), t);
            self.bh_tramps.push((t, l, extra));
            return t;
        }
        if let Some(p) = self.pc {
            if i <= p.loop_idx || i == p.poll_idx || i == p.budget_idx {
                return l;
            }
            if let Some(&t) = self.pc_tramp_ix.get(&l) {
                return t;
            }
            let t = self.label();
            self.pc_tramp_ix.insert(l, t);
            self.pc_tramps.push((t, l));
            return t;
        }
        l
    }

    fn guard_label(&mut self, i: usize) -> Result<L, AsmError> {
        let l = self.plain_guard_label(i)?;
        let l = self.bh_wrap(i, l);
        // F8: the guard right behind an allocation (`NE new, 0`) fails only when the allocation failed, i.e. when no object
        // exists; a spurious exit there would resume tier 1 *before* the instruction after the object was already
        // allocated (a leaked table that the interpreter never allocates: the byte count of a stopped collector drifts)
        // (section 114D: only asked with `+exitstorm`)
        let alloc_guard = self.env.exitstorm.is_some()
            && {
                let g = &self.ir.ins[i];
                g.op == TOp::Ne
                    && TraceIr::is_ins(g.a)
                    && (matches!(self.ir.at(g.a).op, TOp::Tnew | TOp::Snew | TOp::Concat)
                    // Y2: `TSET` (`table.insert` / `t[#t + 1] = v` as `TLEN` + `TSET`) likewise: the helper returns 0 only when it stored nothing
                    // (memory limit); a spurious exit behind a successful store resumes at the `CALL` and stores the element a second time
                    // (found by `tr_oracle::oracle_exits`: `bench/programs/table_array` with `+exitstorm=7 +randra=5`, `#u` 377 instead of 375)
                    || self.ir.at(g.a).op == TOp::Tset
                    // P1: the presizing `NEWREF` has inserted the key and sized the part when its guard runs: a spurious exit would hand the
                    // interpreter the presized part (it fails for real only when the helper did nothing)
                    || (self.ir.at(g.a).op == TOp::Newref && nrplan::presize_of(self.ir.at(g.a).aux).is_some())
                    // BUNDLE-GM: the `gmatch` helper has advanced the iterator's position when its guards run: a spurious exit would
                    // make the interpreter's call skip a match (mutant `gm_storm_guard`: the storm fails them too)
                    || (self.ir.at(g.a).op == TOp::Lib && self.ir.at(g.a).aux & 0xFF == lib::GMATCH && !mutants::active("gm_storm_guard"))
                    // C43: `math.random` likewise: the guard behind the `RANDOM` helper runs after the generator state advanced, its exit
                    // re-executes the `CALL` and draws again (mutant `rand_storm_guard`; test-only machinery: a real failure of this guard
                    // means the helper changed nothing)
                    || (self.ir.at(g.a).op == TOp::Lib && matches!(self.ir.at(g.a).aux & 0xFF, lib::RANDOM | lib::RANDF) && !mutants::active("rand_storm_guard")))
            };
        if let (Some(n), false) = (self.env.exitstorm, alloc_guard) {
            // counter in an extension slot: `if --ctr <= 0 { ctr = n; exit }`; V7 only
            let m = spill_m(self.ext_slot(1));
            self.ld(7, W::B8, m);
            self.push(Op::Sub(7, Src::Imm(1)));
            self.st(W::B8, m, Src::V(7));
            let ok = self.label();
            self.br(Cc::Gt, 7, Src::Imm(0), ok);
            self.push(Op::Mov(7, u64::from(n)));
            self.st(W::B8, m, Src::V(7));
            self.push(Op::Jmp(l));
            self.bind(ok);
        }
        Ok(l)
    }

    fn disp_label(&mut self, snap: u32) -> Result<L, AsmError> {
        if let Some(l) = self.disp_ix.get(snap, 0) {
            return Ok(l);
        }
        let entry = self.stub_label(snap, true)?;
        let plain = self.stub_label(snap, false)?;
        let label = self.p.label();
        self.disp_ix.insert(snap, 0, label);
        self.disps.push(Disp {
            label,
            entry,
            plain,
        });
        Ok(label)
    }

    fn stub_label(&mut self, snap: u32, entry: bool) -> Result<L, AsmError> {
        if (snap as usize) >= self.snaps.len() && !self.fbody {
            return incons(format!("snapshot {snap} has no exit"));
        }
        if let Some(l) = self.stub_ix.get(snap, u8::from(entry)) {
            return Ok(l);
        }
        let label = self.p.label();
        self.stub_ix.insert(snap, u8::from(entry), label);
        self.stubs.push(Stub {
            snap,
            entry,
            poll: false,
            shape: false,
            label,
        });
        Ok(label)
    }

    /// P-L: the label of the poll-exit stub of `snap`: a generic stub whose exit number carries `exit::EXIT_POLL`. The
    /// handler restores the snapshot, does not count the exit, clears the poll word and hands control to the
    /// interpreter at the snapshot's pc (the snapshot is a head: it lands at a pre-count label).
    /// The poll itself (P-L): `Mov V7, &TRACE_POLL; BrM Ne B1 [V7] 0 -> x` (x: the poll-exit stub).
    fn poll_ops(&mut self, x: L) {
        if let Some(off) = self.env.poll_off {
            // P2-3b: the poll word is addressed from `r15`
            let off = if mutants::active("poll_r15_disp_off") {
                off + 1
            } else {
                off
            };
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: M {
                    base: Base::Cnt,
                    off,
                },
                imm: 0,
                to: x,
            });
            self.poll_back_label(x);
            return;
        }
        self.push(Op::Mov(7, self.env.interrupt));
        self.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: rm(7, 0),
            imm: 0,
            to: x,
        });
        self.poll_back_label(x);
    }

    /// Section 122B.1 (`pollgc`): a poll branches to the poll stub `x`: a label is bound right behind the branch and recorded with the stub's
    /// snapshot (where the handler of a poll that only had a deferred collector step to take resumes the trace). Section 124B.2: 122B took the
    /// address from the encoded branch instead, after a bound label had seemed to change stream_closures' output; the bound label gives
    /// identical code and output everywhere now (sanity set, trace suite, jit-diff), so the encoded-reference search is gone.
    fn poll_back_label(&mut self, x: L) {
        if !self.env.pollgc {
            return;
        }
        let Some(snap) = self
            .stubs
            .iter()
            .find(|s| s.poll && s.label == x)
            .map(|s| s.snap)
        else {
            return;
        };
        let back = self.label();
        self.bind(back);
        self.poll_back.push((snap, back));
    }

    fn poll_stub_label(&mut self, snap: u32) -> Result<L, AsmError> {
        if (snap as usize) >= self.snaps.len() && !self.fbody {
            return incons(format!("snapshot {snap} has no exit"));
        }
        if self.ir.snaps[snap as usize].land != Land::Pre {
            // (never the case for a real trace: the snapshot of a poll is a loop head. The mutant `land_pre_mid_swap` makes
            // it so; the ordinary stub then lands where the snapshot says, as before P-L, and the mutant stays visible)
            return self.stub_label(snap, false);
        }
        if let Some(l) = self.stub_ix.get(snap, 2) {
            return Ok(l);
        }
        let label = self.p.label();
        self.stub_ix.insert(snap, 2, label);
        self.stubs.push(Stub {
            snap,
            entry: false,
            poll: true,
            shape: false,
            label,
        });
        Ok(label)
    }

    /// S4: the label of the shape-miss stub of `snap`: a generic stub whose exit number carries `exit::EXIT_SHAPE` (the cold path of an `HSHAPE`
    /// has stored the node vector and its size in the exit area).
    fn shape_stub_label(&mut self, snap: u32) -> Result<L, AsmError> {
        if (snap as usize) >= self.snaps.len() && !self.fbody {
            return incons(format!("snapshot {snap} has no exit"));
        }
        if let Some(l) = self.stub_ix.get(snap, 3) {
            return Ok(l);
        }
        let label = self.p.label();
        self.stub_ix.insert(snap, 3, label);
        self.stubs.push(Stub {
            snap,
            entry: false,
            poll: false,
            shape: true,
            label,
        });
        Ok(label)
    }

    // ---- value stores (writeback, array, upvalue) ---------------------------------------------------------------------

    /// Stores the payload of value `r` located at `loc` to `m` (base register must not be `V7` when the value needs a
    /// 64-bit constant: two 32-bit halves are stored then).
    fn store_payload(&mut self, m: M, loc: Loc) {
        match loc {
            Loc::G(n) => self.st(W::B8, m, Src::V(n)),
            Loc::X(n) => self.push(Op::StF { m, src: n }),
            Loc::Const(c) => {
                let b = self.kbits_of(c);
                self.store_const(m, b);
            }
            Loc::Spill(s) => {
                self.ld(7, W::B8, spill_m(s));
                self.st(W::B8, m, Src::V(7));
            }
            Loc::None => {
                // nil / false / true: payload 0 (a value with no location, see `exit::build_exits`)
                self.st(W::B8, m, Src::Imm(0));
            }
        }
    }

    fn store_const(&mut self, m: M, b: u64) {
        match fits(b as i64) {
            Some(i) => self.st(W::B8, m, Src::Imm(i)),
            None => {
                self.st(W::B4, m, Src::Imm(b as u32 as i32));
                let m2 = M {
                    base: m.base,
                    off: m.off + 4,
                };
                self.st(W::B4, m2, Src::Imm((b >> 32) as u32 as i32));
            }
        }
    }

    /// Writes slot `slot` of the frame: tag word and payload (the writeback, same shape as an exit).
    fn store_slot(&mut self, slot: u16, r: Ref, loc: Loc) -> Result<(), AsmError> {
        let t = self.ir.ty_of(r);
        let tag = match (TraceIr::is_const(r), self.ir.kval_opt(r)) {
            (true, Some(KVal::Ptr(_, PtrKind::LClosure))) => ctb(LUA_VLCL),
            (true, Some(KVal::Ptr(_, PtrKind::Builtin))) => LUA_VLCF,
            _ => match tag_of(t) {
                Some(g) => g,
                None => return unsup(format!("writeback of a value of type {t:?}")),
            },
        };
        if !exit::tag_redundant(&self.wb_ents, slot, tag) {
            self.st(W::B8, fm(slot, 0), Src::Imm(i32::from(tag)));
        }
        match loc {
            Loc::Const(c) => {
                let b = self.kbits_of(c);
                self.store_const(fm(slot, 8), b);
            }
            Loc::None => self.st(W::B8, fm(slot, 8), Src::Imm(0)),
            l => self.store_payload(fm(slot, 8), l),
        }
        Ok(())
    }

    // ---- moves -------------------------------------------------------------------------------------------------------

    /// [`Cx::emit_move`] whose spill sources are spill slots of the exit area as they are (the parent's exit map of a carry entry), not homes.
    fn emit_move_raw(&mut self, m: Move) {
        match (m.dst, m.src) {
            (Loc::G(d), Loc::Spill(s)) => self.ld(d, W::B8, spill_m(s)),
            (Loc::X(d), Loc::Spill(s)) => self.push(Op::LdF {
                dst: d,
                m: spill_m(s),
            }),
            (Loc::Spill(d), Loc::Spill(s)) => {
                self.ld(7, W::B8, spill_m(s));
                self.st(W::B8, spill_m(d), Src::V(7));
            }
            _ => self.emit_move(m),
        }
    }

    fn emit_move(&mut self, m: Move) {
        match (m.dst, m.src) {
            (Loc::G(d), Loc::G(s)) => self.push(Op::MovR(d, s)),
            (Loc::G(d), Loc::Spill(s)) => {
                let m = self.smem(s);
                self.ld(d, W::B8, m)
            }
            (Loc::G(d), Loc::Const(c)) => {
                let b = self.kbits_of(c);
                self.push(Op::Mov(d, b));
            }
            (Loc::X(d), Loc::X(s)) => self.push(Op::MovF(d, s)),
            // cycle breaking through V7 (ra::sequentialise)
            (Loc::G(d), Loc::X(s)) => self.push(Op::FtoG(d, s)),
            (Loc::X(d), Loc::G(s)) => self.push(Op::GtoF(d, s)),
            (Loc::X(d), Loc::Spill(s)) => {
                let m = self.smem(s);
                self.push(Op::LdF { dst: d, m })
            }
            (Loc::X(d), Loc::Const(c)) => {
                let b = self.kbits_of(c);
                self.ldf_const(d, b);
            }
            (Loc::Spill(d), Loc::G(s)) => self.st(W::B8, spill_m(d), Src::V(s)),
            (Loc::Spill(d), Loc::X(s)) => self.push(Op::StF {
                m: spill_m(d),
                src: s,
            }),
            (Loc::Spill(d), Loc::Spill(s)) => {
                let m = self.smem(s);
                self.ld(7, W::B8, m);
                self.st(W::B8, spill_m(d), Src::V(7));
            }
            (Loc::Spill(d), Loc::Const(c)) => {
                let b = self.kbits_of(c);
                self.push(Op::Mov(7, b));
                self.st(W::B8, spill_m(d), Src::V(7));
            }
            (d, s) => panic!("illegal move {d:?} <- {s:?}"),
        }
    }
}

/// `TraceIr::kval` that does not panic.
trait KvalOpt {
    fn kval_opt(&self, r: Ref) -> Option<KVal>;
}

impl KvalOpt for TraceIr {
    fn kval_opt(&self, r: Ref) -> Option<KVal> {
        (TraceIr::is_const(r) && usize::from(r) <= self.k.len()).then(|| self.k[usize::from(r) - 1])
    }
}

// ---- the assembler ------------------------------------------------------------------------------------------------

/// Code placement (Q2; docs/JIT_TRACE_REF.md "Q2 decisions"): the same trace ran 1.8 G or 2.55 G cycles depending only
/// on where it landed in the code arena. Measured on x86-64: a loop head ON a 64-byte line start is +19% (geomean over
/// the 16 micro programs), any other 16-byte multiple is the fast case, so plain 32/64-byte alignment of the head is the
/// wrong fix. Trace blocks are placed [`LINE`]-aligned (`cache::install`) and the head is put [`HEAD_OFFSET`] bytes into
/// a line, which makes the position of every trace loop relative to the lines independent of where the block lands.
pub const LINE: u8 = 64;
/// Offset of the loop head inside a [`LINE`] (see there).
///
/// P-L: 16 -> 24. The single poll (3 instructions, 19 bytes instead of 30) moved the loop body 11 bytes towards the head
/// and `oop_methods` fell from 225 to 293 Mcyc (+30%; the same body, only its offset in the line changed). A sweep
/// of the head offset over 0..56 (`docs/bench-pl-headoffset.txt`) shows fast and slow zones that differ by up to 1.7x on
/// the micro loops (`int_sum` 985 vs 1650, `inline_leaf` 542 vs 867); 24 is in the fast zone of all six programs measured,
/// 16 only in five. Not every program is helped: `oop_override` (+13%, 52 K -> 831 K branch mispredictions in the same
/// instructions) is slow at every head offset with the short poll and fast with 4 or more bytes after the poll; those
/// 4 bytes (a nop or a 32-bit displacement) cost `inline_2` / `inline_leaf` 5-10%, so the layout stays as it is.
///
/// P2 fix: 24 -> 48. With the loop-top diet (`budsub` + `pollr15`: 10-12 instructions, 56 bytes for `lib/tonumber_num`) the
/// body is 9 bytes shorter again and 16 / 24 became the slow zone of that loop (259 Mcyc against 194 at 0, 205 at 32, 215 at
/// 48; the old code at the old offset: 230). Slow zones measured with the r15-addressed poll (`pollr15=1`): `field_global` at
/// 0 / 8 (+25 %), `type_entry` at 32 (+20 %), `sink_vec` at 8 / 40 (+24 %); with the `movabs` poll (the process default,
/// `POLLR15_PROCESS` = 0) `inline_leaf` at 32 / 40. 48 has none of them (docs/PERF.md "P2 loop-top placement fix").
pub const HEAD_OFFSET: u8 = 48;

/// Section 103.2: the 64-byte lines a loop body of `len` bytes whose head is `off` bytes into a line touches.
pub fn head_lines(off: usize, len: usize) -> usize {
    (off + len.max(1) - 1) / usize::from(LINE) + 1
}

/// Section 107 (`headadapt`): the alternative head offsets tried in this order (56 is where `sel_loop`, `getmt`, `inline_2` and `sink_vec` are fast, 24 where
/// `m_sqrt` and most counted loops are; section 100.4 / 107).
pub const ADAPT_CANDS: [u8; 6] = [56, 24, 40, 8, 16, 32];

/// Section 107 (`headadapt`): the alternative head offsets (at most `n`, a multiple of 8, not 0, not `cur`, at least 8 away from it and from each other)
/// for a loop body of `len` bytes whose head is `cur` bytes into its line: the first of [`ADAPT_CANDS`] that does not span more lines than `cur` does.
pub fn adapt_offsets(cur: u8, len: usize, n: usize) -> Vec<u8> {
    let now = head_lines(usize::from(cur), len);
    let mut v: Vec<u8> = Vec::new();
    for &c in &ADAPT_CANDS {
        if v.len() >= n {
            break;
        }
        if c.abs_diff(cur) >= 8
            && head_lines(usize::from(c), len) <= now
            && v.iter().all(|&o| o.abs_diff(c) >= 8)
        {
            v.push(c);
        }
    }
    v
}

/// Section 107 (`headadapt`): the variants [`add_head_variants`] built: the label of the selector's jump target (bound at the head of the first variant, the
/// loop's own) and the labels of the heads of the copies, one per offset of `offs`.
#[derive(Clone, Debug)]
pub struct HeadVariants {
    /// The label the selector `jmp` (one per entry of the loop, in front of the head padding) jumps to; bound at the original head.
    pub sel: L,
    /// The heads of the copies.
    pub heads: Vec<L>,
    /// Their offsets inside their 64-byte lines.
    pub offs: Vec<u8>,
}

/// Section 107 (`headadapt`): adds copies of the loop body of `p`, placed behind the program (after the exit stubs), each with its head `offs[k]` bytes into a
/// 64-byte line, and a selector (`Op::Sel`: a `jmp` in the bytes of the original head padding, nothing moves) in front of it: every way into the loop goes through that one `jmp`, whose target
/// (`HeadVariants::sel` = the original head) the run time patches to the head of the variant that measured fastest. The copies share the exit stubs and
/// everything outside the loop (their branches name the same labels); a copy that falls out of its back-edge (the counted loop) jumps to the label behind
/// the original back-edge.
///
/// `head` is [`Asm::head_pad`] (the index of the `Pad` op, the label behind the back-edge, counted), `protected` the labels the code outside the loop is entered
/// at. `None` (nothing changed) when the shape is not the one expected: no `Align` + `Pad` in front of the head, a label bound inside the loop that anything
/// outside of it names (a second entry into the body), or one of `protected` bound inside.
pub fn add_head_variants(
    p: &mut Program,
    head: (usize, L, bool),
    loop_l: L,
    protected: &[L],
    offs: &[u8],
) -> Option<HeadVariants> {
    let (ix, end_l, counted) = head;
    if offs.is_empty() || ix == 0 {
        return None;
    }
    if !matches!(
        (p.ops.get(ix - 1), p.ops.get(ix), p.ops.get(ix + 1)),
        (Some(Op::Align(LINE)), Some(Op::Pad(_)), Some(&Op::Bind(l))) if l == loop_l
    ) {
        return None;
    }
    let h = ix + 1;
    let e = h + p.ops[h..]
        .iter()
        .position(|o| matches!(o, Op::Bind(l) if *l == end_l))?;
    // the labels bound inside the loop (the head itself included) must not be named from outside, except the head (a jump to it from outside runs the
    // original variant: correct, only not selected)
    let mut inside = std::collections::HashSet::new();
    for o in &p.ops[h..e] {
        if let Op::Bind(l) = o {
            inside.insert(*l);
        }
    }
    if protected.iter().any(|l| inside.contains(l)) {
        return None;
    }
    for (k, o) in p.ops.iter().enumerate() {
        if k >= h && k < e {
            continue;
        }
        let mut o = *o;
        if let Some(l) = o.target_mut() {
            if *l != loop_l && inside.contains(l) {
                return None;
            }
        }
    }
    // the copies
    // (a counted loop falls out of its back-edge; the others end with the `jmp` to the head)
    if !counted && !matches!(p.ops[e - 1], Op::Jmp(l) if l == loop_l) {
        return None;
    }
    let mut heads = Vec::with_capacity(offs.len());
    let mut tail: Vec<Op> = Vec::new();
    for &off in offs {
        let mut map = std::collections::HashMap::new();
        for &l in &inside {
            let n = p.label();
            map.insert(l, n);
        }
        tail.push(Op::Align(LINE));
        tail.push(Op::Pad(off));
        for o in &p.ops[h..e] {
            let mut o = *o;
            if let Op::Bind(l) = &mut o {
                *l = map[l];
            } else if let Some(l) = o.target_mut() {
                if let Some(&n) = map.get(l) {
                    *l = n;
                }
            }
            tail.push(o);
        }
        heads.push(map[&loop_l]);
        if counted {
            tail.push(Op::Jmp(end_l));
        }
    }
    p.ops.extend(tail);
    let sel = p.label();
    p.ops.insert(h + 1, Op::Bind(sel));
    p.ops.insert(ix - 1, Op::Sel(sel));
    Some(HeadVariants {
        sel,
        heads,
        offs: offs.to_vec(),
    })
}

/// Assembles `ir`. `al` is the allocation (`ra::allocate(ir, end_uses)`; `end_uses` = the refs of `writeback` in
/// order for the rolled layout, empty for the peeled one), `snaps` the resolved exits (`exit::build_exits`) and
/// `writeback` the slots the rolled iteration writes back (`Recorded::writeback`; ignored for the peeled layout).
/// E6 (`dlink`, docs/JIT_TRACE.md section 36.3): what a side trace's link entry does before it joins the plain entry behind its budget load: the parent
/// exit's slot stores (the ops of its inline stub, with the parent's registers, which hold the exit map when the parent's guard branches here) and the
/// exit's refund, added to the budget register (the stub would have stored `vb + refund` into the word, which the plain entry loads).
#[derive(Clone, Debug, Default)]
pub struct DlinkIn {
    pub ops: Vec<Op>,
    pub refund: i32,
    /// Section 50 (`slink`): a carry link entry: `ops` store what the side trace does not carry, and the entry joins the carry entry (`Asm::entry_c`)
    /// instead of the plain entry behind its budget load.
    pub carry: bool,
    /// Section 50 (`slink`): the exit counter of the parent's exit and the stub's increment (2 for a double-counting frame-cell stub): a link of a trace that is
    /// not lazy-aware keeps counting its exits, because the ineffective-trace rule reads the body exits of the root (`cache::side_ratio_applies`).
    pub count: Option<(u64, i32)>,
    /// For a non-lazy pre-roll exit, the parent generic-stub address (`patch_at + 5`)
    /// to divert every `INEFF_EXITS`-th exit to `pre_exit_check` identically to `inline_stub`.
    pub pre_divert: Option<u64>,
}

pub fn assemble(
    ir: &TraceIr,
    al: &Allocation,
    snaps: &[ExitSnap],
    writeback: &[SnapEntry],
    env: &AsmEnv,
) -> Result<Asm, AsmError> {
    assemble_dl(ir, al, snaps, writeback, env, None)
}

/// [`assemble_dl`] on the exit container of the pipeline (section 111B-P, `lazyexit`: descriptions that no eager stub reads stay unbuilt).
pub fn assemble_snaps(
    ir: &TraceIr,
    al: &Allocation,
    snaps: &Snaps,
    writeback: &[SnapEntry],
    env: &AsmEnv,
    dl: Option<&DlinkIn>,
) -> Result<Asm, AsmError> {
    assemble_dl_in(ir, al, snaps, writeback, env, dl, None, None, None)
}

/// [`assemble`] with the link entry of a side trace (E6, `dl`: `Some` only for a side trace without room checks whose budget is in `ra::BUDGET_GPR`).
pub fn assemble_dl(
    ir: &TraceIr,
    al: &Allocation,
    snaps: &[ExitSnap],
    writeback: &[SnapEntry],
    env: &AsmEnv,
    dl: Option<&DlinkIn>,
) -> Result<Asm, AsmError> {
    let snaps = Snaps::from(snaps.to_vec());
    assemble_dl_in(ir, al, &snaps, writeback, env, dl, None, None, None)
}

/// [`assemble_dl`]; section 91: with `fb`, the body is the fused pass's (its micro-ops and assembler state, `al` its allocation) instead of the
/// per-instruction walk; the entries, writeback, link / native tails and stubs are laid out around it as for any trace.
/// `RUSTYNAIL_JIT_ASMMAP=1` (read once): label every IR instruction's code (see [`Asm::irmap`]).
pub fn asmmap_on() -> bool {
    static K: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *K.get_or_init(|| std::env::var("RUSTYNAIL_JIT_ASMMAP").as_deref() == Ok("1"))
}

/// R1 (`regcarry`): may the link of a side trace hand its values to the root's third entry in registers?
/// Free function so `fuse::run` can bail out before running `facts::build` or allocating `Cx`.
pub(crate) fn carry_plan_of(
    ir: &TraceIr,
    env: &AsmEnv,
    sd: SideEnv,
    writeback: &[SnapEntry],
) -> Option<std::sync::Arc<exit::CarryInfo>> {
    if env.carry_sig == 0
        || env.carry_head == 0
        || sd.link2_cell == 0
        || env.lazy
        || !env.guarddiet
        || env.side.is_none()
        || !ir.segs.is_empty()
    {
        return None;
    }
    let info = exit::carry_info(env.carry_sig)?;
    if env.budget_reg != Some(info.budget_reg) {
        return None;
    }
    if !exit::link_proof(ir, writeback, &env.entry_tags, &exit::e2_req(sd.link2_sig)) {
        return None;
    }
    let (need_e, need_d) = info.room;
    if !(env.room_have.0 >= need_e && env.room_have.1 >= need_d) {
        return None;
    }
    for d in &info.dsts {
        if let Some(e) = writeback.iter().find(|e| e.slot == d.slot) {
            let t = ir.ty_of(e.r);
            let ok = match d.ty {
                Ty::Nil | Ty::False | Ty::True => true,
                _ => {
                    tag_of(t).is_some()
                        && tag_of(t) == tag_of(d.ty)
                        && (t == Ty::Num) == (d.ty == Ty::Num)
                }
            };
            if !ok {
                return None;
            }
        }
    }
    Some(info)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble_dl_in(
    ir: &TraceIr,
    al: &Allocation,
    snaps: &Snaps,
    writeback: &[SnapEntry],
    env: &AsmEnv,
    dl: Option<&DlinkIn>,
    fb: Option<FusedBody>,
    pure_rec: Option<&super::pure_rec::PureRecPlan>,
    outer_simd: Option<&super::outer_simd::OuterSimdPlan>,
) -> Result<Asm, AsmError> {
    if al.ins.len() != ir.ins.len() || snaps.len() != ir.snaps.len() {
        return incons("allocation / exits do not match the IR");
    }
    if usize::from(al.nspill) + usize::from(EXT_SLOTS) > usize::from(ITER_SLOT)
        || usize::from(SCRATCH_SPILL) >= NSPILL
    {
        return Err(AsmError::Spill);
    }
    if let Some(r) = env.budget_reg {
        // V0..V4 are scratch of the entry / exit code, V6 of variable shifts, V7 of everything, V8 (`rdx`) of `SDivRem`
        if !exit::vb_valid(Loc::G(r)) || r != super::ra::BUDGET_GPR {
            return incons("the budget register must be ra::BUDGET_GPR");
        }
        if al.uses_gpr(r) {
            return incons("the allocation uses the budget register");
        }
    }
    let rolled = ir.loop_at.is_none();
    let mut pt = super::phase::p0();
    if env.side.is_some() && !rolled {
        return incons("a side trace is a rolled iteration");
    }
    if rolled && al.end_locs.len() != writeback.len() {
        return incons("end_locs do not match the writeback list");
    }
    if !rolled && al.backedge_after != ir.ins.len() {
        return unsup("back-edge moves before the last instruction");
    }
    let mut cx = Cx::from_pool(
        &ASM_POOL,
        ir,
        al,
        snaps,
        env,
        8 * ir.ins.len() + 3 * ir.snaps.len() + 64,
    );
    cx.enc = None;
    cx.pre_snaps = Cow::Owned(exit::pre_roll_snaps(ir));
    cx.chain_snaps = Cow::Owned(
        if env.chain && env.side.is_some() && !mutants::active("chain_stub_never") {
            exit::guard_kinds(ir).iter().map(|g| g & 1 != 0).collect()
        } else {
            Vec::new()
        },
    );
    cx.sites = Cow::Owned(exit::site_classes(ir));
    cx.wb_ents = if env.push_tags && ir.rec_call.is_some() {
        exit::wb_ents_push(ir)
    } else {
        exit::wb_ents_ex(
            ir,
            (env.guarddiet && env.side.is_some()).then_some(&env.entry_tags),
        )
    };
    if fb.is_none() {
        cx.shape_dropped = shape_dropped(ir, env.shape_min);
    }
    cx.first_flag = rolled
        && env.head != 0
        && (0..ir.ins.len()).any(|i| cx.entry_kind(i) == EntryKind::FirstIter);
    // section 91: the fused body's state first (its labels are numbered from 0, everything allocated below follows them)
    let fused_body = match fb {
        Some(mut fb) => {
            if !rolled {
                return incons("fused body of a looped trace");
            }
            let ops = std::mem::take(&mut fb.st.p.ops);
            let keep = std::mem::take(&mut cx.p.ops);
            cx.put_state(fb.st);
            cx.p.ops = keep;
            // (section 113D, `be2`: the body is a blob; the positions are positions in its chunk order)
            let blob_len = cx.p.blob.as_ref().map(|b| b.end());
            // (`be2` bit 1: no micro-op list for the rest either. Section 114D: roots too (`fusecov` bit 2: the head padding of a rolled root
            // stands in the first forward piece, in front of the body, where the encoder's positions are final))
            if fb.direct && blob_len.is_some() {
                cx.enc = Some(Box::new(crate::benc::BodyEnc::forward(
                    64 * ir.snaps.len() + 1024,
                )));
            }
            Some((ops, fb.at, blob_len))
        }
        None => {
            // Section 113D (`be2` bit 2): the forward walk of a trace the fused pass did not take encodes at once too (`r14` as `V10` needs
            // the pass over the micro-op list that reloads it at the exits)
            if env.be2 & 4 != 0 && !al.uses_gpr(10) {
                cx.enc = Some(Box::new(crate::benc::BodyEnc::forward(
                    48 * ir.ins.len() + 64 * ir.snaps.len() + 1024,
                )));
            }
            None
        }
    };
    pt = super::phase::p1(21, pt);
    let entry = cx.label();
    let loop_l = cx.label();
    let entry_fail = cx.label();
    cx.bind(entry);
    cx.seg_oracle_entry();
    cx.entry_checks(entry_fail)?;
    if let Some(plan) = pure_rec {
        let fallback = cx.label();
        let iter_slot_m = env.count_iterations.then(|| spill_m(ITER_SLOT));
        let lcf_tag = tag_of(Ty::Lcf).expect("closure tag");
        let mut ops = Vec::new();
        super::pure_rec::emit_wrapper_and_body(
            plan,
            &mut || cx.label(),
            &mut ops,
            fallback,
            env.budget_reg,
            env.poll_off,
            env.interrupt,
            iter_slot_m,
            lcf_tag,
            env.exact_count,
        );
        for op in ops {
            match op {
                Op::Bind(l) => cx.bind(l),
                o => cx.push(o),
            }
        }
    }
    if let Some(plan) = outer_simd {
        let iter_slot_m = env.count_iterations.then(|| spill_m(ITER_SLOT));
        let mut ops = Vec::new();
        super::outer_simd::emit(
            plan,
            &mut || cx.label(),
            &mut ops,
            env.budget_reg,
            env.poll_off,
            env.interrupt,
            iter_slot_m,
            env.exact_count,
        );
        for op in ops {
            match op {
                Op::Bind(l) => cx.bind(l),
                o => cx.push(o),
            }
        }
    }
    // E6 (`dlink`): the link entry joins here, behind the budget load (it adds the refund to the register instead of the word store / reload)
    let dl_carry = dl.filter(|d| {
        d.carry
            && env.side.is_some()
            && env.budget_reg == Some(super::ra::BUDGET_GPR)
            && !env.prelude
            && !env.lazy
    });
    let dl = dl.filter(|d| {
        !d.carry
            && !env.side_region
            && env.side.is_some()
            && (env.no_room_checks || (!env.lazy && ir.entry_top == 0))
            && env.budget_reg == Some(super::ra::BUDGET_GPR)
            && ir.carry_in.is_empty()
            && ir.carry_store.is_empty()
            && !env.prelude
    });
    let dl_after = dl.map(|_| {
        let l = cx.label();
        cx.bind(l);
        l
    });
    let rec_fail = cx.label();
    // Section 83.1 (`lzinner`): also a root of a lazy-aware family at a continuation head that ends in neither (a loop trace, peeled or not): the
    // native returns into its head take the inner entry and the region goes on (exits complete the chain from wherever it stands)
    let inner = (env.side.is_none()
        && env.head != 0
        && ((rolled && (ir.rec_call.is_some() || ir.rec_ret.is_some()))
            || (env.lz_inner && env.lazy && ir.rec_call.is_none() && ir.rec_ret.is_none())))
    .then(|| cx.label());
    if let Some(inner) = inner {
        let past = cx.label();
        cx.push(Op::Jmp(past));
        cx.bind(inner);
        // P-M4: an inner entry books no entry (no `entry_ok` count, no `pending_before`), so it must not be taken for one by the
        // entry-check stubs: the first-iteration word is stale here (a continuation trace leaves it at 1 when it pushes
        // through the dispatch cell, and the exit area is shared by every trace), and a failing entry check would then undo an
        // `entry_ok` that was never counted (wrap to 2^32-1) and add the stale `pending_before` to `entry_fail`.
        if cx.first_flag && !mutants::active("rec_inner_first_stale") {
            let m = spill_m(cx.ext_slot(FIRST_SLOT_K));
            cx.st(W::B8, m, Src::Imm(0));
        }
        // The frame is a running Lua frame of this prototype entered by a native return or self-call: its own registers are
        // inside the stack (`ci.top <= stack_size`), and the frame it returns into has called before, so its `next` exists.
        // Only the room for the registers of an inlined or pushed callee is not implied.
        inner_room(&mut cx, ir, env, rec_fail);
        if !env.lazy && ir.entry_top != 0 && !mutants::active("recx_etop_unchecked") {
            cx.ld(
                1,
                W::B8,
                M {
                    base: Base::Thread,
                    off: thr::TOP as i32,
                },
            );
            cx.ld(
                0,
                W::B8,
                M {
                    base: Base::Ci,
                    off: ci::FUNC as i32,
                },
            );
            cx.push(Op::Sub(1, Src::V(0)));
            cx.br(Cc::Ne, 1, Src::Imm(i32::from(ir.entry_top)), rec_fail);
        }
        if ir.rec_call.is_none() && ir.rec_ret.is_none() && mutants::active("lzinner_root_store") {
            // (MUTANT, section 83.1: the inner entry of an `lzinner` trace starts a region: the frames below stay lazy when it exits)
            cx.push(Op::Lea(
                1,
                M {
                    base: Base::Ci,
                    off: 0,
                },
            ));
            cx.st(W::B8, Cx::lroot_m(), Src::V(1));
        }
        cx.bind(past);
    }
    // Section 201BJ (`nfroot`): the guard-free second inner entry of a native-frame root
    let i2plan = (env.nfroot & 1 != 0 && inner.is_some() && !env.prelude)
        .then(|| exit::lead_run_native(ir))
        .flatten();
    // A2: the guard-free second entry of a plain root (not a side trace, prelude, native-frame trace, lazy region or first-iteration entry)
    let e2plan = exit::lead_run(ir).filter(|_| {
        env.side.is_none()
            && !env.prelude
            && env.head != 0
            && !env.lazy
            && !cx.first_flag
            && inner.is_none()
            && outer_simd.is_none()
    });
    let e2_after = cx.label();
    // (the position the second entries join the main code at: `e2plan` and `i2plan` are never both set, `e2plan` needs no inner entry)
    let lplan = e2plan.clone().or_else(|| i2plan.clone());
    // R1 (half A): the carried loads of a side trace: the plain entry loads them from the stack (the parent's exit stub has stored them), the carry entry
    // moves them from the parent's registers; both continue at `start_l`
    let carried: Vec<(Ref, Loc, Vec<u16>)> = if ir.carry_in.is_empty() {
        Vec::new()
    } else {
        al.carry.clone()
    };
    for (r, reg, spills) in &carried {
        let slot = ir.at(*r).a;
        match reg {
            Loc::G(d) => cx.ld(*d, W::B8, fm(slot, 8)),
            Loc::X(d) => cx.push(Op::LdF {
                dst: *d,
                m: fm(slot, 8),
            }),
            _ => {}
        }
        for s in spills {
            cx.ld(7, W::B8, fm(slot, 8));
            cx.st(W::B8, spill_m(*s), Src::V(7));
        }
    }
    let start_l = cx.label();
    cx.bind(start_l);
    if rolled && env.side.is_none() {
        // Section 79.12 (`retpad`): a trace that ends in a native return never jumps back to its head: no loop-head placement (the padding is a
        // `jmp` over the nops that every entry executes)
        // Section 93.1 (`peep` bit 4): nor does one that ends in a native push through the dispatch cell (`rec_link_cell`: the callee's
        // function-entry head, never this trace's own loop label)
        let push_out = env.peep & 16 != 0
            && ir.rec_call.is_some()
            && ir.rec_ret.is_none()
            && env.rec_link_cell != 0
            && ir.loop_at.is_none();
        if !(env.ret_nopad && ir.rec_ret.is_some() && ir.rec_call.is_none()) && !push_out {
            cx.head_pad();
        }
        cx.bind(loop_l);
        cx.count_iteration();
    } else if rolled {
        cx.bind(loop_l); // a side trace has no loop; the label is never referenced
        cx.count_iteration(); // `+verify`: a side trace counts its executions like a loop counts iterations
    }
    let mut inplace = false;
    pt = super::phase::p1(22, pt);
    // N1c: the counted-loop tail (see `Cx::cloop_plan`)
    let cloop = cx.cloop_plan(lplan.as_ref().map(|p| p.0), fused_body.is_none());
    // section 102.3 (`cloop` bit 1): the back-edge moves were emitted in front of the counted tail
    if cloop.is_some() && !al.backedge_seq.is_empty() {
        inplace = true;
        CLOOP_MV.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    cx.bh = cx.bh_plan(
        cloop.as_ref().map(|&(g, c, _, _, _, _, _)| (g, c)),
        lplan.as_ref().map(|p| p.0),
    );
    if cx.bh.is_none() && cloop.is_none() && fused_body.is_none() {
        cx.pc = cx.pc_plan(lplan.as_ref().map(|p| p.0));
    }
    let mut cloop_done = false;
    let mut fcmp_tail_done = false;
    if let Some((ops, at, blob_len)) = &fused_body {
        // section 91: the fused body, with the native return's guards (in front of the first budget charge, or at the end with `rec_late`) and the
        // second entry's label spliced in where the walk below would emit them
        let n = ir.ins.len();
        if at.len() != n {
            return incons("fused body positions do not match the IR");
        }
        let mut k = 0usize;
        for i in 0..n {
            let rrg = matches!(
                (ir.rec_ret, ir.ins[i].op, env.rec_late),
                (Some(_), TOp::Budget, false)
            );
            let e2 = lplan.as_ref().is_some_and(|p| p.0 == i);
            // (MUTANT `fusecov_rrg_skip`: the native return's guards are left out of a fused body)
            let rrg = rrg && !mutants::active("fusecov_rrg_skip");
            if rrg || e2 {
                let pos = at[i] as usize;
                match blob_len {
                    Some(_) => cx.blob_piece(k as u32, pos as u32),
                    None => cx.p.ops.extend_from_slice(&ops[k..pos]),
                }
                k = pos;
            }
            if rrg {
                if let Some(rr) = ir.rec_ret {
                    cx.rec_ret_guards(i, rr)?;
                }
            }
            if e2 {
                cx.bind(e2_after);
            }
        }
        match blob_len {
            Some(n) => cx.blob_piece(k as u32, *n),
            None => cx.p.ops.extend_from_slice(&ops[k..]),
        }
        if let (Some(rr), true, false) = (
            ir.rec_ret,
            env.rec_late,
            mutants::active("fusecov_rrg_skip"),
        ) {
            let i = n - 1;
            if cx.al.ins[i].has_pre() {
                return incons("reloads in front of a native return's placeholder guard");
            }
            let at = if mutants::active("t4_late_start_snap") {
                ir.ins.iter().position(|x| x.op == TOp::Budget).unwrap_or(i)
            } else {
                i
            };
            cx.rec_ret_guards(at, rr)?;
        }
    }
    for i in 0..ir.ins.len() {
        if cloop_done || fused_body.is_some() {
            break;
        }
        if let Some((g, cnt, ref pre_moves, ref adds, ref undo, ref skip_moves, snap_clob)) = cloop
        {
            if i == g {
                cx.cloop_tail(g, cnt, pre_moves, adds, undo, skip_moves, snap_clob, loop_l)?;
                cloop_done = true;
                continue;
            }
        }
        if ir.rec_call.is_some() && i + 1 == ir.ins.len() {
            // P-M3: the placeholder exit of a native self-call (an always-failing guard) assembles to nothing; the push
            // follows the writeback
            if !(ir.ins[i].op == TOp::Eq && ir.ins[i].flags & F_GUARD != 0) {
                return incons("a native self-call does not end in its placeholder guard");
            }
            continue;
        }
        if ir.rec_ret.is_some() && i + 1 == ir.ins.len() {
            let Some(rr) = ir.rec_ret else { unreachable!() };
            if !(ir.ins[i].op == TOp::Eq && ir.ins[i].flags & F_GUARD != 0) {
                return incons("a native return does not end in its placeholder guard");
            }
            if env.rec_late {
                // T4 (`t4` bit 0): the guards of the native return fail through the placeholder's snapshot, the state in front of the `RETURN`
                // with the whole body done (tier 1 runs the `RETURN` alone); in front of the writeback, so the function slot still holds the
                // callee when they fail
                if cx.al.ins[i].has_pre() {
                    return incons("reloads in front of a native return's placeholder guard");
                }
                // (mutant: they fail through the start snapshot, as in front of the first charge: tier 1 runs the body a second time)
                let at = if mutants::active("t4_late_start_snap") {
                    ir.ins.iter().position(|x| x.op == TOp::Budget).unwrap_or(i)
                } else {
                    i
                };
                cx.rec_ret_guards(at, rr)?;
            }
            continue;
        }
        cx.side_room_block(i)?;
        if let (Some(rr), TOp::Budget, false) = (ir.rec_ret, ir.ins[i].op, env.rec_late) {
            // (the guards depend on the frame only, which nothing in the trace changes: they sit in front of the first charge
            // and fail to the state at the start of the trace, where every register is free)
            cx.rec_ret_guards(i, rr)?;
        }
        if lplan.as_ref().is_some_and(|p| p.0 == i) {
            cx.bind(e2_after);
        }
        if cx.try_fbin_spill_fused(i) {
            cx.post(i);
            cx.track_tags(i);
            continue;
        }
        cx.pre(i);
        if !rolled && i + 1 == ir.ins.len() && cx.last_add_in_place(i) {
            // (the last body instruction and the back-edge swap it feeds, emitted together: no back-edge moves remain)
            inplace = true;
        } else if !rolled
            && i + 1 == ir.ins.len()
            && al.backedge_seq.is_empty()
            && cloop.is_none()
            && ir.rec_call.is_none()
            && ir.rec_ret.is_none()
            && env.side.is_none()
            && ir.ins[i].op == TOp::Fcmp
            && !cx.al.ins[i].has_post()
            && cx.fcmp_tail(i, loop_l)?
        {
            fcmp_tail_done = true;
        } else if ir.ins[i].op == TOp::Tnew && env.tnew_fast & 8 != 0 {
            cx.ins_tnew_lean(i, loop_l)?;
        } else {
            cx.ins(i, loop_l)?;
        }
        cx.post(i);
        cx.track_tags(i);
    }
    if lplan.as_ref().is_some_and(|p| p.0 == ir.ins.len()) {
        cx.bind(e2_after);
    }
    cx.in_loop = false;
    pt = super::phase::p1(23, pt);
    if rolled {
        if !mutants::active("rolled_no_writeback") && !cx.rec_ret_fused() {
            // R1: the entries a carrying link hands over in registers are stored on the plain path of the link (`emit_link`)
            let rplan = match env.side {
                Some(sd) if sd.link_cell != 0 => cx.carry_plan(sd, writeback),
                _ => None,
            };
            for (k, e) in writeback.iter().enumerate() {
                if rplan
                    .as_ref()
                    .is_some_and(|c| c.dsts.iter().any(|d| d.carried && d.slot == e.slot))
                {
                    continue;
                }
                cx.store_slot(e.slot, e.r, al.end_locs[k])?;
            }
        }
    } else if !inplace {
        for m in &al.backedge_seq {
            cx.emit_move(*m);
        }
    }
    if ir.rec_ret.is_some() {
        if ir.rec_call.is_some() || !rolled {
            return incons("a native return ends a rolled trace and not a native self-call");
        }
        cx.rec_ret_tail(ir.rec_ret.map_or(1, |r| r.n), writeback)?;
    } else if let Some(rc) = ir.rec_call {
        if (env.side.is_some() && env.rec_link_cell == 0) || !rolled {
            return incons("a native self-call ends a rolled trace");
        }
        if env.nfroot & 1 != 0 && env.rec_link_cell != 0 && env.lazy {
            cx.push_facts = exit::facts_intern(&exit::push_facts(ir, writeback, &env.entry_tags));
        }
        cx.rec_call_tail(rc, loop_l, rec_fail)?;
    } else if let Some(sd) = env.side {
        // (P-E2: `link_cell == 0`: the trace ended with its always-taken exit, there is nothing to link to)
        if sd.link_cell != 0 {
            cx.emit_link(sd, writeback)?;
        }
    } else {
        if cx.first_flag {
            let m = spill_m(cx.ext_slot(FIRST_SLOT_K));
            cx.st(W::B8, m, Src::Imm(0));
        }
        if !cloop_done && !fcmp_tail_done {
            cx.push(Op::Jmp(loop_l));
            cx.bind_loop_end(false);
        }
    }
    pt = super::phase::p1(24, pt);
    // A2: the second entry sits behind the main code (nothing falls into it)
    let mut entry2n = None;
    let (entry2, e2_req) = match e2plan {
        Some((end, ref req)) => {
            let e2 = cx.label();
            cx.bind(e2);
            cx.in_e2 = true;
            let e2n = cx.label();
            cx.e2n = Some(e2n);
            cx.entry_checks(entry_fail)?;
            cx.e2n = None;
            entry2n = Some(e2n);
            cx.in_e2 = false;
            if rolled {
                cx.count_iteration();
            }
            // (the poll is the link's own; the budget charge is the root's: it exits through snapshot 0 like the main entry's)
            for i in 1..end {
                cx.pre(i);
                if i == 1 {
                    cx.ins(i, loop_l)?;
                } else {
                    cx.sload_g(i, false)?;
                }
                cx.post(i);
            }
            cx.push(Op::Jmp(e2_after));
            (Some(e2), req.clone())
        }
        None => (None, Vec::new()),
    };
    // Section 201BJ (`nfroot`): the second inner entry: the inner entry's room checks, then the leading run (poll, budget charge, the loads) without the type
    // checks of its `SLOAD`s, then the main code behind the run. A native push whose frame provably holds the tags the run checks jumps here
    // (`DjKind::RecF`); every other entry into the root keeps the checks.
    let mut inner2 = None;
    let mut i2_req: Vec<(u16, Ty)> = Vec::new();
    if let Some((end, req)) = i2plan {
        let l = cx.label();
        cx.bind(l);
        // (as the inner entry: not the first iteration)
        if cx.first_flag {
            let m = spill_m(cx.ext_slot(FIRST_SLOT_K));
            cx.st(W::B8, m, Src::Imm(0));
        }
        if !mutants::active("nfroot_i2_room_skip") {
            // `inner2` is exclusively entered via `DjKind::RecF` from `rec_call_tail_lazy`, where `V2` (`r8`) already holds `ci.func`.
            inner_room_from(&mut cx, ir, env, env.lazy.then_some(2), rec_fail);
            if !env.lazy && ir.entry_top != 0 && !mutants::active("recx_etop_unchecked") {
                cx.ld(
                    1,
                    W::B8,
                    M {
                        base: Base::Thread,
                        off: thr::TOP as i32,
                    },
                );
                cx.ld(
                    0,
                    W::B8,
                    M {
                        base: Base::Ci,
                        off: ci::FUNC as i32,
                    },
                );
                cx.push(Op::Sub(1, Src::V(0)));
                cx.br(Cc::Ne, 1, Src::Imm(i32::from(ir.entry_top)), rec_fail);
            }
        }
        if rolled {
            cx.count_iteration();
        }
        for i in 0..end {
            cx.pre(i);
            if i + 1 == end && mutants::active("nfroot_i2_load_skip") {
                // (mutant: the last load of the leading run is left out)
            } else if i < 2 {
                cx.ins(i, loop_l)?;
            } else {
                cx.sload_g(i, false)?;
            }
            cx.post(i);
        }
        cx.push(Op::Jmp(e2_after));
        inner2 = Some(l);
        i2_req = req;
    }
    // R1 (half A): the carry entry of a side trace
    let mut entry_c = None;
    if env.side.is_some()
        && env.carry_entry
        && (!carried.is_empty() || !ir.carry_store.is_empty())
        && env.budget_reg.is_some()
        && !env.lazy
        && ir.rec_call.is_none()
        && ir.rec_ret.is_none()
        && ir.segs.is_empty()
    {
        let l = cx.label();
        cx.bind(l);
        let mut moves: Vec<Move> = Vec::new();
        for (r, reg, spills) in &carried {
            let slot = ir.at(*r).a;
            let Some(&(_, src, _)) = ir.carry_in.iter().find(|(s, _, _)| *s == slot) else {
                return incons("a carried load without a parent location");
            };
            let src = match src {
                CarrySrc::G(n) => Loc::G(n),
                CarrySrc::X(n) => Loc::X(n),
                CarrySrc::Spill(n) => Loc::Spill(n),
            };
            if *reg != Loc::None {
                moves.push(Move { dst: *reg, src });
            }
            for s in spills {
                moves.push(Move {
                    dst: Loc::Spill(*s),
                    src,
                });
            }
        }
        if mutants::active("carry_in_drop_move") && !moves.is_empty() {
            moves.remove(0);
        }
        // the slots the trace never reads: the parent's stub did not store them; the stack is complete from here on, as after the plain stub
        if !mutants::active("carry_store_dropped") {
            for &(slot, _ty, src, stubbed) in &ir.carry_store {
                if stubbed {
                    continue; // (the exit stub stored tag and payload)
                }
                match src {
                    CarrySrc::G(n) => cx.st(W::B8, fm(slot, 8), Src::V(n)),
                    CarrySrc::X(n) => cx.push(Op::StF {
                        m: fm(slot, 8),
                        src: n,
                    }),
                    CarrySrc::Spill(k) => {
                        cx.ld(7, W::B8, spill_m(k));
                        cx.st(W::B8, fm(slot, 8), Src::V(7));
                    }
                }
            }
        }
        let mut busy: u32 = 0;
        for m in &moves {
            for l in [m.dst, m.src] {
                if let Loc::X(x) = l {
                    busy |= 1 << x;
                }
            }
        }
        let xscratch = (0..16u8).find(|&x| busy >> x & 1 == 0);
        for m in super::ra::sequentialise_x(&moves, SCRATCH_SPILL, xscratch) {
            // (section 77.6: the sources are the parent's exit locations: its spill slots, never this trace's homes; mutant
            // `sloadhome_carry_src`)
            if mutants::active("sloadhome_carry_src") {
                cx.emit_move(m);
            } else {
                cx.emit_move_raw(m);
            }
        }
        cx.push(Op::Jmp(start_l));
        entry_c = Some(l);
    }
    // R1: the third entry (see `Asm::entry3`): the label behind the leading run, with where the allocation holds the run's values
    let mut entry3 = None;
    let mut carry = Vec::new();
    let mut carry_budget = 0;
    if e2plan.is_some()
        && !rolled
        && !ir.carry.is_empty()
        && env.budget_reg.is_some()
        && env.side.is_none()
        && !al.carry.is_empty()
        && ir.ins[1].op == TOp::Budget
    {
        for (r, reg, spills) in &al.carry {
            let ins = ir.at(*r);
            carry.push(exit::CarryDst {
                slot: ins.a,
                ty: ins.t,
                reg: *reg,
                spills: spills.clone(),
                carried: ir.carry.contains(&ins.a),
            });
        }
        // (`r14` holds the constants pointer of tier 1 whenever a trace is left; a value there would be clobbered by the reload)
        if carry.iter().any(|d| d.reg == Loc::G(10)) {
            carry.clear();
        }
        if !carry.is_empty() {
            entry3 = Some(e2_after);
            carry_budget = ir.ins[1].a;
        }
    }
    // E6 (`dlink`): the link entry (the parent's guards branch here directly once the side trace is installed: `cache::dlink_attach`)
    let entry_dl = match (dl_carry, entry_c) {
        // Section 50 (`slink`): the carry link entry: the stores of the exit map the side trace does not carry, the refund, the carry entry's moves
        (Some(dl), Some(ce)) => {
            let l = cx.label();
            cx.bind(l);
            // (no segment-oracle store here: a carry entry exists only for a trace without segments, and the store would clobber a parent spill
            // slot the stores and the carry moves below read, section 97.1)
            debug_assert!(cx.ir.segs.is_empty());
            if let Some((ctr, inc)) = dl.count.filter(|_| !mutants::active("slink_count_skip")) {
                cx.push(Op::Mov(7, ctr));
                if let Some(divert) = dl.pre_divert {
                    let go = cx.label();
                    cx.ld(7, W::B4, rm(7, 0));
                    cx.push(Op::And(7, Src::Imm(exit::INEFF_EXITS as i32 - 1)));
                    cx.br(Cc::Ne, 7, Src::Imm(exit::INEFF_EXITS as i32 - 1), go);
                    cx.push(Op::Mov(7, divert));
                    cx.push(Op::JmpR(7));
                    cx.bind(go);
                    cx.push(Op::Mov(7, ctr));
                }
                cx.push(Op::AddM {
                    w: W::B4,
                    m: rm(7, 0),
                    imm: inc,
                });
            }
            for op in &dl.ops {
                cx.push(*op);
            }
            let refund = if mutants::active("slink_refund_off") {
                dl.refund + 1
            } else {
                dl.refund
            };
            if refund != 0 {
                cx.push(Op::Add(super::ra::BUDGET_GPR, Src::Imm(refund)));
            }
            cx.push(Op::Jmp(ce));
            Some(l)
        }
        _ => None,
    };
    let entry_dl = entry_dl.or(match (dl, dl_after) {
        (Some(dl), Some(after)) => {
            let l = cx.label();
            cx.bind(l);
            // Section 97.1: the `+verify` segment oracle's word is a spill slot past this trace's own (`ext_slot`), which may be a slot of the
            // PARENT's allocation that holds part of the exit map the stores below read: the oracle store comes after them (MUTANT
            // `dlink_oracle_first`: before, as it was: a table slot got the `CallInfo` address, the latent stale-slot crash of section 93.1)
            let oracle_first = mutants::active("dlink_oracle_first");
            if oracle_first {
                cx.seg_oracle_entry();
            }
            if let Some((ctr, inc)) = dl.count.filter(|_| !mutants::active("slink_count_skip")) {
                cx.push(Op::Mov(7, ctr));
                if let Some(divert) = dl.pre_divert {
                    let go = cx.label();
                    cx.ld(7, W::B4, rm(7, 0));
                    cx.push(Op::And(7, Src::Imm(exit::INEFF_EXITS as i32 - 1)));
                    cx.br(Cc::Ne, 7, Src::Imm(exit::INEFF_EXITS as i32 - 1), go);
                    cx.push(Op::Mov(7, divert));
                    cx.push(Op::JmpR(7));
                    cx.bind(go);
                    cx.push(Op::Mov(7, ctr));
                }
                cx.push(Op::AddM {
                    w: W::B4,
                    m: rm(7, 0),
                    imm: inc,
                });
            }
            if !mutants::active("dlink_store_skip") {
                for op in &dl.ops {
                    cx.push(*op);
                }
            }
            if !oracle_first {
                cx.seg_oracle_entry();
            }
            let refund = if mutants::active("dlink_refund_off") {
                dl.refund + 1
            } else {
                dl.refund
            };
            if refund != 0 {
                cx.push(Op::Add(super::ra::BUDGET_GPR, Src::Imm(refund)));
            }
            if !env.no_room_checks {
                let dl_room_fail = cx.label();
                cx.room_stack_check(dl_room_fail);
                cx.room_ci_check(dl_room_fail);
                cx.push(Op::Jmp(after));
                cx.bind(dl_room_fail);
                cx.st(
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                    Src::V(super::ra::BUDGET_GPR),
                );
                cx.push(Op::Jmp(entry_fail));
            } else {
                cx.push(Op::Jmp(after));
            }
            Some(l)
        }
        _ => None,
    });
    pt = super::phase::p1(25, pt);
    cx.stubs_and_tail(
        entry_fail,
        (ir.rec_call.is_some() || ir.rec_ret.is_some() || inner.is_some()).then_some(rec_fail),
    )?;
    pt = super::phase::p1(26, pt);
    // P2 bundle 1 (`xregs`): `V10` is `r14`, the constants pointer of tier 1. A trace that allocated it leaves through a `JmpR` (every exit stub,
    // link and tail) with `r14` clobbered: reload it from `ci.kcache` (`r13` is the frame the code jumps into at every `JmpR`: the root
    // frame for a frameless exit, the rebuilt one after `SetCi`) in front of each jump. `Ret` needs nothing (the thunk pops the saved `r14`).
    // `V9` is `rbp`: nothing but the thunk's frame-pointer chain reads it, and the thunk restores it on `Ret`.
    if al.uses_gpr(10)
        && (ir.rec_call.is_some() || ir.rec_ret.is_some())
        && !mutants::active("xregs_rec_r14")
    {
        return incons("V10 (r14) allocated in a trace with a native frame push / pop");
    }
    let reload_k = al.uses_gpr(10) && !mutants::active("xregs_no_reloadk");
    if reload_k && cx.enc.is_some() {
        return incons("V10 (r14) allocated in a trace encoded directly");
    }
    if reload_k {
        reload_k_pass(&mut cx.p);
    }
    // Section 113D (`be2` bit 1): the trace as pieces of machine code (no micro-op program)
    let direct = match cx.enc.take() {
        Some(f) => {
            let blob = cx.p.blob.take();
            if blob.is_none() && !cx.dpieces.is_empty() {
                return incons("direct trace without its body");
            }
            Some(Box::new(crate::benc::Direct {
                f: *f,
                blob,
                pieces: std::mem::take(&mut cx.dpieces),
                nlabels: cx.p.nlabels,
            }))
        }
        None => None,
    };
    let stubs = cx.nstubs;
    let defer_g = std::mem::take(&mut cx.defer_g);
    let shared_label = cx.shared_l;
    let defer = (!defer_g.is_empty()).then(|| DeferCtx {
        env: *env,
        pre_snaps: std::mem::take(&mut cx.pre_snaps).into_owned(),
        chain_snaps: std::mem::take(&mut cx.chain_snaps).into_owned(),
        sites: std::mem::take(&mut cx.sites).into_owned(),
        reload_k,
    });
    let hk_fused = cx.hk_fused_n;
    let hk_split = cx.hk_split_n;
    let dbl = std::mem::take(&mut cx.dbl);
    let dl_ok = std::mem::take(&mut cx.dl_ok);
    let dj_sites = std::mem::take(&mut cx.dj_sites);
    let poll_back = std::mem::take(&mut cx.poll_back);
    let irmap = std::mem::take(&mut cx.irmap);
    let shape_back = std::mem::take(&mut cx.shape_back);
    let head_pad = cx
        .head_pad_at
        .zip(cx.loop_end)
        .map(|(ix, (l, counted))| (ix, l, counted));
    let prog = std::mem::take(&mut cx.p);
    cx.recycle_to(&ASM_POOL);
    super::phase::p1(27, pt);
    Ok(Asm {
        head_pad,
        prog,
        entry,
        loop_label: loop_l,
        stubs,
        hk_fused,
        hk_split,
        dbl,
        dl_ok,
        entry_dl,
        dj_sites,
        inner,
        inner2,
        i2_req,
        entry2,
        e2_req,
        entry2n,
        entry3,
        entry_c,
        carry,
        carry_budget,
        defer,
        defer_g,
        shared_label,
        poll_back,
        irmap,
        shape_back,
        direct,
    })
}

/// Section 136X.2: how the deferred stub of snapshot `snap` would count its exits and when it would call the handler ([`exit::StubCount`]), and what its
/// assembly would tell the installer (the double-counting `mat` stub, a direct link): the decision of [`assemble_deferred`] without the assembly. The
/// handler restores the exits before the stub is assembled (`TrLimits::stubn`) and keeps the stub's counting with it ([`exit::stub_step`]), so that the
/// counts, the reports and the links do not depend on when the stub is assembled. `Err`: the stub would not be assembled (the exit is the handler's).
pub fn deferred_count(
    snaps: &Snaps,
    d: &DeferCtx,
    snap: u32,
) -> Result<(exit::StubCount, bool, bool), AsmError> {
    let es = match snaps.get(snap as usize) {
        Some(es) if es.usable => es,
        _ => return incons(format!("deferred stub of an unusable snapshot {snap}")),
    };
    let ir = TraceIr::default();
    let al = Allocation::default();
    let mut cx = Cx::from_pool(&DEFER_POOL, &ir, &al, snaps, &d.env, 64);
    cx.pre_snaps = Cow::Borrowed(&d.pre_snaps);
    cx.chain_snaps = Cow::Borrowed(&d.chain_snaps);
    cx.sites = Cow::Borrowed(&d.sites);
    let sh = es.shape();
    let plan = cx.stub_plan(snap, false, &sh);
    let (dbl, dl_ok) = if d.env.xdefer {
        (
            matches!(plan, StubPlan::Inline { mat: Some(_), .. })
                && d.env.exit_cells != 0
                && !mutants::active("lazystub_dbl_skip"),
            cx.dl_ok_of(snap, plan, &sh, d.reload_k),
        )
    } else {
        (false, false)
    };
    let chain = cx.chain_snaps.get(snap as usize).copied().unwrap_or(false);
    let pre = cx.pre_snaps.get(snap as usize).copied().unwrap_or(false);
    let res = match plan {
        StubPlan::Generic => {
            if d.env.xdefer {
                Err(AsmError::Unsupported(XDEFER_GENERIC.into()))
            } else {
                incons(format!("snapshot {snap} has no deferred stub"))
            }
        }
        StubPlan::LinkMat => Ok(exit::StubCount::LinkMat),
        StubPlan::SunkFrames { site, frame_cell } => Ok(exit::StubCount::SunkFrames {
            type_guard: site == super::cache::ExitSite::TypeGuard,
            cell: d.env.exit_cells != 0 && frame_cell,
            mm: es.frames.iter().any(|f| f.mm),
            pre,
        }),
        StubPlan::Inline {
            frame_cell, mat, ..
        } => {
            let cell = d.env.exit_cells != 0;
            match (mat, cell) {
                (Some(site), true) => Ok(exit::StubCount::Mat {
                    type_guard: site == super::cache::ExitSite::TypeGuard,
                    chain,
                }),
                _ => {
                    let ic = cx.inline_count(es, snap, false, frame_cell);
                    if ic.pre_site && ic.sr.is_none() && ic.counting {
                        incons("no scratch register for the exit counter of a pre-roll site")
                    } else {
                        Ok(exit::StubCount::Inline {
                            counting: ic.counting,
                            pre: ic.pre_site,
                            chain: ic.chain_site,
                            carry: ic.carry_ok,
                            frame_cell: frame_cell && cell,
                        })
                    }
                }
            }
        }
    };
    cx.recycle_to(&DEFER_POOL);
    Ok((res?, dbl, dl_ok))
}

/// Section 136X.2: the counter facts of the plain inline stub ([`Cx::inline_count`]).
pub(crate) struct InlineCount {
    /// The trace counts its exits.
    pub counting: bool,
    /// The scratch register of the counter (one no slot reads, not the budget register).
    pub sr: Option<u8>,
    /// A pre-roll site (Q2: every `INEFF_EXITS`-th exit goes through the handler).
    pub pre_site: bool,
    /// A frameless callee-guard exit (P3: the `CHAIN_EXITS`-th exit goes through the handler).
    pub chain_site: bool,
    /// R1: the stub has a carry path (taken at the divert when a carrying side trace is attached).
    pub carry_ok: bool,
}

/// S1 (`lazystub`): the stub of the deferred snapshot `snap` of a trace, assembled at its first exit: exactly what the loop of the trace's assembly would have
/// emitted for it ([`Cx::stub_plan`] and [`Cx::emit_stub`] over the same inputs), with the cold blocks it needs (carry path, dense stores; the shared frame
/// rebuilds and lazy leave blocks are emitted once per trace: `shared_blocks` has the ones earlier deferred stubs placed), and the generic twin jumping to
/// `twin`, the trace's shared exit routine. Entered with the registers of the exit (the `jmp` patched over the `nop`, or the shared exit routine's resume path).
pub fn assemble_deferred<'a>(
    snaps: &'a Snaps,
    d: &'a DeferCtx,
    shared_blocks: &'a DeferShared,
    snap: u32,
    twin: u64,
) -> Result<DeferredStub, AsmError> {
    // (section 132F: the description is borrowed, not cloned)
    let es: &ExitSnap = match snaps.get(snap as usize) {
        Some(es) if es.usable => es,
        _ => return incons(format!("deferred stub of an unusable snapshot {snap}")),
    };
    if twin == 0 || !d.env.defer {
        return incons("deferred stub without the shared exit routine");
    }
    // (the stub code reads neither the IR nor the allocation: their parts it needs are in `d`)
    let ir = TraceIr::default();
    let al = Allocation::default();
    let mut cx = Cx::from_pool(&DEFER_POOL, &ir, &al, snaps, &d.env, 64);
    cx.pre_snaps = Cow::Borrowed(&d.pre_snaps);
    cx.chain_snaps = Cow::Borrowed(&d.chain_snaps);
    cx.sites = Cow::Borrowed(&d.sites);
    cx.dshared = shared_blocks;
    cx.twin_abs = twin;
    if d.env.be2 & 8 != 0 && !d.reload_k {
        if let Some(e) = cx.enc.as_deref_mut() {
            e.reset_forward(1024);
        } else {
            cx.enc = Some(Box::new(crate::benc::BodyEnc::forward(1024)));
        }
    } else {
        cx.enc = None;
    }
    let entry = cx.label();
    cx.bind(entry);
    let sh = es.shape();
    let plan = cx.stub_plan(snap, false, &sh);
    if matches!(plan, StubPlan::Generic) {
        // (section 114D, `xdefer`: the exit was deferred before its stub was decided: it stays with the handler)
        if d.env.xdefer {
            return Err(AsmError::Unsupported(XDEFER_GENERIC.into()));
        }
        return incons(format!("snapshot {snap} has no deferred stub"));
    }
    // (section 114D, `xdefer`: what the eager decision told the installer: the double-counting `mat` stub, a direct link)
    let (dbl, dl_ok) = if d.env.xdefer {
        (
            matches!(plan, StubPlan::Inline { mat: Some(_), .. })
                && d.env.exit_cells != 0
                && !mutants::active("lazystub_dbl_skip"),
            cx.dl_ok_of(snap, plan, &sh, d.reload_k),
        )
    } else {
        (false, false)
    };
    let mut shared = None;
    cx.emit_stub(snap, false, es, plan, &mut shared)?;
    if shared.is_some() {
        return incons("a deferred stub reached the shared exit routine");
    }
    let chains: Vec<(Vec<MatKey>, u64, bool, L)> = cx
        .mat_shared
        .iter()
        .zip(&cx.mat_codes)
        .map(|((k, l), &(c, r))| (k.clone(), c, r, *l))
        .collect();
    let leave = [0, 1].map(|k| cx.lz_leave[k].filter(|_| !cx.ext_leave_used[k]));
    cx.emit_tails(None);
    if d.reload_k {
        reload_k_pass(&mut cx.p);
    }
    let prog = std::mem::take(&mut cx.p);
    let far = std::mem::take(&mut cx.far);
    let (was_direct, linked) = if let Some(f) = cx.enc.as_deref() {
        let mut want = DEFER_WANT.with(|c| c.take());
        want.clear();
        for &(l, _) in &far {
            if want.len() <= l as usize {
                want.resize(l as usize + 1, false);
            }
            want[l as usize] = true;
        }
        let mut em = DEFER_EM.with(|c| c.take()).unwrap_or(crate::x86::Emitted {
            code: Vec::new(),
            label_off: Vec::new(),
            refs: Vec::new(),
        });
        let res = f.link_forward_into(prog.nlabels, &want, &mut em);
        if want.capacity() <= 4096 {
            want.clear();
            DEFER_WANT.with(|c| c.set(want));
        }
        let out = match res {
            Ok(()) => Ok(em),
            Err(e) => {
                recycle_deferred_emitted(em);
                Err(e)
            }
        };
        (true, Some(out))
    } else {
        (false, None)
    };
    cx.recycle_to(&DEFER_POOL);
    Ok(DeferredStub {
        prog,
        entry,
        chains,
        leave,
        far,
        direct: None,
        linked,
        was_direct,
        dbl,
        dl_ok,
    })
}

/// Returns true if two `TOp::Aref` instructions provably refer to the same array element
/// (same array base, same `aref_disp`, and either the same SSA index ref or equal 32-bit
/// constant indices).
fn aref_same(ir: &TraceIr, r1: Ref, r2: Ref) -> bool {
    if r1 == r2 {
        return true;
    }
    let (ix, iy) = (ir.at(r1), ir.at(r2));
    ix.op == TOp::Aref
        && iy.op == TOp::Aref
        && ix.a == iy.a
        && aref_disp(ix.aux) == aref_disp(iy.aux)
        && match (ir.as_int(ix.b), ir.as_int(iy.b)) {
            (Some(c1), Some(c2)) => (c1 as u32) == (c2 as u32),
            _ => ix.b == iy.b,
        }
}

/// Returns true if two `TOp::Aref` instructions are provably disjoint (same array base and
/// provably unequal 32-bit indices: either two distinct constants, or `(base + c1)` vs `(base + c2)`
/// with `(c1 as u32) != (c2 as u32)`).
fn aref_disjoint(ir: &TraceIr, r1: Ref, r2: Ref) -> bool {
    let (ix, iy) = (ir.at(r1), ir.at(r2));
    if ix.op != TOp::Aref || iy.op != TOp::Aref || ix.a != iy.a {
        return false;
    }
    if let (Some(c1), Some(c2)) = (ir.as_int(ix.b), ir.as_int(iy.b)) {
        return (c1 as u32) != (c2 as u32);
    }
    let split = |r: Ref| -> (Ref, i64) {
        if TraceIr::is_ins(r) {
            let u = ir.at(r);
            if u.op == TOp::Add && u.t == Ty::Int {
                if let Some(c) = ir.as_int(u.b) {
                    return (u.a, c);
                }
            } else if u.op == TOp::Sub && u.t == Ty::Int {
                if let Some(c) = ir.as_int(u.b) {
                    return (u.a, c.wrapping_neg());
                }
            }
        }
        (r, 0)
    };
    let (b1, c1) = split(ix.b);
    let (b2, c2) = split(iy.b);
    b1 == b2 && (c1 as u32) != (c2 as u32)
}

impl<'a> Cx<'a> {
    /// B2 (`b2tag`): the update of the known node tags after instruction `i` (see [`Cx::ktag`]). Ops that cannot write a hash node's
    /// tag byte or move a table's nodes keep the facts; a store to another address may alias (two tables can be the same at run
    /// time), so it replaces them all; anything else (helpers, allocation, the loop marker, where two paths meet) forgets them.
    fn track_tags(&mut self, i: usize) {
        if !self.env.b2_tag {
            return;
        }
        let ins = self.ir.ins[i];
        match ins.op {
            TOp::Hload => {
                let bits = aux_bits(ins.aux);
                if bits & 1 != 0
                    && bits & (2 | HLOAD_WIDEN | HLOAD_KIND) == 0
                    && ins.flags & F_ANYSTR == 0
                    && ins.t != Ty::Nil
                {
                    if let Some(tag) = tag_of(ins.t) {
                        if !self.ktag.iter().any(|&(r, _)| r == ins.a) {
                            self.ktag.push((ins.a, tag));
                        }
                    }
                }
            }
            TOp::Hstore => {
                let new_tag = tag_of(self.ir.ty_of(ins.b)).filter(|_| ins.flags & F_DYN == 0);
                if !mutants::active("b2tag_alias_keep") {
                    // two `HREFK`s of the same node vector with different constant keys address different nodes;
                    // `AREF`s address the array part, which is disjoint from hash nodes; writing the same tag
                    // preserves an existing known tag even on aliasing nodes; anything else may alias
                    let me = ins.a;
                    let ir = self.ir;
                    // (section 115D: in place, the order kept)
                    self.ktag.retain(|&(r, k)| {
                        let (ix, iy) = (ir.at(r), ir.at(me));
                        ix.op == TOp::Aref
                            || (r != me
                                && (new_tag == Some(k)
                                    || (ix.op == TOp::Hrefk
                                        && iy.op == TOp::Hrefk
                                        && ix.a == iy.a
                                        && kbits(ir.kval(ix.b)) != kbits(ir.kval(iy.b)))))
                    });
                } else {
                    self.ktag.retain(|&(r, _)| r != ins.a);
                }
                if let Some(tag) = new_tag {
                    self.ktag.push((ins.a, tag));
                }
            }
            TOp::Aload => {
                let bits = aux_bits(ins.aux);
                if bits & 1 != 0
                    && bits & super::ir::ALOAD_FARR == 0
                    && ins.flags & F_ANYSTR == 0
                    && ins.t != Ty::Nil
                {
                    if let Some(tag) = tag_of(ins.t) {
                        if !self.ktag.iter().any(|&(r, _)| r == ins.a) {
                            self.ktag.push((ins.a, tag));
                        }
                    }
                }
            }
            TOp::Astore => {
                let me = ins.a;
                let ir = self.ir;
                let new_tag = tag_of(self.ir.ty_of(ins.b));
                self.ktag.retain(|&(r, k)| {
                    let ix = ir.at(r);
                    ix.op == TOp::Hrefk
                        || (!aref_same(ir, r, me)
                            && (new_tag == Some(k) || aref_disjoint(ir, r, me)))
                });
                if let Some(tag) = new_tag {
                    self.ktag.push((ins.a, tag));
                }
            }
            TOp::Loop => {
                // the loop top is reached from the pre-roll and from the back-edge: a fact holds there only if the body (starting
                // from it) still has it at its end (induction over the iterations). Keep the inductive subset (matching equivalent
                // `AREF`s across pre-roll and body).
                let f0 = self.ktag.clone();
                for j in i + 1..self.ir.ins.len() {
                    self.track_tags(j);
                }
                let ir = self.ir;
                let kept: Vec<(Ref, u8)> = f0
                    .iter()
                    .copied()
                    .filter(|&(r, tag)| {
                        self.ktag
                            .iter()
                            .any(|&(r2, t2)| t2 == tag && (r2 == r || aref_same(ir, r, r2)))
                    })
                    .collect();
                if kept.is_empty() {
                    self.ktag.clear();
                } else {
                    self.ktag = kept.clone();
                    for j in i + 1..self.ir.ins.len() {
                        self.track_tags(j);
                    }
                    let stable = kept.iter().all(|&(r, tag)| {
                        self.ktag
                            .iter()
                            .any(|&(r2, t2)| t2 == tag && (r2 == r || aref_same(ir, r, r2)))
                    });
                    self.ktag = if stable { kept } else { Vec::new() };
                }
            }
            TOp::Sload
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
            | TOp::Fload
            | TOp::Aref
            | TOp::Uref
            | TOp::Uload
            | TOp::Ustore
            | TOp::Poll
            | TOp::Budget
            | TOp::Phi
            | TOp::Hrefk
            | TOp::Hrefv
            | TOp::Hmiss
            | TOp::Hshape
            | TOp::Kint
            | TOp::Knum
            | TOp::Kpri
            | TOp::Kptr => {}
            _ => self.ktag.clear(),
        }
    }

    /// The end of a side trace (7.8): the writeback has made the stack hold the whole state at the head, so the poll of
    /// the link (TR22) exits through the empty map at the head; then the budget register goes back to the budget word
    /// (it holds tier 1's state at the head's pre-count label, see the count model of F2a) and the trace continues at
    /// whatever the head's dispatch cell says: the entry of its root trace (which re-checks its types), tier 1's
    /// counting stub, or `pcl[H]`. Nothing here refers to the code of another trace, so a flush of the target needs no
    /// patching (TR8).
    /// R1 (`regcarry`): may the link of this side trace hand its values to the root's third entry in registers? Returns the layout the root was compiled
    /// with. Everything the plain second entry needs must be proven (types by the chain, the room), the budget register must be the same, and every value
    /// the root's run loads from a slot this trace writes must have the type the run checks.
    fn carry_plan(
        &self,
        sd: SideEnv,
        writeback: &[SnapEntry],
    ) -> Option<std::sync::Arc<exit::CarryInfo>> {
        carry_plan_of(self.ir, self.env, sd, writeback)
    }

    /// R1: the carrying path of a link (see [`Cx::carry_plan`]); on a signature mismatch control continues at the plain path, which first
    /// stores the carried entries that the early writeback left out.
    fn emit_carry_link(
        &mut self,
        sd: SideEnv,
        writeback: &[SnapEntry],
        info: &exit::CarryInfo,
    ) -> Result<(), AsmError> {
        let plain = self.label();
        let head = self.env.carry_head;
        let e3 = head + head_off::E3 as u64;
        // the root the head has now is the one this trace was compiled against
        self.push(Op::Mov(7, e3));
        if !mutants::active("carry_sig_ignored") {
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B4,
                m: rm(7, (head_off::E3SIG - head_off::E3) as i32),
                imm: self.env.carry_sig as i32,
                to: plain,
            });
        }
        // the stack slots of the root's dense values are stale from here on (its inline exit stubs store them behind this flag; `V7` is still the `e3` cell)
        if !mutants::active("carry_no_stale_flag") {
            self.st(
                W::B4,
                rm(7, (head_off::STALE - head_off::E3) as i32),
                Src::Imm(1),
            );
        }
        // the exits of the carrying path store the carried entries (they are not on the stack) and continue in the stub of the poll
        let stores: Vec<(u16, Ref, Loc)> = writeback
            .iter()
            .enumerate()
            .filter(|(_, e)| info.dsts.iter().any(|d| d.carried && d.slot == e.slot))
            .map(|(k, e)| (e.slot, e.r, self.al.end_locs[k]))
            .collect();
        let x = self.poll_stub_label(sd.link_snap)?;
        let xr = self.label();
        self.rc_cold.push((xr, x, stores));
        self.poll_ops(xr);
        // the entry bookkeeping of the root (`entry_checks`: `entry_ok` saturating at its cap, `pending` cleared; the undo word `pending_before` is only read by
        // the entry-check failure stubs, which this entry never reaches), in memory-operand form: `V7` only
        {
            let skip = self.label();
            self.push(Op::Mov(7, head));
            self.push(Op::BrM {
                cc: Cc::Ge,
                w: W::B4,
                m: rm(7, head_off::ENTRY_OK as i32),
                imm: super::cache::ENTRY_OK_CAP as i32,
                to: skip,
            });
            self.push(Op::AddM {
                w: W::B4,
                m: rm(7, head_off::ENTRY_OK as i32),
                imm: 1,
            });
            self.bind(skip);
            self.st(W::B4, rm(7, head_off::PENDING as i32), Src::Imm(0));
        }
        // the root's budget charge (its `BUDGET` is behind the run, skipped by the third entry)
        let r = info.budget_reg;
        let n = i32::from(info.budget);
        self.br(Cc::Lt, r, Src::Imm(n), xr);
        self.push(Op::Sub(r, Src::Imm(n)));
        // the tags the stack does not hold already (the payloads of the carried slots travel in registers; the root's tag elision rests on the stack tags)
        {
            for e in writeback {
                if info.dsts.iter().any(|d| d.carried && d.slot == e.slot) {
                    let tag = match (TraceIr::is_const(e.r), self.ir.kval_opt(e.r)) {
                        (true, Some(KVal::Ptr(_, PtrKind::LClosure))) => Some(ctb(LUA_VLCL)),
                        (true, Some(KVal::Ptr(_, PtrKind::Builtin))) => Some(LUA_VLCF),
                        _ => tag_of(self.ir.ty_of(e.r)),
                    };
                    match tag {
                        Some(g) if !exit::tag_redundant(&self.wb_ents, e.slot, g) => {
                            self.st(W::B8, fm(e.slot, 0), Src::Imm(i32::from(g)));
                        }
                        Some(_) => {}
                        None => return unsup("carried writeback of a value without a static tag"),
                    }
                }
            }
        }
        // the values: a parallel move from where this trace holds them to where the root holds them, then the stack loads (slots this trace left alone)
        let mut moves: Vec<Move> = Vec::new();
        let mut zeros: Vec<Loc> = Vec::new();
        let mut loads: Vec<(u16, Vec<Loc>)> = Vec::new();
        for d in &info.dsts {
            let mut targets: Vec<Loc> = Vec::new();
            if d.reg != Loc::None {
                targets.push(d.reg);
            }
            targets.extend(d.spills.iter().map(|&s| Loc::Spill(s)));
            if targets.is_empty() {
                continue;
            }
            if matches!(d.ty, Ty::Nil | Ty::False | Ty::True) {
                zeros.extend(targets);
                continue;
            }
            match writeback.iter().position(|e| e.slot == d.slot) {
                Some(k) => {
                    let src = self.al.end_locs[k];
                    for t in targets {
                        moves.push(Move { dst: t, src });
                    }
                }
                None => loads.push((d.slot, targets)),
            }
        }
        if mutants::active("carry_drop_move") && !moves.is_empty() {
            moves.remove(0);
        }
        let mut busy: u32 = 0;
        for m in &moves {
            for l in [m.dst, m.src] {
                if let Loc::X(x) = l {
                    busy |= 1 << x;
                }
            }
        }
        let xscratch = (0..16u8).find(|&x| busy >> x & 1 == 0);
        for m in super::ra::sequentialise_x(&moves, SCRATCH_SPILL, xscratch) {
            self.emit_move(m);
        }
        for t in zeros {
            match t {
                Loc::G(d) => self.push(Op::Mov(d, 0)),
                Loc::Spill(k) => self.st(W::B8, spill_m(k), Src::Imm(0)),
                _ => {}
            }
        }
        for (slot, targets) in loads {
            for t in targets {
                match t {
                    Loc::G(d) => self.ld(d, W::B8, fm(slot, 8)),
                    Loc::X(d) => self.push(Op::LdF {
                        dst: d,
                        m: fm(slot, 8),
                    }),
                    Loc::Spill(k) => {
                        self.ld(7, W::B8, fm(slot, 8));
                        self.st(W::B8, spill_m(k), Src::V(7));
                    }
                    _ => {}
                }
            }
        }
        self.push(Op::Mov(7, e3));
        self.ld(7, W::B8, rm(7, 0));
        self.push(Op::JmpR(7));
        self.bind(plain);
        // the plain path: the entries the early writeback left out
        if !mutants::active("carry_plain_no_store") {
            for (k, e) in writeback.iter().enumerate() {
                if info.dsts.iter().any(|d| d.carried && d.slot == e.slot) {
                    self.store_slot(e.slot, e.r, self.al.end_locs[k])?;
                }
            }
        }
        Ok(())
    }

    fn emit_link(&mut self, sd: SideEnv, writeback: &[SnapEntry]) -> Result<(), AsmError> {
        if let Some(info) = self.carry_plan(sd, writeback) {
            self.emit_carry_link(sd, writeback, &info)?;
        }
        // A2: does the chain of this trace prove the entry guards of the target root (the ones its second entry skips)?
        let link2 = sd.link2_cell != 0
            && !self.env.lazy
            && (exit::link_proof(
                self.ir,
                writeback,
                &self.env.entry_tags,
                &exit::e2_req(sd.link2_sig),
            ) || mutants::active("flink_no_proof"));
        let room_ok = link2 && self.env.guarddiet && !self.env.lazy && self.ir.segs.is_empty() && {
            let (need_e, need_d) = exit::e2_room(sd.link2_sig);
            (self.env.room_have.0 >= need_e && self.env.room_have.1 >= need_d)
                || mutants::active("room_skip_bigger_frame")
        };
        // Wave 9B-1: `e2n` expects `BUDGET_GPR` live on entry, so avoid the
        // `[r15]` store-to-load forwarding stall on the proven `e2n` path and
        // store only on the `slow` fallback.
        let pass_budget = room_ok && self.env.budget_reg == Some(super::ra::BUDGET_GPR);
        if !mutants::active("side_link_no_poll") && !(link2 && mutants::active("entry2_no_poll")) {
            let x = self.poll_stub_label(sd.link_snap)?;
            self.poll_ops(x);
        }
        if let Some(r) = self.env.budget_reg {
            if !pass_budget && !mutants::active("side_link_no_store") {
                self.st(
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                    Src::V(r),
                );
            }
        }
        if self.env.lazy {
            if sd.link_rec_cell != 0 {
                self.lazy_rec_jump_open(sd.link_rec_cell, false, sd.link_open_top);
                return Ok(());
            }
            // BUNDLE-K L1: the head the link continues at may be tier 1 or a trace that is not lazy-aware
            self.push(Op::Mov(7, sd.link_cell));
            self.ld(6, W::B8, rm(7, 0));
            let l = self.lz_leave_label(false);
            self.push(Op::Jmp(l));
            return Ok(());
        }
        if link2 {
            // the second entry of the root, if it is still the one this trace was compiled against (same entry guards) and the head still
            // dispatches to it; else the plain dispatch below
            let slow = self.label();
            if self.env.dj & 1 != 0 && !self.dj_sites.iter().any(|s| !s.kind.is_rec()) {
                // Section 187AV (`dj`): the run time overwrites the first instruction of this sequence with a `jmp rel32` to the entry the cell holds
                // (it knows its signature and its address then: `cache::dj_sync`); the sequence stays as the path for every other state of the head
                let site = self.label();
                self.bind(site);
                self.dj_sites.push(DjAt {
                    label: site,
                    kind: match (self.env.prelude, room_ok) {
                        (true, true) => DjKind::PreE2n,
                        (true, false) => DjKind::PreE2,
                        (false, true) => DjKind::E2n,
                        (false, false) => DjKind::E2,
                    },
                    cell: 0,
                    facts: 0,
                });
            }
            self.push(Op::Mov(7, sd.link2_cell));
            if !mutants::active("link2_sig_ignored") {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B4,
                    m: rm(
                        7,
                        (super::cache::head_off::E2SIG - super::cache::head_off::E2) as i32,
                    ),
                    imm: sd.link2_sig as i32,
                    to: slow,
                });
            }
            let off = if room_ok {
                (super::cache::head_off::E2N - super::cache::head_off::E2) as i32
            } else {
                0
            };
            self.ld(7, W::B8, rm(7, off));
            if mutants::active("link2_sig_ignored") {
                self.br(Cc::Eq, 7, Src::Imm(0), slow);
            }
            self.push(Op::JmpR(7));
            self.bind(slow);
            if pass_budget && !mutants::active("side_link_no_store") {
                self.st(
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                    Src::V(super::ra::BUDGET_GPR),
                );
            }
        }
        self.push(Op::Mov(7, sd.link_cell));
        self.ld(7, W::B8, rm(7, 0));
        self.push(Op::JmpR(7));
        Ok(())
    }

    fn count_iteration(&mut self) {
        if self.env.count_iterations {
            self.ld(7, W::B8, spill_m(ITER_SLOT));
            self.push(Op::Add(7, Src::Imm(1)));
            self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
        }
    }

    // ---- entry (7.7) -----------------------------------------------------------------------------------------------

    /// P-M3: the native self-call that ends a function-entry trace, after the writeback (the stack holds the whole state, the
    /// function and its arguments included): the frame of the callee is pushed exactly as tier 1's flat `CALL` pushes it
    /// (`calls.rs`: `top`, `savedpc` of the caller, `CallInfo` fields, `thread.ci`, the pinned registers), then the room
    /// checks (TR6a / TR6b) of the new frame run (a failure continues in tier 1 at `pcl[H]` of the new frame, a legal
    /// fresh frame) and control continues at the loop top. Preconditions of the push (stack room for the callee's frame, a
    /// spare `CallInfo`) are the entry checks of the frame that executes the call; the poll and the budget run at the loop
    /// top of the new frame.
    fn rec_call_tail(&mut self, rc: RecCall, loop_l: L, rec_fail: L) -> Result<(), AsmError> {
        let ciw = |o: usize| M {
            base: Base::Ci,
            off: o as i32,
        };
        let thw = |o: usize| M {
            base: Base::Thread,
            off: o as i32,
        };
        if self.env.lazy {
            return self.rec_call_tail_lazy(rc, loop_l, rec_fail);
        }
        if rc.ninl != 0 {
            // E1: the frames of an unroll chain become lazy frames; only lazy-aware families unroll (`driver_start`)
            return incons("an unrolled native self-call in a family that is not lazy-aware");
        }
        if mutants::active("rec_push_no_ci_next") {
            // (mutant: reuse the running CallInfo instead of its successor)
            self.push(Op::Lea(1, ciw(0)));
        } else {
            self.ld(1, W::B8, ciw(ci::NEXT));
        }
        self.ld(2, W::B8, ciw(ci::FUNC));
        self.push(Op::Add(2, Src::Imm(i32::from(rc.a) + 1))); // callee function index
        self.st(W::B8, rm(1, ci::FUNC as i32), Src::V(2));
        let top_extra = if mutants::active("rec_push_top_off") {
            0
        } else {
            1
        };
        self.push(Op::Lea(3, rm(2, i32::from(rc.maxstack) + top_extra)));
        self.st(W::B8, rm(1, ci::TOP as i32), Src::V(3)); // func + 1 + maxstacksize
        self.push(Op::Lea(3, rm(2, i32::from(rc.nargs) + 1)));
        self.st(W::B8, thw(thr::TOP), Src::V(3)); // end of the arguments
        let cs = if mutants::active("rec_push_callstatus_off") {
            rc.c - 1
        } else {
            rc.c
        };
        self.st(W::B4, rm(1, ci::CALLSTATUS as i32), Src::Imm(cs as i32));
        self.st(W::B4, rm(1, ci::TRAP as i32), Src::Imm(0));
        self.push(Op::Mov(3, rc.code));
        self.st(W::B8, rm(1, ci::SAVEDPC as i32), Src::V(3));
        self.push(Op::Lea(
            3,
            M {
                base: Base::K,
                off: 0,
            },
        ));
        self.st(W::B8, rm(1, ci::KCACHE as i32), Src::V(3));
        let after = if mutants::active("rec_push_savedpc_off") {
            rc.after + 4
        } else {
            rc.after
        };
        self.push(Op::Mov(3, after));
        self.st(W::B8, ciw(ci::SAVEDPC), Src::V(3)); // the caller continues after its CALL
        self.st(W::B8, thw(thr::CI), Src::V(1));
        self.push(Op::SetCi(1));
        let bump =
            (i32::from(rc.a) + 1) * 16 - 16 * i32::from(mutants::active("addframe_push_off"));
        self.push(Op::AddFrame(bump));
        if self.env.rec_link_cell != 0 {
            // a continuation trace: the new frame enters the function-entry head through its dispatch cell (which is the
            // function-entry trace, its counting stub or tier 1: whatever a flat call would reach)
            if let Some(r) = self.env.budget_reg {
                self.st(
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                    Src::V(r),
                );
            }
            self.push(Op::Mov(7, self.env.rec_link_cell));
            self.ld(7, W::B8, rm(7, 0));
            self.push(Op::JmpR(7));
            return Ok(());
        }
        if self.env.fibdiet & 1 != 0 {
            // BUNDLE-F `fibdiet` bit 0: TR6a/TR6b of the new frame from the register that holds its function index (V2): the
            // reload of the `ci.func` just stored (a store-forwarding chain on the hottest path) is gone. Same value, same limit.
            self.room_stack_check_from(2, rec_fail);
            self.room_ci_check_rec(rec_fail);
        } else {
            self.room_stack_check(rec_fail);
            self.room_ci_check_rec(rec_fail);
        }
        if self.first_flag {
            let m = spill_m(self.ext_slot(FIRST_SLOT_K));
            self.st(W::B8, m, Src::Imm(0));
        }
        self.push(Op::Jmp(loop_l));
        Ok(())
    }

    /// BUNDLE-K L1: the lazy push. Only the callee's `func` and the caller's `savedpc` (the continuation, which also tells the native return
    /// where the frame returns to) are stored; `top`, `callstatus`, `trap`, `kcache`, the callee's `savedpc`, `thread.top` and `thread.ci` are
    /// completed by `exit::lazy_leave` on every path that leaves the region. The registers (`r13`, the frame base) switch as in the eager push.
    fn rec_call_tail_lazy(&mut self, rc: RecCall, loop_l: L, rec_fail: L) -> Result<(), AsmError> {
        let ciw = |o: usize| M {
            base: Base::Ci,
            off: o as i32,
        };
        // E1 (`recunroll`, docs/JIT_TRACE.md section 34.1): the frames of the unroll chain (inlined self-calls, virtual so far) become lazy frames
        // first, outermost first, exactly as the push of each of them would have made them: the callee's `func`, the caller's `savedpc` (the
        // continuation after the inlined `CALL`), then `r13` / the frame base move to it. Their slots were stored by the writeback above
        // (root-relative), so every frame of the chain is in the state the interpreter's push and body would have left it in.
        // Load `ci.func` once and carry it in `V2` across the unroll chain + final push (avoids
        // store-to-load forwarding stalls between consecutive frames), reuse `V3` when consecutive
        // frames share the same `savedpc`, and coalesce `AddFrame` into a single add.
        self.ld(2, W::B8, ciw(ci::FUNC));
        let mut last_savedpc: Option<u64> = None;
        let mut total_bump: i32 = 0;
        for j in 0..usize::from(rc.ninl) {
            if j == 0 && mutants::active("h9_inl_push_skip") {
                continue; // (mutant: the outermost chain frame is not materialised)
            }
            let (ia, iafter) = rc.inl[j];
            self.ld(1, W::B8, ciw(ci::NEXT));
            self.push(Op::Add(2, Src::Imm(i32::from(ia) + 1)));
            self.st(W::B8, rm(1, ci::FUNC as i32), Src::V(2));
            self.lazy_poison_frame();
            if last_savedpc != Some(iafter) {
                self.push(Op::Mov(3, iafter));
                last_savedpc = Some(iafter);
            }
            self.st(W::B8, ciw(ci::SAVEDPC), Src::V(3));
            self.push(Op::SetCi(1));
            total_bump +=
                (i32::from(ia) + 1) * 16 - 16 * i32::from(mutants::active("h9_inl_bump_off"));
        }
        if mutants::active("rec_push_no_ci_next") {
            self.push(Op::Lea(1, ciw(0)));
        } else {
            self.ld(1, W::B8, ciw(ci::NEXT));
        }
        self.push(Op::Add(2, Src::Imm(i32::from(rc.a) + 1))); // callee function index
        self.st(W::B8, rm(1, ci::FUNC as i32), Src::V(2));
        self.lazy_poison_frame();
        let after = if mutants::active("rec_push_savedpc_off") {
            rc.after + 4
        } else {
            rc.after
        };
        if last_savedpc != Some(after) {
            self.push(Op::Mov(3, after));
        }
        self.st(W::B8, ciw(ci::SAVEDPC), Src::V(3)); // the caller continues after its CALL
        self.push(Op::SetCi(1));
        total_bump +=
            (i32::from(rc.a) + 1) * 16 - 16 * i32::from(mutants::active("addframe_push_off"));
        self.push(Op::AddFrame(total_bump));
        if self.env.rec_link_cell != 0 {
            if let (Some(r), false) = (self.env.budget_reg, self.rec_vb_kept()) {
                self.st(
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                    Src::V(r),
                );
            }
            self.lazy_rec_jump(self.env.rec_link_cell, true);
            return Ok(());
        }
        self.room_stack_check_from(2, rec_fail);
        self.room_ci_check_rec(rec_fail);
        if self.first_flag {
            let m = spill_m(self.ext_slot(FIRST_SLOT_K));
            self.st(W::B8, m, Src::Imm(0));
        }
        self.push(Op::Jmp(loop_l));
        Ok(())
    }

    /// E6 (`dlink` bit 1): the native transfers of this lazy-aware trace keep the budget in its register up to the `rec` cell jump.
    fn rec_vb_kept(&self) -> bool {
        self.env.rec_vb_keep && self.env.lazy && self.env.budget_reg.is_some()
    }

    /// Test knob `lazypoison`: the frame a lazy push just wrote `func` into (`V1`) is marked incomplete (`kcache = 0`, `callstatus = 0`): every
    /// completion (`exit::lazy_leave`, the in-line leave sequence) writes both, so a frame that is never completed stays visibly incomplete even in a
    /// reused `CallInfo` node.
    fn lazy_poison_frame(&mut self) {
        if self.env.lazy_poison {
            self.st(W::B8, rm(1, ci::KCACHE as i32), Src::Imm(0));
            self.st(W::B4, rm(1, ci::CALLSTATUS as i32), Src::Imm(0));
        } else if self.env.lazy_tail {
            // Clear any stale `CIST_TAIL` from a reused `CallInfo` so `Tailf` can record it on lazy frames.
            self.st(W::B4, rm(1, ci::CALLSTATUS as i32), Src::Imm(0));
        }
    }

    fn emit_lazy_leave_jump(&mut self, new_frame: bool, open_top: Option<i32>) {
        if let Some(top_off) = open_top {
            self.lazy_leave_seq(new_frame, true);
            self.ld(
                7,
                W::B8,
                M {
                    base: Base::Ci,
                    off: ci::FUNC as i32,
                },
            );
            self.push(Op::Add(7, Src::Imm(top_off)));
            self.st(
                W::B8,
                M {
                    base: Base::Thread,
                    off: thr::TOP as i32,
                },
                Src::V(7),
            );
            self.push(Op::JmpR(6));
        } else {
            let l = self.lz_leave_label(new_frame);
            self.push(Op::Jmp(l));
        }
    }

    /// BUNDLE-K L1: the jump of a native push / return through the `rec` cell at `rec_cell` (a `HeadData::rec`): the inner entry of a
    /// lazy-aware trace, or 0 while the head is not entered directly: the chain is then completed and the head's plain dispatch cell used.
    fn lazy_rec_jump(&mut self, rec_cell: u64, new_frame: bool) {
        self.lazy_rec_jump_open(rec_cell, new_frame, None);
    }

    fn lazy_rec_jump_open(&mut self, rec_cell: u64, new_frame: bool, open_top: Option<i32>) {
        let fb = self.label();
        if self.env.dj & 2 != 0 {
            // Section 187AV (`dj` bit 1): the run time overwrites the first instruction of this sequence with a `jmp rel32` to the inner entry the cell holds
            // (`cache::HeadData::dj_resync`) and writes it back while the cell holds 0
            let site = self.label();
            self.bind(site);
            // Section 201BJ (`nfroot`): a push that proves the tags of its new frame may jump to the second inner entry of the head's root
            let facts = if new_frame && self.env.nfroot & 1 != 0 {
                self.push_facts
            } else {
                0
            };
            self.dj_sites.push(DjAt {
                label: site,
                kind: if facts != 0 {
                    DjKind::RecF
                } else {
                    DjKind::Rec
                },
                cell: rec_cell,
                facts,
            });
        }
        self.push(Op::Mov(7, rec_cell));
        self.ld(7, W::B8, rm(7, 0));
        if !mutants::active("lazy_rec_cell_nozero") {
            self.br(Cc::Eq, 7, Src::Imm(0), fb);
        }
        self.push(Op::JmpR(7));
        self.bind(fb);
        // E6 (`dlink` bit 1): the inner entry continues with the budget register; this path leaves (the leave block, then a dispatch cell), so the word is
        // stored here
        if self.rec_vb_kept() && !mutants::active("dlink_vb_fb_nostore") {
            if let Some(r) = self.env.budget_reg {
                self.st(
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                    Src::V(r),
                );
            }
        }
        let plain = rec_cell - head_off::REC as u64 + head_off::CELL as u64;
        self.push(Op::Mov(7, plain));
        self.ld(6, W::B8, rm(7, 0));
        self.emit_lazy_leave_jump(new_frame, open_top);
    }

    /// P-M3: the guards of the native `RETURN1` (in front of the budget charge `i` of the start of the trace; failures
    /// exit through that instruction's snapshot, the state at the start): the frame was called for exactly one result, and its caller is suspended at a continuation head.
    fn rec_ret_guards(&mut self, i: usize, _rr: RecRet) -> Result<(), AsmError> {
        let x = self.guard_label(i)?;
        let ciw = |o: usize| M {
            base: Base::Ci,
            off: o as i32,
        };
        if self.env.rec_nsites == 0 && !self.env.rec_foreign {
            return incons("a native return without continuation heads");
        }
        // BUNDLE-E: the guards use V1..V3 as scratch. At the start of a root trace every register is free, but a frameful side trace
        // (S1) loads the function slots of its virtual frames *before* its first budget charge, and the start snapshot that the
        // failing guards exit through restores those slots from the registers: clobbered, they write `ci.previous` (a `CallInfo`
        // address) into a function slot. Registers a value of an earlier instruction was computed into are saved around the guards.
        let mut saved: Vec<(V, u16)> = Vec::new();
        // T4: at the end of the trace (the placeholder guard) only the values of its snapshot and of the writeback are live
        let late = i + 1 == self.ir.ins.len();
        let snap = aux_snap(self.ir.ins[i].aux) as usize;
        // Writeback (`store_slot`) never clobbers V1..V3, so a late return whose writeback values live outside V1..V3 can fuse
        // its guards straight into the per-site / foreign tails (keeping V1 = previous, V2 = savedpc across writeback).
        let wb_clob_free = self.al.end_locs.iter().all(|l| !matches!(l, Loc::G(1..=3)));
        let can_fuse = late
            && wb_clob_free
            && self.env.rec_fuse
            && self.env.side.is_none_or(|sd| sd.link_cell == 0)
            && !mutants::active("rec_ret_site_unchecked");
        // Section 79.6 (`retremat`): a register late return guards clobber that is not needed by writeback and whose value is a
        // pointer constant or the payload of an unmodified `SLOAD` is not saved: the failure path materialises it again.
        let remat_ok = late
            && !mutants::active("rec_ret_site_unchecked")
            && self.env.ret_remat
            && self.ir.segs.is_empty()
            && self.ir.carry.is_empty()
            && self.ir.carry_in.is_empty();
        let mut remat: Vec<(V, Ref)> = Vec::new();
        for (k, r) in [1u8, 2, 3].into_iter().enumerate() {
            let in_wb = late && self.al.end_locs.contains(&Loc::G(r));
            let live = if late {
                in_wb
                    || self
                        .al
                        .snap_locs
                        .get(snap)
                        .is_some_and(|v| v.contains(&Loc::G(r)))
            } else {
                self.al.ins[..i].iter().any(|a| a.dst == Loc::G(r))
            };
            if live && remat_ok && !in_wb {
                if let Some(x) = self.remat_ref(snap, r) {
                    remat.push((r, x));
                    continue;
                }
            }
            if live && !mutants::active("rec_ret_regs_unsaved") {
                let slot = self.ext_slot(4 + k as u16);
                self.st(W::B8, spill_m(slot), Src::V(r));
                saved.push((r, slot));
            }
        }
        let need_tramp = !saved.is_empty() || !remat.is_empty();
        self.rf_remat = remat;
        // (without saved/remat registers the guards fail straight to the exit; with them, through a trampoline that restores them)
        let fail = if !need_tramp { x } else { self.label() };
        self.ld(1, W::B8, ciw(ci::PREVIOUS));
        let fuse = can_fuse && (!need_tramp || self.env.rec_fuse_saved);
        if fuse && self.env.lazy && !mutants::active("lazy_ret_root_unchecked") {
            // Section 75 (`retfuse`): the root test decides the tail too: a frame above the region root returns through a tail without the
            // root test and the root's bookkeeping; the root frame (callstatus tests first) through the full one
            let nr = self.label();
            self.push(Op::Lea(3, ciw(0)));
            self.push(Op::BrMR {
                cc: Cc::Ne,
                m: Self::lroot_m(),
                src: 3,
                to: nr,
            });
            self.ld(3, W::B4, ciw(ci::CALLSTATUS));
            self.push(Op::And(3, Src::Imm(ci::CIST_FRESH as i32)));
            self.br(Cc::Ne, 3, Src::Imm(0), fail);
            self.ld(3, W::B4, rm(1, ci::CALLSTATUS as i32));
            self.push(Op::And(3, Src::Imm(ci::CIST_C as i32)));
            self.br(Cc::Ne, 3, Src::Imm(0), fail);
            let n = usize::from(self.env.rec_nsites);
            let root_l: Vec<L> = (0..n).map(|_| self.label()).collect();
            let nr_l: Vec<L> = (0..n).map(|_| self.label()).collect();
            // (mutant: the root frame returns through the tails of the frames above it)
            let root_to = if mutants::active("retfuse_root_as_nonroot") {
                nr_l.clone()
            } else {
                root_l.clone()
            };
            for (dst, rl) in [(&root_to, false), (&nr_l, true)] {
                if rl {
                    self.bind(nr);
                }
                self.ld(2, W::B8, rm(1, ci::SAVEDPC as i32));
                for (k, &l) in dst.iter().enumerate() {
                    self.push(Op::Mov(3, self.env.rec_sites[k].0));
                    self.br(Cc::Eq, 2, Src::V(3), l);
                }
                self.push(Op::Jmp(fail));
            }
            self.rf_sites = root_l;
            self.rf_nr = nr_l;
            if need_tramp {
                self.rf_tramp = Some((saved, fail, x));
            }
            return Ok(());
        }
        if self.env.lazy {
            // BUNDLE-K L1: a frame above the region root was pushed natively by a self-call (never `CIST_FRESH`, its caller a Lua frame): no
            // callstatus tests, and its fields are not complete anyway. The root frame itself (complete, maybe called from C) gets the eager tests.
            let lazy_ok = self.label();
            self.push(Op::Lea(3, ciw(0)));
            if mutants::active("lazy_ret_root_unchecked") {
                // (mutant: the root frame takes the lazy path, without the callstatus tests)
                self.push(Op::Jmp(lazy_ok));
            } else {
                self.push(Op::BrMR {
                    cc: Cc::Ne,
                    m: Self::lroot_m(),
                    src: 3,
                    to: lazy_ok,
                });
            }
            self.ld(3, W::B4, ciw(ci::CALLSTATUS));
            self.push(Op::And(3, Src::Imm(ci::CIST_FRESH as i32)));
            self.br(Cc::Ne, 3, Src::Imm(0), fail);
            self.ld(3, W::B4, rm(1, ci::CALLSTATUS as i32));
            self.push(Op::And(3, Src::Imm(ci::CIST_C as i32)));
            self.br(Cc::Ne, 3, Src::Imm(0), fail);
            self.bind(lazy_ok);
        } else if !mutants::active("rec_ret_cframe_skip") {
            // R2 (a latent P-M3 hole): the returning frame must not be `CIST_FRESH` (called by `ccall`: its return leaves `luaV_execute`)
            // and its caller must be a Lua frame: the `savedpc` of a C frame is not maintained (a reused `CallInfo` node keeps the one of
            // the Lua frame it held before, which can be exactly a continuation site: `pcall(fib, n)` after deep `fib` calls)
            self.ld(3, W::B4, ciw(ci::CALLSTATUS));
            self.push(Op::And(3, Src::Imm(ci::CIST_FRESH as i32)));
            self.br(Cc::Ne, 3, Src::Imm(0), fail);
            self.ld(3, W::B4, rm(1, ci::CALLSTATUS as i32));
            self.push(Op::And(3, Src::Imm(ci::CIST_C as i32)));
            self.br(Cc::Ne, 3, Src::Imm(0), fail);
        }
        self.ld(2, W::B8, rm(1, ci::SAVEDPC as i32));
        // Section 75 (`retfuse`): at the end of the trace, dispatch from the guards' site chain straight to one tail per site (plus
        // the foreign-return tail when `rec_foreign` is active), keeping `V1` = `previous` and `V2` = `savedpc` across writeback.
        if fuse {
            let n = usize::from(self.env.rec_nsites);
            let labels: Vec<L> = (0..n).map(|_| self.label()).collect();
            if self.env.rec_foreign {
                RECX_FOREIGN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let foreign_chk = self.label();
                if n == 1 {
                    self.push(Op::Mov(3, self.env.rec_sites[0].0));
                    self.br(Cc::Ne, 2, Src::V(3), foreign_chk);
                    // falls through straight into `labels[0]` at the start of `rec_ret_tail`
                } else if n > 1 {
                    for (k, &l) in labels.iter().enumerate() {
                        self.push(Op::Mov(3, self.env.rec_sites[k].0));
                        self.br(Cc::Eq, 2, Src::V(3), l);
                    }
                    self.push(Op::Jmp(foreign_chk));
                }
                self.rf_sites = labels;
                self.rf_foreign = Some((foreign_chk, _rr, fail));
            } else {
                if n == 1 {
                    self.push(Op::Mov(3, self.env.rec_sites[0].0));
                    self.br(Cc::Ne, 2, Src::V(3), fail);
                    // falls through straight into `labels[0]` at the start of `rec_ret_tail`
                } else {
                    for (k, &l) in labels.iter().enumerate() {
                        self.push(Op::Mov(3, self.env.rec_sites[k].0));
                        self.br(Cc::Eq, 2, Src::V(3), l);
                    }
                    self.push(Op::Jmp(fail));
                }
                self.rf_sites = labels;
            }
            if need_tramp {
                self.rf_tramp = Some((saved, fail, x));
            }
            return Ok(());
        }
        if self.env.rec_foreign {
            // Section 111B.6 (`recx` bit 5): the caller need not be one of the family's continuation sites: any Lua frame (tested above)
            // that called this frame for the returned number of results (or for all of them, unless the result is a nil fill) takes
            // the return; `rec_ret_tail_one` resumes a caller that is no site the way tier 1's `RETURN` does. The returning frame's
            // `callstatus` under `RETF`'s mask is the wanted count + 1 and nothing else: not `CIST_FRESH`, no metamethod, hook or
            // close state. MUTANT `recx_foreign_cs_any`: the count is not compared.
            RECX_FOREIGN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let ok = self.label();
            // (a continuation site of the family needs no more than before: its `CALL` wants this count)
            for k in 0..usize::from(self.env.rec_nsites) {
                self.push(Op::Mov(3, self.env.rec_sites[k].0));
                self.br(Cc::Eq, 2, Src::V(3), ok);
            }
            if !mutants::active("recx_foreign_cs_any") {
                self.ld(3, W::B4, ciw(ci::CALLSTATUS));
                self.push(Op::And(3, Src::Imm(RETF_CS_MASK as i32)));
                if !_rr.fill {
                    self.br(Cc::Eq, 3, Src::Imm(0), ok);
                }
                self.br(Cc::Ne, 3, Src::Imm(_rr.c as i32), fail);
            }
            self.bind(ok);
        } else if !mutants::active("rec_ret_site_unchecked") {
            let ok = self.label();
            for k in 0..usize::from(self.env.rec_nsites) {
                self.push(Op::Mov(3, self.env.rec_sites[k].0));
                self.br(Cc::Eq, 2, Src::V(3), ok);
            }
            self.push(Op::Jmp(fail));
            self.bind(ok);
        }
        if need_tramp {
            if late {
                // On the success path only registers read by writeback are live; emit the failure trampoline after `rec_ret_tail`.
                for &(r, slot) in &saved {
                    if self.al.end_locs.contains(&Loc::G(r)) {
                        self.ld(r, W::B8, spill_m(slot));
                    }
                }
                self.rf_tramp = Some((saved, fail, x));
            } else {
                debug_assert!(self.rf_remat.is_empty());
                let done = self.label();
                for &(r, slot) in &saved {
                    self.ld(r, W::B8, spill_m(slot));
                }
                self.push(Op::Jmp(done));
                self.bind(fail);
                for &(r, slot) in &saved {
                    self.ld(r, W::B8, spill_m(slot));
                }
                self.push(Op::Jmp(x));
                self.bind(done);
            }
        }
        Ok(())
    }

    fn rec_ret_fused(&self) -> bool {
        !self.rf_sites.is_empty() || self.rf_foreign.is_some()
    }

    /// Emits the deferred failure trampoline of late return guards (restoring saved and rematerialised registers before jumping to `x`).
    fn emit_rf_tramp(&mut self) {
        let Some((saved, fail, x)) = self.rf_tramp.take() else {
            return;
        };
        self.bind(fail);
        for &(r, slot) in &saved {
            self.ld(r, W::B8, spill_m(slot));
        }
        // Section 79.6 (`retremat`): the rematerialised registers (exact state at the exit, TR3).
        for (r, rx) in std::mem::take(&mut self.rf_remat) {
            let ins = self.ir.at(rx);
            if ins.op == TOp::Kptr {
                let b = self.kbits_of(ins.a);
                self.push(Op::Mov(r, b));
            } else if matches!(ins.t, Ty::Nil | Ty::False | Ty::True) {
                self.push(Op::Mov(r, 0));
            } else {
                self.ld(r, W::B8, fm(ins.a, 8));
            }
        }
        self.push(Op::Jmp(x));
    }

    /// Section 79.6 (`retremat`): the value in register `r` at snapshot `snap`, when it can be materialised again at the end of the trace: a `KPTR`,
    /// or an `SLOAD` of a stack slot that nothing writes before the end (no `SSTORE`, no `USTORE`, not carried; the callers exclude carrying traces).
    fn remat_ref(&self, snap: usize, r: V) -> Option<Ref> {
        let locs = self.al.snap_locs.get(snap)?;
        let ents = self.ir.snap_entries(snap as u32);
        let k = locs.iter().position(|l| *l == Loc::G(r))?;
        let x = ents.get(k)?.r;
        if !TraceIr::is_ins(x) {
            return None;
        }
        let ins = self.ir.at(x);
        match ins.op {
            TOp::Kptr => Some(x),
            TOp::Sload
                if ins.a != u16::MAX
                    && aux_bits(ins.aux) & SLOAD_CARRIED == 0
                    && !self.ir.ins.iter().any(|j| {
                        (j.op == TOp::Sstore && j.aux as u16 == ins.a) || j.op == TOp::Ustore
                    }) =>
            {
                Some(x)
            }
            _ => None,
        }
    }

    fn emit_ret_writeback(&mut self, writeback: &[SnapEntry]) -> Result<(), AsmError> {
        if !mutants::active("rolled_no_writeback") {
            for (k, e) in writeback.iter().enumerate() {
                self.store_slot(e.slot, e.r, self.al.end_locs[k])?;
            }
        }
        Ok(())
    }

    /// P-M3: the native `RETURN1` after the result was stored into the function slot: pops the frame as tier 1's
    /// `RETURN1` does (`thread.top = func + 1`, `thread.ci = previous`, the pinned registers of the caller) and continues at
    /// the dispatch cell of the continuation head the caller is suspended at.
    fn rec_ret_tail(&mut self, n: u8, writeback: &[SnapEntry]) -> Result<(), AsmError> {
        if !self.rec_ret_fused() {
            self.rec_ret_tail_one(n, RetSite::Any, false)?;
            self.emit_rf_tramp();
            return Ok(());
        }
        // Section 75 (`retfuse`): one tail per site (plus foreign tail when `rec_foreign`), entered from the guards with `V1` / `V2` loaded
        let labels = std::mem::take(&mut self.rf_sites);
        let nr = std::mem::take(&mut self.rf_nr);
        let foreign = self.rf_foreign.take();
        for (set, above) in [(labels, false), (nr, true)] {
            for (k, l) in set.into_iter().enumerate() {
                self.bind(l);
                self.emit_ret_writeback(writeback)?;
                // (mutant: the tail of site `k` pops to the frame and cell of the next site)
                let k = if mutants::active("retfuse_site_next") {
                    (k + 1) % usize::from(self.env.rec_nsites)
                } else {
                    k
                };
                self.rec_ret_tail_one(n, RetSite::Site(k), above)?;
            }
        }
        if let Some((foreign_chk, rr, fail)) = foreign {
            self.bind(foreign_chk);
            if !mutants::active("recx_foreign_cs_any") {
                let ciw = |o: usize| M {
                    base: Base::Ci,
                    off: o as i32,
                };
                let f_ok = self.label();
                self.ld(3, W::B4, ciw(ci::CALLSTATUS));
                self.push(Op::And(3, Src::Imm(RETF_CS_MASK as i32)));
                if !rr.fill {
                    self.br(Cc::Eq, 3, Src::Imm(0), f_ok);
                }
                self.br(Cc::Ne, 3, Src::Imm(rr.c as i32), fail);
                self.bind(f_ok);
            }
            self.emit_ret_writeback(writeback)?;
            self.rec_ret_tail_one(n, RetSite::Foreign, false)?;
        }
        self.emit_rf_tramp();
        Ok(())
    }

    /// The native return's tail (see [`Cx::rec_ret_tail`]); `target`: `Site(k)` or `Foreign` when fused (`V1` = `previous` and
    /// `V2` = its `savedpc` are already loaded, no site compare), or `Any` when unfused.
    /// `above`: the returning frame is known to be above the region root of a lazy family (no root test, no root bookkeeping).
    fn rec_ret_tail_one(&mut self, n: u8, target: RetSite, above: bool) -> Result<(), AsmError> {
        let ciw = |o: usize| M {
            base: Base::Ci,
            off: o as i32,
        };
        let thw = |o: usize| M {
            base: Base::Thread,
            off: o as i32,
        };
        let lazy = self.env.lazy;
        if target == RetSite::Any {
            self.ld(1, W::B8, ciw(ci::PREVIOUS));
            self.ld(2, W::B8, rm(1, ci::SAVEDPC as i32));
        }
        if !lazy {
            self.ld(3, W::B8, ciw(ci::FUNC));
            let top_n = if mutants::active("rec_ret_top_off") {
                i32::from(n) + 1
            } else {
                i32::from(n)
            };
            self.push(Op::Add(3, Src::Imm(top_n)));
            self.st(W::B8, thw(thr::TOP), Src::V(3));
            self.st(W::B8, thw(thr::CI), Src::V(1));
        } else if !above {
            // the root frame returns into its (complete) caller, which becomes the root: the thread follows it as in the eager protocol
            let lz = self.label();
            self.push(Op::Lea(4, ciw(0)));
            self.push(Op::BrMR {
                cc: Cc::Ne,
                m: Self::lroot_m(),
                src: 4,
                to: lz,
            });
            self.ld(3, W::B8, ciw(ci::FUNC));
            self.push(Op::Add(3, Src::Imm(i32::from(n))));
            self.st(W::B8, thw(thr::TOP), Src::V(3));
            self.st(W::B8, thw(thr::CI), Src::V(1));
            if !mutants::active("lazy_ret_root_stale") {
                self.st(W::B8, Self::lroot_m(), Src::V(1));
            }
            let un = self
                .env
                .idfold_uv
                .filter(|_| !mutants::active("idfold_rootret_inner"));
            let mk = self
                .env
                .midfold_kidx
                .filter(|_| !mutants::active("midfold_rootret_inner"));
            if un.is_some() || mk.is_some() {
                // E2: the region root returns into its caller, which was suspended while code outside the region ran (it may run another closure
                // of the prototype, whose self upvalue may have changed, and the root's result is stored into one of its registers): the caller,
                // the new root, gets the region check of the outer entry in line; when it holds, the return continues at the inner entry as before,
                // else through the continuation head's plain dispatch cell, an outer entry (the leave block's fast path: the caller is the root)
                self.push(Op::SetCi(1));
                if let Some(r) = self.env.budget_reg {
                    self.st(
                        W::B4,
                        M {
                            base: Base::Cnt,
                            off: 0,
                        },
                        Src::V(r),
                    );
                }
                let ns = usize::from(self.env.rec_nsites);
                for k in 0..ns {
                    if matches!(target, RetSite::Site(o) if o != k) {
                        continue;
                    }
                    let (site, cell, a) = self.env.rec_sites[k];
                    let next = self.label();
                    if k + 1 < ns && target == RetSite::Any {
                        self.push(Op::Mov(3, site));
                        self.br(Cc::Ne, 2, Src::V(3), next);
                    }
                    self.push(Op::AddFrame(-(i32::from(a) + 1) * 16));
                    let outer = self.label();
                    if let Some(un) = un {
                        self.idfold_check(un, outer);
                    }
                    if let Some(k) = mk {
                        // E5: the caller's receiver gets the method check (the helper clobbers the budget register: reloaded from the word
                        // stored above, the inner entry charges it in the register)
                        self.midfold_check_ret(k, outer);
                        if let Some(r) = self.env.budget_reg {
                            self.ld(
                                r,
                                W::B4,
                                M {
                                    base: Base::Cnt,
                                    off: 0,
                                },
                            );
                        }
                    }
                    let open_top = (self.env.rec_open_mask & (1u16 << k) != 0)
                        .then_some(i32::from(a) + 1 + i32::from(n));
                    self.lazy_rec_jump_open(cell, false, open_top);
                    self.bind(outer);
                    let plain = cell - head_off::REC as u64 + head_off::CELL as u64;
                    self.push(Op::Mov(7, plain));
                    self.ld(6, W::B8, rm(7, 0));
                    self.emit_lazy_leave_jump(false, open_top);
                    self.bind(next);
                }
            }
            self.bind(lz);
        }
        self.push(Op::SetCi(1));
        if let (Some(r), false) = (self.env.budget_reg, lazy && self.rec_vb_kept()) {
            self.st(
                W::B4,
                M {
                    base: Base::Cnt,
                    off: 0,
                },
                Src::V(r),
            );
        }
        let nsites = usize::from(self.env.rec_nsites);
        if target != RetSite::Foreign {
            for k in 0..nsites {
                if matches!(target, RetSite::Site(o) if o != k) {
                    continue;
                }
                let (site, cell, a) = self.env.rec_sites[k];
                let next = self.label();
                if (k + 1 < nsites || self.env.rec_foreign) && target == RetSite::Any {
                    self.push(Op::Mov(3, site));
                    self.br(Cc::Ne, 2, Src::V(3), next);
                }
                // the caller's frame base: the returning frame sits `A + 1` slots above it (its function slot is the caller's
                // register `A` of the `CALL` the caller is suspended after)
                let up = if mutants::active("rec_ret_base_off") {
                    i32::from(a) + 2
                } else {
                    i32::from(a) + 1
                };
                self.push(Op::AddFrame(-up * 16));
                if lazy {
                    let open_top = (self.env.rec_open_mask & (1u16 << k) != 0)
                        .then_some(i32::from(a) + 1 + i32::from(n));
                    self.lazy_rec_jump_open(cell, false, open_top);
                } else {
                    self.push(Op::Mov(7, cell));
                    self.ld(7, W::B8, rm(7, 0));
                    self.push(Op::JmpR(7));
                }
                self.bind(next);
            }
        }
        if self.env.rec_foreign && matches!(target, RetSite::Any | RetSite::Foreign) {
            self.rec_foreign_tail();
        }
        Ok(())
    }

    /// Section 111B.6 (`recx` bit 5): the caller of the popped frame is no continuation site of the family (`V1` = the caller, now the
    /// current `CallInfo`; `V2` = its `savedpc`; the result is stored, `thread.ci` / `thread.top` are the caller's, the budget word is in
    /// memory): what tier 1's `ret_tail` does: the caller's closure, its prototype's compiled-code descriptor, the resume entry of the
    /// `savedpc`, then the jump with the caller's frame base and constants. No descriptor or no resume entry there: leave compiled code
    /// with `FrameChanged` (the interpreter continues the caller). MUTANT `recx_foreign_k_stale`: the constants register is not reloaded.
    fn rec_foreign_tail(&mut self) {
        use crate::lower::calls::{HDR_BASE_M1, HDR_RESUME, RESUME_MM_ONLY};
        use rn_core::jit_layout::proto;
        static CODE_PTR: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
        let code_ptr =
            *CODE_PTR.get_or_init(|| rn_core::jit_layout::proto_layout_probe().code_ptr as i32);
        let fc = self.label();
        self.ld(3, W::B8, rm(1, ci::FUNC as i32));
        self.push(Op::Shl(3, 4));
        self.ld(
            4,
            W::B8,
            M {
                base: Base::Thread,
                off: self.env.stack_off,
            },
        );
        self.push(Op::Add(4, Src::V(3))); // &stack[caller.func]
        self.ld(5, W::B8, rm(4, 8)); // its closure
        self.ld(5, W::B8, rm(5, lclosure::PROTO as i32));
        self.ld(6, W::B8, rm(5, proto::JIT as i32));
        self.br(Cc::Le, 6, Src::Imm(1), fc);
        self.ld(0, W::B8, rm(5, code_ptr));
        self.push(Op::Sub(2, Src::V(0))); // byte offset of the resume pc
        self.ld(0, W::B8, rm(6, HDR_RESUME));
        self.push(Op::Add(0, Src::V(2)));
        self.ld(0, W::B4, rm(0, 0)); // native offset + 1 (0 = not a re-entry point)
        self.br(Cc::Eq, 0, Src::Imm(0), fc);
        // (an entry that only the metamethod return uses is no re-entry point of a plain return)
        self.push(Op::MovR(2, 0));
        self.push(Op::And(2, Src::Imm(RESUME_MM_ONLY as i32)));
        self.br(Cc::Ne, 2, Src::Imm(0), fc);
        self.ld(2, W::B8, rm(6, HDR_BASE_M1));
        self.push(Op::Add(0, Src::V(2)));
        self.ld(3, W::B8, rm(1, ci::KCACHE as i32));
        self.push(Op::Lea(4, rm(4, 16)));
        self.push(Op::SetFrame(4));
        if !mutants::active("recx_foreign_k_stale") {
            self.push(Op::SetK(3));
        }
        self.push(Op::JmpR(0));
        self.bind(fc);
        self.push(Op::Ret(rn_core::jit_hooks::JitExit::FrameChanged as u32));
    }

    /// N2b: `RETF` (see [`TOp::Retf`]): the guards of the caller's identity (exits through the snapshot of the `RETURN`, with the registers
    /// and frame of the returning frame intact), then the native pop: `thread.ci = r13 = C`, `rbx -= 16 * (A + 1)`, `r14 = C.kcache`.
    /// Scratch: `V1` (`C`), `V2`, `V7`; the allocator excludes `V1` / `V2` from the trace (`ra::op_clobbers`).
    fn retf(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        if self.env.lazy {
            return self.retf_lazy(i);
        }
        if self.ir.loop_at.is_some() || self.ir.rec_call.is_some() || self.ir.rec_ret.is_some() {
            return incons("RETF in a lazy, looping or native-push/pop trace");
        }
        if self.al.uses_gpr(1) || self.al.uses_gpr(2) || self.al.uses_gpr(10) {
            return incons("RETF in a trace that allocated V1 / V2 / V10");
        }
        let x = self.guard_label(i)?;
        let ciw = |o: usize| M {
            base: Base::Ci,
            off: o as i32,
        };
        let thw = |o: usize| M {
            base: Base::Thread,
            off: o as i32,
        };
        let bits = aux_bits(ins.aux);
        self.ld(1, W::B8, ciw(ci::PREVIOUS));
        if !mutants::active("retf_callstatus_unchecked") {
            // the returning frame: called for `nresults + 1` results by a Lua instruction of this very interpreter loop (no `CIST_FRESH`,
            // no run-in-place metamethod, no hook / close state); `CIST_TAIL` and `CIST_JIT` are not compared
            self.ld(2, W::B4, ciw(ci::CALLSTATUS));
            self.push(Op::And(2, Src::Imm(RETF_CS_MASK as i32)));
            self.br(Cc::Ne, 2, Src::Imm((bits & 0xFF) as i32), x);
        }
        if !mutants::active("retf_cframe_unchecked") {
            // (the `savedpc` of a C frame is not maintained: a reused node keeps the one of the Lua frame it held before)
            self.ld(2, W::B4, rm(1, ci::CALLSTATUS as i32));
            self.push(Op::And(2, Src::Imm(ci::CIST_C as i32)));
            self.br(Cc::Ne, 2, Src::Imm(0), x);
        }
        if !mutants::active("retf_site_unchecked") {
            // the caller is suspended after the `CALL` the trace recorded (its proto is the constant's, a trace dependency)
            self.ld(2, W::B8, rm(1, ci::SAVEDPC as i32));
            let site = self.kbits_of(ins.a);
            self.push(Op::Mov(7, site));
            self.br(Cc::Ne, 2, Src::V(7), x);
        }
        if bits & RETF_K != 0 && !mutants::active("retf_k_unchecked") {
            // `luaF_close` must be a no-op: no registered to-be-closed variable, no open upvalue at or above the frame base (as tier 1's RETURN)
            self.ld(2, W::B8, thw(thr::TBC_LEN));
            self.br(Cc::Ne, 2, Src::Imm(0), x);
            let nc = self.label();
            self.ld(2, W::B8, thw(thr::OPENUPVAL));
            self.br(Cc::Eq, 2, Src::Imm(0), nc);
            self.ld(2, W::B8, rm(2, rn_core::jit_layout::upval::V as i32));
            self.push(Op::Lea(
                7,
                M {
                    base: Base::Frame,
                    off: 0,
                },
            ));
            self.br(Cc::Ge, 2, Src::V(7), x);
            self.bind(nc);
        }
        // ---- the pop ----
        if !mutants::active("retf_no_ci_store") {
            self.st(W::B8, thw(thr::CI), Src::V(1)); // (eager protocol: `thread.ci == r13` for helpers and exits)
        }
        if !mutants::active("retf_ci_stays") {
            self.push(Op::SetCi(1));
        }
        let up = if mutants::active("retf_shift_off") {
            i32::from(ins.b) + 1
        } else {
            i32::from(ins.b)
        };
        self.push(Op::AddFrame(-up * 16));
        if !mutants::active("retf_no_reloadk") {
            self.ld(2, W::B8, ciw(ci::KCACHE)); // (r13 = C now)
            self.push(Op::SetK(2));
        }
        Ok(())
    }

    /// Section 89.1 (`lzretf`): `RETF` in a trace of a lazy-aware family. The returning frame `F` (`r13`) must lie above the region root: then a
    /// native self-call of the family pushed it in this region from its caller `C`, a Lua frame of the region (the root or a lazy frame), for the
    /// family's one result count (`lazy_cs`), and `F`'s own fields are not complete (no callstatus tests, as the lazy native return). The region
    /// root itself exits (its caller is outside the region: it may have run foreign code, and it would become the root). `C` must be suspended at
    /// the recorded `CALL` (`savedpc`, which the lazy push wrote: the prototype is the site's, a dependency). The pop: `r13 = C`, `rbx -= 16 *
    /// (A + 1)`; `thread.ci` is completed at the leave (lazy protocol); `r14` stays (the same prototype's constants).
    fn retf_lazy(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        if self.ir.loop_at.is_some() {
            return incons("lazy RETF in a looping trace");
        }
        if self.ir.rec_ret.is_some() && !self.env.rec_late {
            // (the native return's guards would run in front of the first charge, on the entry frame)
            return incons("lazy RETF with early native-return guards (t4 bit 0 off)");
        }
        if self.al.uses_gpr(1) || self.al.uses_gpr(2) || self.al.uses_gpr(10) {
            return incons("RETF in a trace that allocated V1 / V2 / V10");
        }
        let x = self.guard_label(i)?;
        let ciw = |o: usize| M {
            base: Base::Ci,
            off: o as i32,
        };
        let thw = |o: usize| M {
            base: Base::Thread,
            off: o as i32,
        };
        let bits = aux_bits(ins.aux);
        self.ld(1, W::B8, ciw(ci::PREVIOUS));
        // (`lzretf` bit 2: a caller suspended at another continuation site of a call that wants no result takes the native return there instead
        // of the exit)
        let alt = if self.env.lzretf_alt
            && bits & 0xFF == 1
            && bits & RETF_K == 0
            && self.env.rec_nsites > 0
        {
            Some(self.label())
        } else {
            None
        };
        if !mutants::active("retf_site_unchecked") {
            self.ld(2, W::B8, rm(1, ci::SAVEDPC as i32));
            let site = self.kbits_of(ins.a);
            self.push(Op::Mov(7, site));
            self.br(Cc::Ne, 2, Src::V(7), alt.unwrap_or(x));
        }
        if let Some(l) = alt {
            self.lzretf_alts.push((l, x, i, self.kbits_of(ins.a)));
        }
        if bits & RETF_K != 0 && !mutants::active("retf_k_unchecked") {
            self.ld(2, W::B8, thw(thr::TBC_LEN));
            self.br(Cc::Ne, 2, Src::Imm(0), x);
            let nc = self.label();
            self.ld(2, W::B8, thw(thr::OPENUPVAL));
            self.br(Cc::Eq, 2, Src::Imm(0), nc);
            self.ld(2, W::B8, rm(2, rn_core::jit_layout::upval::V as i32));
            self.push(Op::Lea(
                7,
                M {
                    base: Base::Frame,
                    off: 0,
                },
            ));
            self.br(Cc::Ge, 2, Src::V(7), x);
            self.bind(nc);
        }
        if !mutants::active("retf_ci_stays") {
            self.push(Op::SetCi(1));
        }
        let up = if mutants::active("retf_shift_off") {
            i32::from(ins.b) + 1
        } else {
            i32::from(ins.b)
        };
        self.push(Op::AddFrame(-up * 16));
        Ok(())
    }

    /// Section 89.1 (`lzretf` bit 2): the out-of-line native returns of lazy `RETF`s whose caller is suspended at another continuation site
    /// (`V1` = the caller, `V2` = its `savedpc`): the frame returns as the native `RETURN0` of a frame above the region root does (the `LROOT`
    /// test passed; the call wants no result, so nothing is written back; the returning frame's registers are dead), after the refund of the
    /// path not run (the snapshot's, as its exit would add). No other site: the exit.
    fn lzretf_alt_tails(&mut self) {
        for (l, x, i, site) in std::mem::take(&mut self.lzretf_alts) {
            self.bind(l);
            let snap = aux_snap(self.ir.ins[i].aux) as usize;
            // (the `RETURN` itself runs: the refund is the one of the first snapshot behind the pop, the path after the `RETURN`; without one,
            // the `RETURN`'s charge of 1)
            // (section 98.1: the refund of the steps after the `RETURN` exactly, `TraceIr::seg_refund`; the first snapshot behind the pop
            // also subtracted the steps up to its own pc and the landing label of the recorded site's continuation)
            let seg = self.ir.snaps[snap].seg;
            let after = match self.ir.seg_refund.get(usize::from(seg)) {
                Some(&r) if !mutants::active("lzretf_alt_snap_refund") => r,
                _ => self.ir.snaps[snap + 1..]
                    .iter()
                    .find(|s| s.seg > seg)
                    .map_or(self.ir.snaps[snap].refund - 1, |s| s.refund),
            };
            let refund = after + i32::from(mutants::active("lzretf_alt_refund_off"));
            let n = usize::from(self.env.rec_nsites);
            for k in 0..n {
                let (s, cell, a) = self.env.rec_sites[k];
                if s == site {
                    continue;
                }
                let next = self.label();
                self.push(Op::Mov(7, s));
                self.br(Cc::Ne, 2, Src::V(7), next);
                match self.env.budget_reg {
                    Some(r) => {
                        if refund != 0 {
                            self.push(Op::Add(r, Src::Imm(refund)));
                        }
                    }
                    None => {
                        let cnt = M {
                            base: Base::Cnt,
                            off: 0,
                        };
                        self.ld(7, W::B4, cnt);
                        self.push(Op::Add(7, Src::Imm(refund)));
                        self.st(W::B4, cnt, Src::V(7));
                    }
                }
                self.push(Op::SetCi(1));
                if let (Some(r), false) = (self.env.budget_reg, self.rec_vb_kept()) {
                    self.st(
                        W::B4,
                        M {
                            base: Base::Cnt,
                            off: 0,
                        },
                        Src::V(r),
                    );
                }
                self.push(Op::AddFrame(-(i32::from(a) + 1) * 16));
                self.lazy_rec_jump(cell, false);
                self.bind(next);
            }
            self.push(Op::Jmp(x));
        }
    }

    /// Section 89.1 (`lzretf`, [`TOp::Lroot`]): exits when the running frame is the region root (`r13 == lazy_root`). Scratch `V2`.
    fn lroot_guard(&mut self, i: usize) -> Result<(), AsmError> {
        if !self.env.lazy {
            return incons("LROOT outside a lazy-aware trace");
        }
        let x = self.guard_label(i)?;
        if mutants::active("lzretf_root_pops") {
            // (mutant: the region root pops like a lazy frame)
            return Ok(());
        }
        self.push(Op::Lea(
            2,
            M {
                base: Base::Ci,
                off: 0,
            },
        ));
        self.push(Op::BrMR {
            cc: Cc::Eq,
            m: Self::lroot_m(),
            src: 2,
            to: x,
        });
        Ok(())
    }

    /// Section 86.1: `TAILF` (see [`TOp::Tailf`]): the function slot gets the callee, the running `CallInfo` (`r13`, the root frame after a
    /// `RETF`) gets the callee's `top`, `savedpc`, `kcache` and `CIST_TAIL`, `r14 = kcache`. The stack room for the callee's frame is part of
    /// the trace's extent (entry checks). Scratch: `V7`; `V10` is excluded from the trace around it (`ra::op_clobbers`).
    fn tailf(&mut self, i: usize, loc_a: Loc) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        if ins.aux == u32::MAX {
            // Self-tail-call of the exact same closure: base, func, top, and kcache are unchanged;
            // only set `CIST_TAIL` in `ci.callstatus` so stack tracebacks / `debug.getinfo` match.
            if !mutants::active("tailf_cist_tail_skip") {
                let ciw = |o: usize| M {
                    base: Base::Ci,
                    off: o as i32,
                };
                self.ld(7, W::B4, ciw(ci::CALLSTATUS));
                self.push(Op::Or(7, Src::Imm(ci::CIST_TAIL as i32)));
                self.st(W::B4, ciw(ci::CALLSTATUS), Src::V(7));
            }
            return Ok(());
        }
        if self.env.lazy
            || self.ir.loop_at.is_some()
            || self.ir.rec_call.is_some()
            || self.ir.rec_ret.is_some()
            || self.ir.segs.is_empty()
        {
            return incons("TAILF outside a segmented eager trace");
        }
        if self.al.uses_gpr(10) {
            return incons("TAILF in a trace that allocated V10");
        }
        let Some(KVal::Ptr(pk, PtrKind::Proto)) = self.ir.kval_opt(ins.b) else {
            return incons("TAILF without a proto constant");
        };
        // SAFETY: the proto is a dependency of the trace being assembled (registered by the recording step): alive.
        let p: &rn_core::func::Proto = unsafe { &*(pk as usize as *const rn_core::func::Proto) };
        let (code, kp) = (p.code_ptr() as u64, p.k_ptr() as u64);
        let ciw = |o: usize| M {
            base: Base::Ci,
            off: o as i32,
        };
        if !mutants::active("tailf_func_store_skip") {
            self.store_slot(FUNC_SLOT, ins.a, loc_a)?;
        }
        self.ld(7, W::B8, ciw(ci::FUNC));
        self.push(Op::Add(7, Src::Imm(ins.aux as i32 + 1)));
        self.st(W::B8, ciw(ci::TOP), Src::V(7)); // func + 1 + maxstacksize
        self.push(Op::Mov(7, code));
        self.st(W::B8, ciw(ci::SAVEDPC), Src::V(7));
        self.push(Op::Mov(7, kp));
        if !mutants::active("tailf_kcache_skip") {
            self.st(W::B8, ciw(ci::KCACHE), Src::V(7));
        }
        self.push(Op::SetK(7));
        if !mutants::active("tailf_cist_tail_skip") {
            self.ld(7, W::B4, ciw(ci::CALLSTATUS));
            self.push(Op::Or(7, Src::Imm(ci::CIST_TAIL as i32)));
            self.st(W::B4, ciw(ci::CALLSTATUS), Src::V(7));
        }
        Ok(())
    }

    /// TR6a / TR6b: stack room and spare `CallInfo` nodes of the running frame (failures jump to `fail`; `V0`, `V1`).
    /// R2: the room checks of a frameful side trace that needs more than its parent guarantees: in front of the first budget charge, behind the
    /// loads of the frames' function slots (the start snapshot restores them), failing through that snapshot (V0 and V1 may hold the loaded function
    /// slots the snapshot restores: they are saved around the checks). Nothing unless `env.side_room` and `i` is a `BUDGET`.
    fn side_room_block(&mut self, i: usize) -> Result<(), AsmError> {
        if !self.env.side_room
            || self.ir.ins[i].op != TOp::Budget
            || mutants::active("side_room_check_skip")
        {
            return Ok(());
        }
        let x = self.guard_label(i)?;
        let snap = aux_snap(self.ir.ins[i].aux) as usize;
        let (s0, s1) = if self.fal.ins.is_empty() {
            let live_g = |g: V| -> bool {
                !self.ir.carry_in.is_empty()
                    || self
                        .al
                        .snap_locs
                        .get(snap)
                        .is_some_and(|sl| sl.contains(&Loc::G(g)))
                    || (0..i).any(|k| {
                        self.al.ins[k].dst == Loc::G(g)
                            && !self.al.ins[k].has_stores()
                            && (i..self.ir.ins.len()).any(|j| {
                                let r = REF_BIAS + k as Ref;
                                self.ir.ins[j].a == r || self.ir.ins[j].b == r
                            })
                    })
            };
            (live_g(0), live_g(1))
        } else {
            (true, true)
        };
        if !s0 && !s1 {
            self.room_checks(x);
            return Ok(());
        }
        let (m0, m1) = (spill_m(self.ext_slot(2)), spill_m(self.ext_slot(3)));
        if s0 {
            self.st(W::B8, m0, Src::V(0));
        }
        if s1 {
            self.st(W::B8, m1, Src::V(1));
        }
        let (fail, done) = (self.label(), self.label());
        self.room_checks(fail);
        if s0 {
            self.ld(0, W::B8, m0);
        }
        if s1 {
            self.ld(1, W::B8, m1);
        }
        self.push(Op::Jmp(done));
        self.bind(fail);
        if s0 {
            self.ld(0, W::B8, m0);
        }
        if s1 {
            self.ld(1, W::B8, m1);
        }
        self.push(Op::Jmp(x));
        self.bind(done);
        Ok(())
    }

    fn room_checks(&mut self, fail: L) {
        self.room_stack_check(fail);
        self.room_ci_check(fail);
    }

    /// H7c: `if V[r] >= thread.stack_size goto fail` as one compare against the memory word (no load into `V0`; `V0` is not written).
    fn stack_limit_br(&mut self, r: V, fail: L) {
        self.push(Op::BrMR {
            // (mutant: strict, the boundary frame is let through)
            cc: if mutants::active("stack_cmp_strict") {
                Cc::Lt
            } else {
                Cc::Le
            },
            m: M {
                base: Base::Thread,
                off: thr::STACK_SIZE as i32,
            },
            src: r,
            to: fail,
        });
    }

    /// TR6a only.
    fn room_stack_check(&mut self, fail: L) {
        let ir = self.ir;
        // TR6a: stack room, strict: stack_size - (ci.func + 1 + extent) > 0
        if !mutants::active("entry_no_extent") {
            self.ld(
                1,
                W::B8,
                M {
                    base: Base::Ci,
                    off: ci::FUNC as i32,
                },
            );
            self.push(Op::Add(1, Src::Imm(i32::from(ir.extent) + 1)));
            self.stack_limit_br(1, fail);
        }
    }

    /// TR6a with the function index of the running frame in register `f` (`f` is `ci.func`; V0, V1 are scratch).
    fn room_stack_check_from(&mut self, f: V, fail: L) {
        let ir = self.ir;
        if !mutants::active("entry_no_extent") {
            let off =
                i32::from(ir.extent) + 1 - 64 * i32::from(mutants::active("fd_room_extent_off"));
            self.push(Op::Lea(1, rm(f, off)));
            self.stack_limit_br(1, fail);
        }
    }

    /// H7c: `if ci.next == 0 goto to` as `cmp qword [r13 + next], 0` (V0 is not written).
    fn ci_next_null_br(&mut self, to: L) {
        self.push(Op::BrM {
            cc: Cc::Eq,
            w: W::B8,
            m: M {
                base: Base::Ci,
                // (mutant: the node after next is tested)
                off: (ci::NEXT as i32) + 8 * i32::from(mutants::active("ci_next_wrong_word")),
            },
            imm: 0,
            to,
        });
    }

    /// O(1) TR6b check for `depth >= 2`: branches to `to` if `L.nci < ci.ci_depth + depth` (V0, V1 scratch).
    fn ci_depth_br(&mut self, depth: u8, to: L) {
        self.ld(
            0,
            W::B4,
            M {
                base: Base::Ci,
                off: ci::CI_DEPTH as i32,
            },
        );
        self.ld(
            1,
            W::B4,
            M {
                base: Base::Thread,
                off: thr::NCI as i32,
            },
        );
        self.push(Op::Add(0, Src::Imm(i32::from(depth))));
        self.br(Cc::Lt, 1, Src::V(0), to);
    }

    /// TR6b only.
    fn room_ci_check(&mut self, fail: L) {
        let ir = self.ir;
        // TR6b: `depth` spare CallInfo nodes behind ci (an intrinsic at depth 4 makes it 5)
        if !mutants::active("entry_no_ci_spare") && ir.depth > 0 {
            if ir.depth == 1 {
                // H7c: one level: `cmp qword [ci.next], 0` (no load into V0)
                self.ci_next_null_br(fail);
            } else {
                self.ci_depth_br(ir.depth, fail);
            }
        }
    }

    /// CP1: TR6b of a frame that a native push or return has just entered (eager chain only: `thread.ci` is the frame). A missing spare
    /// node is no reason to leave the trace: the out-of-line block allocates the `depth` nodes (`jit_tr_ci_spare`, which does what a flat call
    /// does through `luaE_extendCI`) and resumes after the check; only an allocation failure takes `fail`.
    fn room_ci_check_rec(&mut self, fail: L) {
        let ir = self.ir;
        // (a lazy chain too: the helper extends the list behind `r13`, the running frame, not behind the stale `thread.ci`)
        if self.env.ci_spare_fn == 0 || mutants::active("recci_never") || ir.depth == 0 {
            self.room_ci_check(fail);
            return;
        }
        let (slow, done) = (self.label(), self.label());
        if ir.depth == 1 {
            self.ci_next_null_br(slow);
        } else {
            self.ci_depth_br(ir.depth, slow);
        }
        self.bind(done);
        self.rec_ci_cold.push((slow, done));
    }

    /// K4: TR6b of the entry of a root. A missing spare node is repaired in place (`jit_tr_ci_spare_root`: the nodes a flat call would have added through
    /// `luaE_extendCI`) and the entry goes on; only an allocation failure takes `fail`, the entry-failure bookkeeping. Without this, every collection that
    /// shrinks the chain (`luaE_shrinkCI`: half of the unused nodes) costs the root `ENTRY_FAIL_MIN` failed entries (each runs its iteration in tier 1) before
    /// the persistent-failure rule repairs the chain and restarts the account (apps/raytrace on 5.4: 1343 repairs, 86 K of 174 K entries lost).
    fn room_ci_check_root(&mut self, fail: L) {
        let ir = self.ir;
        if self.env.ci_spare_root_fn == 0
            || self.env.head == 0
            || ir.depth == 0
            || mutants::active("rootci_never")
        {
            self.room_ci_check(fail);
            return;
        }
        let (slow, done) = (self.label(), self.label());
        if ir.depth == 1 {
            self.ci_next_null_br(slow);
        } else {
            self.ci_depth_br(ir.depth, slow);
        }
        self.bind(done);
        self.root_ci_cold.push((slow, done, fail));
    }

    /// A lazy-aware trace entered inside a running region: a side trace entered by an exit of its parent (not a prelude, not a link root: those
    /// are outer entries, reached from a dispatch cell with every frame complete, and they store `lazy_root` themselves).
    fn lazy_region_side(&self) -> bool {
        self.env.lazy
            && self.env.side.is_some()
            && !self.env.prelude
            && self.env.head == 0
            && !self.env.side_region
    }

    /// N2c (`+verify`): the segment oracle's entry `CallInfo` into its extension slot (every entry of a trace with `RETF` segments: the plain entry and the
    /// link entries, section 50).
    fn seg_oracle_entry(&mut self) {
        if self.env.seg_oracle && !self.ir.segs.is_empty() {
            self.push(Op::Lea(
                7,
                M {
                    base: Base::Ci,
                    off: 0,
                },
            ));
            let m = spill_m(self.ext_slot(ORACLE_SLOT_K));
            self.st(W::B8, m, Src::V(7));
        }
    }

    fn entry_checks(&mut self, fail: L) -> Result<(), AsmError> {
        if self.ir.entry_top != 0 && !mutants::active("recx_etop_unchecked") {
            // Section 111B.6 (`recx` bit 4): the root was recorded for one `top` of the multiple-result sequence its first instruction
            // consumes: `thread.top - ci.func == top_slot + 1` (stack indices; the root base is `ci.func + 1`). V0 / V1 are scratch here,
            // as for the room checks.
            self.ld(
                1,
                W::B8,
                M {
                    base: Base::Thread,
                    off: thr::TOP as i32,
                },
            );
            self.ld(
                0,
                W::B8,
                M {
                    base: Base::Ci,
                    off: ci::FUNC as i32,
                },
            );
            self.push(Op::Sub(1, Src::V(0)));
            self.br(Cc::Ne, 1, Src::Imm(i32::from(self.ir.entry_top)), fail);
        }
        if !self.env.no_room_checks {
            self.room_stack_check(fail);
            self.room_ci_check_root(fail);
        }
        let link_root = self.env.head != 0 && !mutants::active("lazy_root_link_root_unset");
        // (section 124B.1: a lazy-aware side trace of a parent that is not starts the region too)
        // (section 124B.1: a lazy-aware side trace of a parent that is not starts the region too)
        let side_region = self.env.side_region && !mutants::active("lazy_side_region_unset");
        let region_start = self.env.lazy
            && (self.env.side.is_none() || self.env.prelude || link_root || side_region);
        if let Some(n) = self.env.idfold_uv.filter(|_| region_start) {
            if !mutants::active("idfold_outer_unchecked") {
                self.idfold_check(n, fail);
            }
        }
        if let Some(k) = self.env.midfold_kidx.filter(|_| region_start) {
            if !mutants::active("midfold_outer_unchecked") {
                // (every register is free here: the budget word is loaded below)
                self.midfold_check(k, fail);
            }
        }
        let e2n_pass_budget = self.in_e2 && self.env.budget_reg == Some(super::ra::BUDGET_GPR);
        if e2n_pass_budget {
            // Wave 9B-1: `e2` loads `BUDGET_GPR` before falling into `e2n`;
            // callers jumping straight to `e2n` pass the budget in `BUDGET_GPR`.
            self.ld(
                super::ra::BUDGET_GPR,
                W::B4,
                M {
                    base: Base::Cnt,
                    off: 0,
                },
            );
        }
        if let Some(l) = self.e2n.take() {
            // G1: the entry past the room checks (taken by a link whose chain proves the room)
            self.bind(l);
        }
        // the budget word into its register (after the TR6 checks: their failures leave the word alone)
        if !e2n_pass_budget {
            if let Some(r) = self.env.budget_reg {
                self.ld(
                    r,
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                );
            }
        }
        // entry-ok bookkeeping (3.3): pending_before -> ext slot 0; pending = 0; entry_ok += 1 (saturating)
        if self.env.head != 0 && !(self.in_e2 && mutants::active("entry2_skip_entry_ok")) {
            if self.first_flag {
                let m = spill_m(self.ext_slot(FIRST_SLOT_K));
                self.st(W::B8, m, Src::Imm(1));
            }
            self.push(Op::Mov(0, self.env.head));
            if !self.in_e2 {
                self.ld(1, W::B4, rm(0, head_off::PENDING as i32));
                self.st(W::B8, spill_m(self.ext_slot(0)), Src::V(1));
            }
            self.st(W::B4, rm(0, head_off::PENDING as i32), Src::Imm(0));
            // a u32 that wraps would reset the failure ratio: stop counting at ENTRY_OK_CAP (a zero-extended load,
            // so the signed compare sees the true value)
            let skip = self.label();
            if self.env.entrytrim & 2 != 0 {
                // section 179AN: compare and add in memory (3 instructions instead of 5; the same cap)
                let inc = if mutants::active("entrytrim_ok_inc2") {
                    2
                } else {
                    1
                };
                self.push(Op::BrM {
                    cc: Cc::Uge,
                    w: W::B4,
                    m: rm(0, head_off::ENTRY_OK as i32),
                    imm: super::cache::ENTRY_OK_CAP as i32,
                    to: skip,
                });
                self.push(Op::AddM {
                    w: W::B4,
                    m: rm(0, head_off::ENTRY_OK as i32),
                    imm: inc,
                });
            } else {
                self.ld(1, W::B4, rm(0, head_off::ENTRY_OK as i32));
                self.br(Cc::Ge, 1, Src::Imm(super::cache::ENTRY_OK_CAP as i32), skip);
                self.push(Op::Add(1, Src::Imm(1)));
                self.st(W::B4, rm(0, head_off::ENTRY_OK as i32), Src::V(1));
            }
            self.bind(skip);
        }
        // A root that ends with a link (`pipeline_inner::link_root`: nest frame links, `env.side` is `Some` and `env.head != 0`) enters like any
        // root: it must store the region root too, or the exit handler completes a chain against a stale `lazy_root` (docs/JIT_TRACE.md "lazy_root")
        if region_start
            && !mutants::active("lazy_root_not_set")
            && !(self.ir.loop_at.is_some() && mutants::active("lazyloop_root_not_set"))
        {
            // BUNDLE-K L1: this (complete) frame is the root of the region the trace may start
            self.push(Op::Lea(
                1,
                M {
                    base: Base::Ci,
                    off: 0,
                },
            ));
            self.st(W::B8, Self::lroot_m(), Src::V(1));
        }
        Ok(())
    }

    /// E2 (`idfold`, docs/JIT_TRACE.md section 34): the region's checked entry. The running closure `C` (the function slot), its upvalue `n`, the
    /// value address `v`: `v` is not inside the root frame (TR15: `v - base` unsigned `>= maxstacksize * 16`), and `*v` is `C` (Lua closure tag
    /// and pointer). A failure takes `fail`, the TR6 path: the trace is not entered, tier 1 runs the frame. `V0..V2`, `V7` are scratch (nothing
    /// is live before the budget load).
    /// E5 (`midfold`, docs/JIT_TRACE.md section 35.4): the method check of a checked entry for the frame `r13`: `midfold_fn(thread, ci, kidx)`
    /// (clobbers every caller-saved register), failing to `fail`.
    fn midfold_check(&mut self, kidx: u32, fail: L) {
        self.push(Op::CallH {
            f: self.env.midfold_fn,
            a: kidx,
            b: 0,
        });
        self.br(Cc::Eq, 0, Src::Imm(0), fail);
        // the verified pair (the receiver in register 0, the closure in the function slot) for the root returns of the region
        self.ld(1, W::B8, fm(0, 8));
        self.st(W::B8, area_m(exit_area::MF_RECV), Src::V(1));
        self.ld(1, W::B8, fm(FUNC_SLOT, 8));
        self.st(W::B8, area_m(exit_area::MF_CL), Src::V(1));
    }

    /// E5: the root-return form of the method check for the caller (the frame at `rbx`, `r13`): a table receiver and a Lua closure equal to the
    /// region's verified pair (`ExitArea::mf_recv` / `mf_cl`: the region root shared both) pass without a lookup; otherwise the full check.
    fn midfold_check_ret(&mut self, kidx: u32, fail: L) {
        let slow = self.label();
        let done = self.label();
        {
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: fm(0, 0),
                imm: i32::from(tag_of(Ty::Tab).expect("table tag") as i8),
                to: slow,
            });
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: fm(FUNC_SLOT, 0),
                imm: i32::from(tag_of(Ty::Lcf).expect("closure tag") as i8),
                to: slow,
            });
        }
        self.ld(0, W::B8, fm(0, 8));
        self.push(Op::BrMR {
            cc: Cc::Ne,
            m: area_m(exit_area::MF_RECV),
            src: 0,
            to: slow,
        });
        self.ld(0, W::B8, fm(FUNC_SLOT, 8));
        self.push(Op::BrMR {
            cc: Cc::Ne,
            m: area_m(exit_area::MF_CL),
            src: 0,
            to: slow,
        });
        self.push(Op::Jmp(done));
        self.bind(slow);
        self.midfold_check(kidx, fail);
        self.bind(done);
    }

    fn idfold_check(&mut self, n: u8, fail: L) {
        self.ld(0, W::B8, fm(FUNC_SLOT, 8));
        self.ld(1, W::B8, rm(0, lclosure::UPVALS as i32 + 8 * i32::from(n)));
        self.ld(1, W::B8, rm(1, upval::V as i32));
        self.push(Op::MovR(2, 1));
        self.push(Op::Lea(
            7,
            M {
                base: Base::Frame,
                off: 0,
            },
        ));
        self.push(Op::Sub(2, Src::V(7)));
        let lim = i32::from(self.env.root_maxstack) * 16;
        self.br(Cc::Ult, 2, Src::Imm(lim), fail);
        let tag = tag_of(Ty::Lcf).expect("closure tag");
        self.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: rm(1, 0),
            imm: i32::from(tag as i8),
            to: fail,
        });
        self.push(Op::BrMR {
            cc: Cc::Ne,
            m: rm(1, 8),
            src: 0,
            to: fail,
        });
    }

    /// The failure bookkeeping of 3.3 (all of `V0..V4`, `V7` are free): `entry_fail += pending_before;
    /// pending = 1; [entry_ok -= 1]`. `undo`: the entry sequence had booked a successful entry (`pending_before` is in
    /// its extension slot). With `threshold` the `jit_tr_entry_fail` check follows (TR6 failures: nothing else runs
    /// afterwards).
    fn entry_failure_ops(&mut self, undo: bool, threshold: bool) {
        if self.env.head == 0 {
            return;
        }
        self.push(Op::Mov(1, self.env.head));
        if undo {
            self.ld(0, W::B8, spill_m(self.ext_slot(0)));
        } else {
            self.ld(0, W::B4, rm(1, head_off::PENDING as i32));
        }
        self.ld(2, W::B4, rm(1, head_off::ENTRY_FAIL as i32));
        self.push(Op::Add(2, Src::V(0)));
        self.st(W::B4, rm(1, head_off::ENTRY_FAIL as i32), Src::V(2));
        self.st(W::B4, rm(1, head_off::PENDING as i32), Src::Imm(1));
        if undo {
            self.ld(3, W::B4, rm(1, head_off::ENTRY_OK as i32));
            self.push(Op::Sub(3, Src::Imm(1)));
            self.st(W::B4, rm(1, head_off::ENTRY_OK as i32), Src::V(3));
        }
        if threshold {
            self.entry_threshold_ops();
        }
    }

    /// `if entry_fail >= 64 && entry_fail * 4 > entry_ok { jit_tr_entry_fail(head_pc) }` (`TrProto::entry_fail_hot`;
    /// `V0..V4` clobbered). The helper queues a flush (the slot of the trace is released at once), so **nothing that
    /// needs the trace's metadata may run after it**: an exit stub calls this last, right before its jump to tier 1.
    fn entry_threshold_ops(&mut self) {
        if self.env.head == 0 {
            return;
        }
        let done = self.label();
        self.push(Op::Mov(1, self.env.head));
        self.ld(2, W::B4, rm(1, head_off::ENTRY_FAIL as i32));
        self.ld(3, W::B4, rm(1, head_off::ENTRY_OK as i32));
        self.br(Cc::Lt, 2, Src::Imm(64), done);
        self.push(Op::MovR(4, 2));
        self.push(Op::ShlI(4, 2));
        self.br(Cc::Uge, 3, Src::V(4), done);
        self.save_vb();
        self.push(Op::CallH {
            f: self.env.entry_fail_fn,
            a: self.env.head_pc,
            b: self.env.head_ix,
        });
        self.reload_vb();
        self.bind(done);
    }

    // ---- reloads / stores ---------------------------------------------------------------------------------------------

    /// Section 77.6 (`sloadhome`): the stack slot whose payload is the home of spill slot `s`, if it is one.
    fn home_of(&self, s: u16) -> Option<u16> {
        self.al
            .homes
            .iter()
            .chain(&self.fhomes)
            .find(|h| h.0 == s)
            .map(|h| h.1)
    }

    /// Section 77.6: the memory of spill slot `s` as a source (a home slot reads its stack slot's payload).
    fn smem(&self, s: u16) -> M {
        match self.home_of(s) {
            Some(a) => fm(a, 8),
            None => spill_m(s),
        }
    }

    fn reload(&mut self, r: &super::ra::Reload) {
        if let Some(a) = self.home_of(r.slot) {
            match r.reg {
                Loc::G(n) => self.ld(n, W::B8, fm(a, 8)),
                Loc::X(n) => self.push(Op::LdF {
                    dst: n,
                    m: fm(a, 8),
                }),
                l => panic!("reload into {l:?}"),
            }
            return;
        }
        match r.reg {
            Loc::G(n) => self.ld(n, W::B8, spill_m(r.slot)),
            Loc::X(n) => self.push(Op::LdF {
                dst: n,
                m: spill_m(r.slot),
            }),
            l => panic!("reload into {l:?}"),
        }
    }

    fn pre(&mut self, i: usize) {
        if !self.fal.ins.is_empty() {
            // (section 87: the fused pass's own record; the lists are almost always empty)
            if !self.fal.ins[i].has_pre() {
                return;
            }
            for r in &self.fal.reloads_of(i, false) {
                self.reload(r);
            }
            return;
        }
        // (section 80.2: the allocation outlives the assembler state, so its lists are read in place)
        let al: &'a Allocation = self.al;
        for r in al.pre(i) {
            self.reload(r);
        }
    }

    fn post(&mut self, i: usize) {
        let owned_st: Vec<u16>;
        let owned_post: Vec<super::ra::Reload>;
        let dst: Loc;
        let stores: &[u16];
        let post: &[super::ra::Reload];
        if !self.fal.ins.is_empty() {
            let a = self.fal.ins[i];
            if !a.has_stores() && !a.has_post() {
                return;
            }
            owned_st = self.fal.stores(i).to_vec();
            owned_post = self.fal.reloads_of(i, true);
            dst = a.dst;
            stores = &owned_st;
            post = &owned_post;
        } else {
            let al: &'a Allocation = self.al;
            let a = &al.ins[i];
            if !a.has_stores() && !a.has_post() {
                return;
            }
            dst = a.dst;
            stores = al.stores(i);
            post = al.post(i);
        }
        for &s in stores {
            if self.home_of(s).is_some() {
                // (section 77.6: the value is its stack slot's payload; nothing to store)
                continue;
            }
            match dst {
                Loc::G(n) => self.st(W::B8, spill_m(s), Src::V(n)),
                Loc::X(n) => self.push(Op::StF {
                    m: spill_m(s),
                    src: n,
                }),
                l => panic!("store of {l:?}"),
            }
        }
        for r in post {
            self.reload(r);
        }
    }

    // ---- instructions -------------------------------------------------------------------------------------------------

    fn ops(&self, i: usize) -> [Loc; 3] {
        if self.fal.ins.is_empty() {
            self.al.ins[i].ops
        } else {
            self.fal.ins[i].ops
        }
    }

    fn dst(&self, i: usize) -> Loc {
        if self.fal.ins.is_empty() {
            self.al.ins[i].dst
        } else {
            self.fal.ins[i].dst
        }
    }

    /// The allocation record of instruction `i` (section 87: the fused pass's own while it runs).
    fn ia(&self, i: usize) -> &InsAlloc {
        if self.fal.ins.is_empty() {
            &self.al.ins[i]
        } else {
            &self.fal.ins[i]
        }
    }

    /// The exit map of snapshot `s` (section 87: the fused pass's own while it runs).
    fn snap_locs_of(&self, s: usize) -> Option<&[Loc]> {
        if self.fbody {
            self.fsnap.get(s)
        } else {
            self.al.snap_locs.get(s)
        }
    }

    /// Section 59: the chunk setup of a hoisted loop, at the loop entry (behind the entry moves) and at every chunk end with a nonzero bias. The count
    /// register holds the true count `c`, the budget register the budget in front of the next iteration's charge.
    fn bh_setup(&mut self, p: BhPlan) -> Result<(), AsmError> {
        let r = self
            .env
            .budget_reg
            .expect("a hoisted budget needs the budget register");
        let x_poll = self.plain_guard_label(p.poll_idx)?;
        let x_bud = self.plain_guard_label(p.budget_idx)?;
        let (c, n, k) = (p.cnt, p.n, p.kmax);
        let bias = spill_m(self.ext_slot(BH_SLOT_K));
        let (big, slow, head) = (self.label(), self.label(), self.label());
        self.bind(p.setup);
        if p.drop_poll && !p.skip_init_poll {
            self.poll_ops(x_poll);
        }
        // c + 1 <= kmax - 1 iterations remain: one chunk for all of them, bias 0
        self.br(Cc::Uge, c, Src::Imm((k - 1) as i32), big);
        self.push(Op::Lea(7, rm(c, 1)));
        if n > 0 && (n as u32).is_power_of_two() {
            let sh = (n as u32).trailing_zeros();
            if sh > 0 {
                self.push(Op::ShlI(7, sh as u8));
            }
        } else {
            self.push(Op::Mul(7, Src::Imm(n)));
        }
        self.br(Cc::Lt, r, Src::V(7), slow);
        self.push(Op::Sub(r, Src::V(7)));
        self.st(W::B8, bias, Src::Imm(0));
        self.push(Op::Jmp(head));
        // a chunk of `kmax` iterations, bias `c + 1 - kmax` (modulo 2^64: a count of 2^64 - 1 is exact too)
        self.bind(big);
        let kn = (k * i64::from(n)) as i32;
        self.br(Cc::Lt, r, Src::Imm(kn), slow);
        self.push(Op::Sub(r, Src::Imm(kn)));
        self.push(Op::Lea(7, rm(c, (1 - k) as i32)));
        self.st(W::B8, bias, Src::V(7));
        self.push(Op::Mov(c, (k - 1) as u64));
        self.push(Op::Jmp(head));
        // the budget cannot pay the chunk: one iteration if it pays one (bias `c`), else the exit of the loop's `BUDGET` (after the poll, as in the
        // per-iteration order)
        self.bind(slow);
        if !p.drop_poll {
            self.poll_ops(x_poll);
        }
        self.br(Cc::Lt, r, Src::Imm(n), x_bud);
        self.push(Op::Sub(r, Src::Imm(n)));
        self.st(W::B8, bias, Src::V(c));
        self.push(Op::Mov(c, 0));
        self.bind(head);
        Ok(())
    }

    /// 4-wide AVX2 vectorized pre-loop for eligible peeled counted float reduction loops with
    /// hoisted budget/poll (`BhPlan`). Computes 4 iterations in parallel with 256-bit `vaddpd` /
    /// `vsubpd` / `vmulpd` / `vdivpd` / `vsqrtpd` and reduces into each reduction PHI in exact
    /// sequential scalar order `(((s op t0) op t1) op t2) op t3` (100% bit-exact IEEE-754).
    /// Bails out cleanly to the unmodified scalar loop (`loop_l`) whenever `< 5` iterations remain
    /// in the chunk or any 4-element dense float array tag word != `0x13131313`.
    fn try_emit_avx2_vec_loop(&mut self, loop_idx: usize, p: BhPlan) {
        if !p.drop_poll
            || self.env.lazy
            || self.ir.rec_call.is_some()
            || self.ir.rec_ret.is_some()
            || self.al.ins.len() != self.ir.ins.len()
        {
            return;
        }
        let n_ins = self.ir.ins.len();
        let loop_ref = REF_BIAS + loop_idx as Ref;
        let is_body_ref = |r: Ref| TraceIr::is_ins(r) && r > loop_ref;

        // Require zero pre/post register moves inside the loop body so every operand `Loc`
        // recorded in `al.ins[k].ops` is live across the entire loop.
        for k in loop_idx + 1..n_ins {
            if self.al.ins[k].npre != 0 || self.al.ins[k].npost != 0 {
                return;
            }
        }

        // 1. Classify all loop PHIs.
        struct IvPhi {
            r: Ref,
            g: V,
            step: i32,
            init: Ref,
            back: Ref,
        }
        struct RedPhi {
            r: Ref,
            x: X,
            op: FOp,
            term: Ref,
            back: Ref,
        }
        let mut first_body = loop_idx + 1;
        while first_body < n_ins && self.ir.ins[first_body].op == TOp::Phi {
            first_body += 1;
        }
        if first_body == loop_idx + 1 {
            return;
        }
        let mut cnt_phi: Option<(Ref, V, Ref)> = None;
        let mut iv_phis: Vec<IvPhi> = Vec::new();
        let mut red_phis: Vec<RedPhi> = Vec::new();
        for k in loop_idx + 1..first_body {
            let ins = self.ir.ins[k];
            let r = REF_BIAS + k as Ref;
            let back = ins.b;
            if !is_body_ref(back) {
                return;
            }
            let bi = self.ir.at(back);
            match (ins.t, self.al.ins[k].dst) {
                (Ty::Int, Loc::G(g)) => {
                    if bi.op != TOp::Add || bi.flags & F_GUARD != 0 {
                        return;
                    }
                    let step = if bi.a == r {
                        self.ir.as_int(bi.b)
                    } else if bi.b == r {
                        self.ir.as_int(bi.a)
                    } else {
                        None
                    };
                    let Some(step) = step.filter(|&s| s == 1 || s == -1) else {
                        return;
                    };
                    if g == p.cnt && step == -1 && cnt_phi.is_none() {
                        cnt_phi = Some((r, g, back));
                    } else {
                        iv_phis.push(IvPhi {
                            r,
                            g,
                            step: step as i32,
                            init: ins.a,
                            back,
                        });
                    }
                }
                (Ty::Num, Loc::X(x)) => {
                    let (op, term) = match bi.op {
                        TOp::Fadd if bi.a == r => (FOp::Add, bi.b),
                        TOp::Fadd if bi.b == r => (FOp::Add, bi.a),
                        TOp::Fsub if bi.a == r => (FOp::Sub, bi.b),
                        _ => return,
                    };
                    if bi.flags & F_GUARD != 0 || !is_body_ref(term) {
                        return;
                    }
                    red_phis.push(RedPhi {
                        r,
                        x,
                        op,
                        term,
                        back,
                    });
                }
                _ => return,
            }
        }
        let Some((cnt_r, cnt_g, cnt_back)) = cnt_phi else {
            return;
        };
        if red_phis.is_empty() || red_phis.len() > 2 {
            return;
        }
        // Reduction PHIs must not be read anywhere in the loop body except their own update.
        for red in &red_phis {
            for k in first_body..n_ins {
                let r = REF_BIAS + k as Ref;
                if r == red.back {
                    continue;
                }
                let bi = self.ir.ins[k];
                let (ra, rb) = bi.op.ref_operands();
                if (ra && bi.a == red.r) || (rb && bi.b == red.r) || bi.third() == Some(red.r) {
                    return;
                }
            }
        }

        // 2. Validate every body instruction and collect array loads, invariants, and uses.
        struct VecAload {
            idx: usize,
            base_g: V,
            j_g: Option<V>,
            neg_g: V,
            tag_off: i32,
            val_off: i32,
        }
        let mut aloads: Vec<VecAload> = Vec::new();
        let mut inv_gprs: Vec<(Ref, V)> = Vec::new();
        let mut inv_xmms: Vec<(Ref, X)> = Vec::new();
        let mut fconsts: Vec<u64> = Vec::new();
        let mut ne_seen = false;
        let mut has_expensive_fp = false;
        let mut need_neg_mask = false;
        let mut need_abs_mask = false;
        let mut fp_op_count = 0usize;
        let mut body_int_indices: Vec<usize> = Vec::new();
        let mut body_fp_indices: Vec<usize> = Vec::new();
        let mut conv_indices: Vec<usize> = Vec::new();

        let is_phi_back = |r: Ref| -> bool {
            r == cnt_back
                || iv_phis.iter().any(|iv| iv.back == r)
                || red_phis.iter().any(|rd| rd.back == r)
        };
        let is_iv_or_cnt = |r: Ref| -> bool { r == cnt_r || iv_phis.iter().any(|iv| iv.r == r) };

        for k in first_body..n_ins {
            if k == p.poll_idx || k == p.budget_idx {
                continue;
            }
            let r = REF_BIAS + k as Ref;
            let ins = self.ir.ins[k];
            if ins.op == TOp::Ne && ins.a == cnt_r && self.ir.as_int(ins.b) == Some(0) {
                if ne_seen {
                    return;
                }
                ne_seen = true;
                continue;
            }
            if is_phi_back(r) {
                continue;
            }
            if ins.op == TOp::Aref {
                if !self.al.fused[k] && ins.flags & super::ir::F_NOIDX == 0 {
                    return;
                }
                continue;
            }
            if ins.op == TOp::Aload {
                if ins.t != Ty::Num
                    || aux_bits(ins.aux) & 1 == 0
                    // (5.4 has no float arrays: the vector loop checks every 4-slot tag word itself, so a checked load serves)
                    || (!cfg!(rustynail_lua54) && aux_bits(ins.aux) & super::ir::ALOAD_FARR == 0)
                    || !TraceIr::is_ins(ins.a)
                {
                    return;
                }
                let ar_idx = usize::from(ins.a - REF_BIAS);
                if ar_idx < first_body {
                    return;
                }
                let ar = self.ir.ins[ar_idx];
                let noidx = ar.flags & super::ir::F_NOIDX != 0;
                if (!self.al.fused[ar_idx] && !noidx)
                    || ar.op != TOp::Aref
                    || is_body_ref(ar.a)
                    || aref_disp(ar.aux) != 0
                {
                    return;
                }
                let ops = self.ops(k);
                let (base_g, j_g, neg_g, tag_off) = if noidx {
                    let (Loc::G(base_g), Loc::None, Loc::G(neg_g)) = (ops[0], ops[1], ops[2])
                    else {
                        return;
                    };
                    let Some(neg_phi) = iv_phis.iter().find(|iv| iv.g == neg_g && iv.step == -1)
                    else {
                        return;
                    };
                    if ar.third() != Some(neg_phi.r)
                        || !TraceIr::is_ins(neg_phi.init)
                        || self.ir.at(neg_phi.init).op != TOp::Neg
                    {
                        return;
                    }
                    (base_g, None, neg_g, self.ix_tag_off(-1))
                } else {
                    let (Loc::G(base_g), Loc::G(j_g), Loc::G(neg_g)) = (ops[0], ops[1], ops[2])
                    else {
                        return;
                    };
                    let Some(j_phi) = iv_phis.iter().find(|iv| iv.g == j_g && iv.step == 1) else {
                        return;
                    };
                    let Some(neg_phi) = iv_phis.iter().find(|iv| iv.g == neg_g && iv.step == -1)
                    else {
                        return;
                    };
                    if ar.third() != Some(neg_phi.r) {
                        return;
                    }
                    // Prove `neg_j == -j == -(u + 1)` via `ix_c == -1` and `neg_init == NEG(j_init)`.
                    let ixc = self.ix_c(&ar);
                    if ixc != -1
                        || !TraceIr::is_ins(neg_phi.init)
                        || self.ir.at(neg_phi.init).op != TOp::Neg
                        || self.ir.at(neg_phi.init).a != j_phi.init
                    {
                        return;
                    }
                    (base_g, Some(j_g), neg_g, self.ix_tag_off(ixc))
                };
                aloads.push(VecAload {
                    idx: k,
                    base_g,
                    j_g,
                    neg_g,
                    tag_off,
                    val_off: -24,
                });
                body_fp_indices.push(k);
                continue;
            }
            if ins.flags & F_GUARD != 0 {
                return;
            }
            match ins.op {
                TOp::Add | TOp::Sub | TOp::Mul | TOp::Neg if ins.t == Ty::Int => {
                    if self.al.fused[k] {
                        // Fused index `ADD j #-1` for `AREF`: checked via `aload` above.
                        if ins.op != TOp::Add || self.ir.as_int(ins.b) != Some(-1) {
                            return;
                        }
                        continue;
                    }
                    let ops = self.ops(k);
                    let (ra, rb) = ins.op.ref_operands();
                    let check_int_op = |op_r: Ref, loc: Loc, inv: &mut Vec<(Ref, V)>| -> bool {
                        if !TraceIr::is_ins(op_r) {
                            return self.ir.as_int(op_r).is_some();
                        }
                        if is_iv_or_cnt(op_r) {
                            return true;
                        }
                        if is_body_ref(op_r) {
                            return body_int_indices.contains(&usize::from(op_r - REF_BIAS));
                        }
                        if let Loc::G(g) = loc {
                            if !inv.iter().any(|&(ir_r, _)| ir_r == op_r) {
                                inv.push((op_r, g));
                            }
                            return true;
                        }
                        false
                    };
                    if ra && !check_int_op(ins.a, ops[0], &mut inv_gprs) {
                        return;
                    }
                    if rb && !check_int_op(ins.b, ops[1], &mut inv_gprs) {
                        return;
                    }
                    body_int_indices.push(k);
                }
                TOp::ConvNumInt if ins.t == Ty::Num => {
                    if !is_iv_or_cnt(ins.a)
                        && !(is_body_ref(ins.a)
                            && body_int_indices.contains(&usize::from(ins.a - REF_BIAS)))
                    {
                        return;
                    }
                    conv_indices.push(k);
                    body_fp_indices.push(k);
                }
                TOp::Fadd
                | TOp::Fsub
                | TOp::Fmul
                | TOp::Fdiv
                | TOp::Fsqrt
                | TOp::Fneg
                | TOp::Fabs
                    if ins.t == Ty::Num =>
                {
                    if matches!(ins.op, TOp::Fdiv | TOp::Fsqrt) {
                        has_expensive_fp = true;
                    }
                    if ins.op == TOp::Fneg {
                        need_neg_mask = true;
                    }
                    if ins.op == TOp::Fabs {
                        need_abs_mask = true;
                    }
                    fp_op_count += 1;
                    let ops = self.ops(k);
                    let (ra, rb) = ins.op.ref_operands();
                    let check_fp_op = |op_r: Ref,
                                       loc: Loc,
                                       inv_x: &mut Vec<(Ref, X)>,
                                       fc: &mut Vec<u64>|
                     -> bool {
                        if !TraceIr::is_ins(op_r) {
                            if let Some(f) = self.ir.as_num(op_r) {
                                let bits = f.to_bits();
                                if !fc.contains(&bits) {
                                    fc.push(bits);
                                }
                                return true;
                            }
                            return false;
                        }
                        if is_body_ref(op_r) {
                            return body_fp_indices.contains(&usize::from(op_r - REF_BIAS));
                        }
                        if let Loc::X(x) = loc {
                            if !inv_x.iter().any(|&(ir_r, _)| ir_r == op_r) {
                                inv_x.push((op_r, x));
                            }
                            return true;
                        }
                        false
                    };
                    if ra && !check_fp_op(ins.a, ops[0], &mut inv_xmms, &mut fconsts) {
                        return;
                    }
                    if rb && !check_fp_op(ins.b, ops[1], &mut inv_xmms, &mut fconsts) {
                        return;
                    }
                    body_fp_indices.push(k);
                }
                _ => return,
            }
        }
        if !ne_seen
            || (!iv_phis.iter().any(|iv| iv.step == 1) && aloads.is_empty())
            || (!has_expensive_fp && (aloads.is_empty() || fp_op_count < 1))
        {
            return;
        }

        // 3. Collect free GPRs (never live at loop head or in any body exit snapshot) and free YMMs.
        let mut live_gpr_mask: u16 = 0;
        if let Some(br) = self.env.budget_reg {
            live_gpr_mask |= 1 << br;
        }
        live_gpr_mask |= 1 << cnt_g;
        for iv in &iv_phis {
            live_gpr_mask |= 1 << iv.g;
        }
        for &(_, g) in &inv_gprs {
            live_gpr_mask |= 1 << g;
        }
        for al in &aloads {
            live_gpr_mask |= 1 << al.base_g;
        }
        for k in first_body..n_ins {
            let bi = self.ir.ins[k];
            if bi.flags & F_GUARD != 0 {
                let s = aux_snap(bi.aux) as usize;
                if let Some(es) = self.snaps.get(s) {
                    for sl in &es.slots {
                        if let ValSrc::Reg(g) = sl.src {
                            live_gpr_mask |= 1 << g;
                        }
                        if let ValSrc::Reg(g) = sl.k {
                            live_gpr_mask |= 1 << g;
                        }
                    }
                }
            }
        }
        let mut free_gprs: Vec<V> = Vec::new();
        for g in [0u8, 1, 2, 3, 4, 6, 8, 9] {
            if live_gpr_mask & (1 << g) == 0 {
                free_gprs.push(g);
            }
        }
        free_gprs.push(7); // V7 (rax) is always scratch

        let mut free_ymms: Vec<X> = Vec::new();
        for x in 0..16u8 {
            if !self.al.uses_xmm(x) && !self.loop_fconsts.iter().any(|&(_, lx)| lx == x) {
                free_ymms.push(x);
            }
        }

        // Compute remaining use counts for body integer and float ops to recycle registers cleanly.
        let mut int_uses: Vec<u16> = vec![0; n_ins];
        for &k in &body_int_indices {
            let bi = self.ir.ins[k];
            let (ra, rb) = bi.op.ref_operands();
            if ra && is_body_ref(bi.a) {
                int_uses[usize::from(bi.a - REF_BIAS)] += 1;
            }
            if rb && is_body_ref(bi.b) {
                int_uses[usize::from(bi.b - REF_BIAS)] += 1;
            }
        }
        for &k in &conv_indices {
            let bi = self.ir.ins[k];
            if is_body_ref(bi.a) {
                int_uses[usize::from(bi.a - REF_BIAS)] += 1;
            }
        }
        let mut fp_uses: Vec<u16> = vec![0; n_ins];
        for &k in &body_fp_indices {
            let bi = self.ir.ins[k];
            if matches!(
                bi.op,
                TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv | TOp::Fsqrt | TOp::Fneg | TOp::Fabs
            ) {
                let (ra, rb) = bi.op.ref_operands();
                if ra && is_body_ref(bi.a) {
                    fp_uses[usize::from(bi.a - REF_BIAS)] += 1;
                }
                if rb && is_body_ref(bi.b) {
                    fp_uses[usize::from(bi.b - REF_BIAS)] += 1;
                }
            }
        }
        for red in &red_phis {
            fp_uses[usize::from(red.term - REF_BIAS)] += 1;
        }

        // Pre-plan YMM allocation in a dry run so we never emit partial code if out of registers.
        let mut sim_ymms = free_ymms.clone();
        let alloc_y = |pool: &mut Vec<X>| -> Option<X> { pool.pop() };
        let Some(yt1) = alloc_y(&mut sim_ymms) else {
            return;
        };
        let Some(yt2) = alloc_y(&mut sim_ymms) else {
            return;
        };
        let mut bc_const: Vec<(u64, X)> = Vec::new();
        for &bits in &fconsts {
            let Some(y) = alloc_y(&mut sim_ymms) else {
                return;
            };
            bc_const.push((bits, y));
        }
        let mut bc_inv: Vec<(Ref, X, X)> = Vec::new();
        for &(r, lx) in &inv_xmms {
            let Some(y) = alloc_y(&mut sim_ymms) else {
                return;
            };
            bc_inv.push((r, lx, y));
        }
        let neg_mask_y = if need_neg_mask {
            let Some(y) = alloc_y(&mut sim_ymms) else {
                return;
            };
            Some(y)
        } else {
            None
        };
        let abs_mask_y = if need_abs_mask {
            let Some(y) = alloc_y(&mut sim_ymms) else {
                return;
            };
            Some(y)
        } else {
            None
        };
        // Identify `ConvNumInt` of an array-indexed `+1` induction variable (`j` bounded by `asize < 2^31`):
        // `(f64)(j + k)` is bit-exact via a YMM induction register incremented by `4.0` each vector iter.
        let mut iv_f_convs: Vec<(usize, V, X)> = Vec::new();
        for &ck in &conv_indices {
            let conv_arg = self.ir.ins[ck].a;
            if let Some(iv) = iv_phis.iter().find(|iv| iv.r == conv_arg && iv.step == 1) {
                if aloads.iter().any(|al| al.j_g == Some(iv.g)) {
                    if let Some(y) = alloc_y(&mut sim_ymms) {
                        iv_f_convs.push((ck, iv.g, y));
                    }
                }
            }
        }
        let iv_f_step4_y = if !iv_f_convs.is_empty() {
            if let Some(y) = alloc_y(&mut sim_ymms) {
                Some(y)
            } else {
                iv_f_convs.clear();
                None
            }
        } else {
            None
        };
        // Check that integer DAG fits in `free_gprs` (need at least 1 scratch + max live body ints).
        {
            let mut sim_g = free_gprs.clone();
            let mut sim_int_rem = int_uses.clone();
            let mut sim_int_reg: Vec<Option<V>> = vec![None; n_ins];
            for &k in &body_int_indices {
                if sim_int_rem[k] == 0 {
                    continue;
                }
                let bi = self.ir.ins[k];
                let Some(dst) = sim_g.pop() else {
                    return;
                };
                sim_int_reg[k] = Some(dst);
                let (ra, rb) = bi.op.ref_operands();
                for (has, op_r) in [(ra, bi.a), (rb, bi.b)] {
                    if has && is_body_ref(op_r) {
                        let ix = usize::from(op_r - REF_BIAS);
                        sim_int_rem[ix] = sim_int_rem[ix].saturating_sub(1);
                        if sim_int_rem[ix] == 0 {
                            if let Some(g) = sim_int_reg[ix].take() {
                                sim_g.push(g);
                            }
                        }
                    }
                }
            }
            // Need at least 1 spare GPR for temporary lane computation when evaluating binary int ops.
            if sim_g.is_empty() && !body_int_indices.is_empty() {
                return;
            }
        }
        // Check YMM allocation for all float body ops (with ref-counted recycling).
        let mut fp_reg_plan: Vec<Option<X>> = vec![None; n_ins];
        {
            let mut sim_fp_rem = fp_uses.clone();
            for &k in &body_fp_indices {
                if sim_fp_rem[k] == 0 {
                    continue;
                }
                if let Some(&(_, _, y_ivf)) = iv_f_convs.iter().find(|&&(ck, _, _)| ck == k) {
                    fp_reg_plan[k] = Some(y_ivf);
                    continue;
                }
                let Some(dst) = alloc_y(&mut sim_ymms) else {
                    return;
                };
                fp_reg_plan[k] = Some(dst);
                let bi = self.ir.ins[k];
                if matches!(
                    bi.op,
                    TOp::Fadd
                        | TOp::Fsub
                        | TOp::Fmul
                        | TOp::Fdiv
                        | TOp::Fsqrt
                        | TOp::Fneg
                        | TOp::Fabs
                ) {
                    let (ra, rb) = bi.op.ref_operands();
                    for (has, op_r) in [(ra, bi.a), (rb, bi.b)] {
                        if has && is_body_ref(op_r) {
                            let ix = usize::from(op_r - REF_BIAS);
                            sim_fp_rem[ix] = sim_fp_rem[ix].saturating_sub(1);
                            if sim_fp_rem[ix] == 0 && !iv_f_convs.iter().any(|&(ck, _, _)| ck == ix)
                            {
                                if let Some(y) = fp_reg_plan[ix] {
                                    sim_ymms.push(y);
                                }
                            }
                        }
                    }
                }
            }
            for red in &red_phis {
                if fp_reg_plan[usize::from(red.term - REF_BIAS)].is_none() {
                    return;
                }
            }
        }

        // 4. Emit the 4-wide AVX2 pre-loop!
        let vec_skip = self.label();
        let vec_head = self.label();
        let vec_bail = self.label();

        // Only enter when `cnt >= 4` (at least 5 iterations remain in the paid chunk, so `cnt - 4 >= 0`
        // and the scalar loop always runs >= 1 tail iteration without touching `bh` refill logic).
        self.br(Cc::Ult, cnt_g, Src::Imm(4), vec_skip);

        // Hoist broadcasts of constants and loop-invariant floats (once per chunk).
        for &(bits, y) in &bc_const {
            if let Some(&(_, lx)) = self.loop_fconsts.iter().find(|&&(b, _)| b == bits) {
                self.push(Op::VBroadcastSd { dst: y, src: lx });
            } else {
                self.ldf_const(y, bits);
                self.push(Op::VBroadcastSd { dst: y, src: y });
            }
        }
        for &(_, lx, y) in &bc_inv {
            self.push(Op::VBroadcastSd { dst: y, src: lx });
        }
        if let Some(y) = neg_mask_y {
            self.ldf_const(y, 0x8000_0000_0000_0000);
            self.push(Op::VBroadcastSd { dst: y, src: y });
        }
        if let Some(y) = abs_mask_y {
            self.ldf_const(y, 0x7FFF_FFFF_FFFF_FFFF);
            self.push(Op::VBroadcastSd { dst: y, src: y });
        }
        if let Some(y4) = iv_f_step4_y {
            self.ldf_const(y4, 4.0f64.to_bits());
            self.push(Op::VBroadcastSd { dst: y4, src: y4 });
            for &(_, ivg, y_ivf) in &iv_f_convs {
                // Pack `[j, j+1, j+2, j+3]` once before entering `vec_head`.
                for lane in 0..4i32 {
                    let g_val = if lane == 0 {
                        ivg
                    } else {
                        self.push(Op::Lea(7, rm(ivg, lane)));
                        7
                    };
                    match lane {
                        0 => {
                            self.push(Op::VXorPd {
                                dst: y_ivf,
                                a: y_ivf,
                                b: y_ivf,
                            });
                            self.push(Op::VCvtSi2Sd {
                                dst: y_ivf,
                                src: y_ivf,
                                g: g_val,
                            });
                        }
                        1 => {
                            self.push(Op::VXorPd {
                                dst: yt1,
                                a: yt1,
                                b: yt1,
                            });
                            self.push(Op::VCvtSi2Sd {
                                dst: yt1,
                                src: yt1,
                                g: g_val,
                            });
                            self.push(Op::VUnpckLPd {
                                dst: y_ivf,
                                a: y_ivf,
                                b: yt1,
                            });
                        }
                        2 => {
                            self.push(Op::VXorPd {
                                dst: yt1,
                                a: yt1,
                                b: yt1,
                            });
                            self.push(Op::VCvtSi2Sd {
                                dst: yt1,
                                src: yt1,
                                g: g_val,
                            });
                        }
                        3 => {
                            self.push(Op::VXorPd {
                                dst: yt2,
                                a: yt2,
                                b: yt2,
                            });
                            self.push(Op::VCvtSi2Sd {
                                dst: yt2,
                                src: yt2,
                                g: g_val,
                            });
                            self.push(Op::VUnpckLPd {
                                dst: yt1,
                                a: yt1,
                                b: yt2,
                            });
                            self.push(Op::VInsertF128 {
                                dst: y_ivf,
                                a: y_ivf,
                                b: yt1,
                                imm: 1,
                            });
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }

        self.bind(vec_head);

        // Check all 4-element dense float array tag words before mutating any PHI.
        for al in &aloads {
            let idx = match al.j_g {
                Some(j_g) => j_g,
                None => {
                    self.push(Op::MovR(7, al.neg_g));
                    self.push(Op::Neg(7));
                    7
                }
            };
            self.push(Op::LdI {
                dst: 7,
                w: W::B4,
                m: Mi {
                    base: al.base_g,
                    idx,
                    scale: 1,
                    off: al.tag_off,
                },
            });
            self.br(Cc::Ne, 7, Src::Imm(0x1313_1313), vec_bail);
        }

        // Helper to resolve a float IR ref to its 256-bit YMM register.
        let ymm_of = |op_r: Ref| -> X {
            if !TraceIr::is_ins(op_r) {
                let bits = self.ir.as_num(op_r).expect("fconst").to_bits();
                return bc_const.iter().find(|&&(b, _)| b == bits).expect("bc").1;
            }
            if is_body_ref(op_r) {
                return fp_reg_plan[usize::from(op_r - REF_BIAS)].expect("fp ymm");
            }
            bc_inv
                .iter()
                .find(|&&(r, _, _)| r == op_r)
                .expect("inv bc")
                .2
        };

        // Emit 4-wide vector conversions, array loads, and floating-point body ops in exact topological order
        // (matching `fp_reg_plan`'s register-recycling lifetimes).
        for &k in &body_fp_indices {
            let Some(dst) = fp_reg_plan[k] else {
                continue;
            };
            let ins = self.ir.ins[k];
            match ins.op {
                TOp::ConvNumInt => {
                    if iv_f_convs.iter().any(|&(ck, _, _)| ck == k) {
                        continue;
                    }
                    let y_dst = dst;
                    let conv_arg = ins.a;
                    let simple_iv = if conv_arg == cnt_r {
                        Some((cnt_g, -1i32))
                    } else {
                        iv_phis
                            .iter()
                            .find(|iv| iv.r == conv_arg)
                            .map(|iv| (iv.g, iv.step))
                    };
                    for lane in 0..4i32 {
                        let g_val = if let Some((ivg, step)) = simple_iv {
                            if lane == 0 {
                                ivg
                            } else {
                                self.push(Op::Lea(7, rm(ivg, lane * step)));
                                7
                            }
                        } else {
                            // Evaluate body integer DAG for `lane` using `free_gprs`.
                            let mut g_pool = free_gprs.clone();
                            let mut rem = int_uses.clone();
                            let mut reg_of: Vec<Option<V>> = vec![None; n_ins];
                            let target_ix = usize::from(conv_arg - REF_BIAS);
                            for &ik in &body_int_indices {
                                if rem[ik] == 0 {
                                    continue;
                                }
                                let bi = self.ir.ins[ik];
                                let dst_g = g_pool.pop().expect("verified above");
                                let load_op =
                                    |cx: &mut Self, op_r: Ref, to: V, reg_of: &[Option<V>]| {
                                        if !TraceIr::is_ins(op_r) {
                                            let c = cx.ir.as_int(op_r).unwrap_or(0);
                                            cx.push(Op::Mov(to, c as u64));
                                        } else if op_r == cnt_r {
                                            if lane == 0 {
                                                cx.push(Op::MovR(to, cnt_g));
                                            } else {
                                                cx.push(Op::Lea(to, rm(cnt_g, -lane)));
                                            }
                                        } else if let Some(iv) =
                                            iv_phis.iter().find(|iv| iv.r == op_r)
                                        {
                                            if lane == 0 {
                                                cx.push(Op::MovR(to, iv.g));
                                            } else {
                                                cx.push(Op::Lea(to, rm(iv.g, lane * iv.step)));
                                            }
                                        } else if is_body_ref(op_r) {
                                            let g = reg_of[usize::from(op_r - REF_BIAS)]
                                                .expect("int reg");
                                            cx.push(Op::MovR(to, g));
                                        } else {
                                            let g = inv_gprs
                                                .iter()
                                                .find(|&&(r, _)| r == op_r)
                                                .expect("inv gpr")
                                                .1;
                                            cx.push(Op::MovR(to, g));
                                        }
                                    };
                                let src_of = |cx: &mut Self,
                                              op_r: Ref,
                                              tmp: V,
                                              reg_of: &[Option<V>]|
                                 -> Src {
                                    if !TraceIr::is_ins(op_r) {
                                        let c = cx.ir.as_int(op_r).unwrap_or(0);
                                        if let Some(imm) = fits(c) {
                                            return Src::Imm(imm);
                                        }
                                        cx.push(Op::Mov(tmp, c as u64));
                                        return Src::V(tmp);
                                    }
                                    if op_r == cnt_r {
                                        if lane == 0 {
                                            return Src::V(cnt_g);
                                        }
                                        cx.push(Op::Lea(tmp, rm(cnt_g, -lane)));
                                        return Src::V(tmp);
                                    }
                                    if let Some(iv) = iv_phis.iter().find(|iv| iv.r == op_r) {
                                        if lane == 0 {
                                            return Src::V(iv.g);
                                        }
                                        cx.push(Op::Lea(tmp, rm(iv.g, lane * iv.step)));
                                        return Src::V(tmp);
                                    }
                                    if is_body_ref(op_r) {
                                        return Src::V(
                                            reg_of[usize::from(op_r - REF_BIAS)].expect("int reg"),
                                        );
                                    }
                                    let g = inv_gprs
                                        .iter()
                                        .find(|&&(r, _)| r == op_r)
                                        .expect("inv gpr")
                                        .1;
                                    Src::V(g)
                                };
                                match bi.op {
                                    TOp::Neg => {
                                        load_op(self, bi.a, dst_g, &reg_of);
                                        self.push(Op::Neg(dst_g));
                                    }
                                    TOp::Add => {
                                        if let (Some(imm), true) =
                                            (self.ir.as_int(bi.b).and_then(fits), is_body_ref(bi.a))
                                        {
                                            let ag = reg_of[usize::from(bi.a - REF_BIAS)]
                                                .expect("int reg");
                                            self.push(Op::Lea(dst_g, rm(ag, imm)));
                                        } else {
                                            let tmp = *g_pool.last().expect("tmp gpr");
                                            load_op(self, bi.a, dst_g, &reg_of);
                                            let sb = src_of(self, bi.b, tmp, &reg_of);
                                            self.push(Op::Add(dst_g, sb));
                                        }
                                    }
                                    TOp::Sub => {
                                        let tmp = *g_pool.last().expect("tmp gpr");
                                        load_op(self, bi.a, dst_g, &reg_of);
                                        let sb = src_of(self, bi.b, tmp, &reg_of);
                                        self.push(Op::Sub(dst_g, sb));
                                    }
                                    TOp::Mul => {
                                        let tmp = *g_pool.last().expect("tmp gpr");
                                        load_op(self, bi.a, dst_g, &reg_of);
                                        let sb = src_of(self, bi.b, tmp, &reg_of);
                                        self.push(Op::Mul(dst_g, sb));
                                    }
                                    _ => unreachable!(),
                                }
                                reg_of[ik] = Some(dst_g);
                                let (ra, rb) = bi.op.ref_operands();
                                for (has, op_r) in [(ra, bi.a), (rb, bi.b)] {
                                    if has && is_body_ref(op_r) {
                                        let ix = usize::from(op_r - REF_BIAS);
                                        rem[ix] = rem[ix].saturating_sub(1);
                                        if rem[ix] == 0 {
                                            if let Some(g) = reg_of[ix].take() {
                                                g_pool.push(g);
                                            }
                                        }
                                    }
                                }
                                if ik == target_ix {
                                    break;
                                }
                            }
                            reg_of[target_ix].expect("conv int reg")
                        };
                        match lane {
                            0 => {
                                self.push(Op::VXorPd {
                                    dst: y_dst,
                                    a: y_dst,
                                    b: y_dst,
                                });
                                self.push(Op::VCvtSi2Sd {
                                    dst: y_dst,
                                    src: y_dst,
                                    g: g_val,
                                });
                            }
                            1 => {
                                self.push(Op::VXorPd {
                                    dst: yt1,
                                    a: yt1,
                                    b: yt1,
                                });
                                self.push(Op::VCvtSi2Sd {
                                    dst: yt1,
                                    src: yt1,
                                    g: g_val,
                                });
                                self.push(Op::VUnpckLPd {
                                    dst: y_dst,
                                    a: y_dst,
                                    b: yt1,
                                });
                            }
                            2 => {
                                self.push(Op::VXorPd {
                                    dst: yt1,
                                    a: yt1,
                                    b: yt1,
                                });
                                self.push(Op::VCvtSi2Sd {
                                    dst: yt1,
                                    src: yt1,
                                    g: g_val,
                                });
                            }
                            3 => {
                                self.push(Op::VXorPd {
                                    dst: yt2,
                                    a: yt2,
                                    b: yt2,
                                });
                                self.push(Op::VCvtSi2Sd {
                                    dst: yt2,
                                    src: yt2,
                                    g: g_val,
                                });
                                self.push(Op::VUnpckLPd {
                                    dst: yt1,
                                    a: yt1,
                                    b: yt2,
                                });
                                self.push(Op::VInsertF128 {
                                    dst: y_dst,
                                    a: y_dst,
                                    b: yt1,
                                    imm: 1,
                                });
                            }
                            _ => unreachable!(),
                        }
                    }
                }
                TOp::Aload => {
                    let al = aloads.iter().find(|a| a.idx == k).expect("aload");
                    self.push(Op::VLdPdI {
                        dst,
                        m: Mi {
                            base: al.base_g,
                            idx: al.neg_g,
                            scale: 8,
                            off: al.val_off,
                        },
                    });
                    self.push(Op::VPermQ {
                        dst,
                        src: dst,
                        imm: 0x1B,
                    });
                }
                TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv => {
                    let op = match ins.op {
                        TOp::Fadd => FOp::Add,
                        TOp::Fsub => FOp::Sub,
                        TOp::Fmul => FOp::Mul,
                        TOp::Fdiv => FOp::Div,
                        _ => unreachable!(),
                    };
                    let ya = ymm_of(ins.a);
                    let yb = ymm_of(ins.b);
                    self.push(Op::VFBinPd {
                        op,
                        dst,
                        a: ya,
                        b: yb,
                    });
                }
                TOp::Fsqrt => {
                    let ya = ymm_of(ins.a);
                    self.push(Op::VFSqrtPd { dst, src: ya });
                }
                TOp::Fneg => {
                    let ya = ymm_of(ins.a);
                    self.push(Op::VXorPd {
                        dst,
                        a: ya,
                        b: neg_mask_y.expect("neg mask"),
                    });
                }
                TOp::Fabs => {
                    let ya = ymm_of(ins.a);
                    self.push(Op::VAndPd {
                        dst,
                        a: ya,
                        b: abs_mask_y.expect("abs mask"),
                    });
                }
                _ => unreachable!(),
            }
        }

        // Exact sequential reduction into each reduction PHI (`(((s op t0) op t1) op t2) op t3`).
        for red in &red_phis {
            let yt = ymm_of(red.term);
            self.push(Op::FBin3 {
                op: red.op,
                dst: red.x,
                a: red.x,
                b: yt,
            });
            self.push(Op::VUnpckHPd {
                dst: yt1,
                a: yt,
                b: yt,
            });
            self.push(Op::FBin3 {
                op: red.op,
                dst: red.x,
                a: red.x,
                b: yt1,
            });
            self.push(Op::VExtractF128 {
                dst: yt2,
                src: yt,
                imm: 1,
            });
            self.push(Op::FBin3 {
                op: red.op,
                dst: red.x,
                a: red.x,
                b: yt2,
            });
            self.push(Op::VUnpckHPd {
                dst: yt1,
                a: yt2,
                b: yt2,
            });
            self.push(Op::FBin3 {
                op: red.op,
                dst: red.x,
                a: red.x,
                b: yt1,
            });
        }

        // Update iteration counter (if `+verify`), loop counter, and induction variables.
        if self.env.count_iterations {
            self.ld(7, W::B8, spill_m(ITER_SLOT));
            self.push(Op::Add(7, Src::Imm(4)));
            self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
        }
        self.push(Op::Sub(cnt_g, Src::Imm(4)));
        for iv in &iv_phis {
            self.push(Op::Add(iv.g, Src::Imm(4 * iv.step)));
        }
        if let Some(y4) = iv_f_step4_y {
            for &(_, _, y_ivf) in &iv_f_convs {
                self.push(Op::VFBinPd {
                    op: FOp::Add,
                    dst: y_ivf,
                    a: y_ivf,
                    b: y4,
                });
            }
        }
        self.br(Cc::Uge, cnt_g, Src::Imm(4), vec_head);

        self.bind(vec_bail);
        self.push(Op::VZeroUpper);
        self.bind(vec_skip);
    }

    /// Wave 13: exact integer-counted chunked pre-loop for pure float `for` loops with `PollClampPlan`
    /// (e.g. `micro/float_for`, `jit-trace/float_loop`).
    /// Guards at loop entry that `2 * step` and `2 * iv` are exact integers within safe bounds so
    /// `|2 * (iv + m * step)| < 2^51 < 2^53` for every iteration `m <= rem` (100% bit-exact IEEE-754,
    /// including exact half-integer steps like `0.5` and `-0.0` initial values).
    /// Bails cleanly to `skip` -> unmodified `pc_setup` + scalar loop whenever exactness fails,
    /// `< 4` iterations remain, or the budget cannot pay the next chunk.
    fn try_emit_exact_float_for(
        &mut self,
        loop_idx: usize,
        p: PollClampPlan,
    ) -> Result<bool, AsmError> {
        if self.env.exitstorm.is_some()
            || self.env.seg_oracle
            || self.env.lazy
            || self.ir.rec_call.is_some()
            || self.ir.rec_ret.is_some()
            || self.al.ins.len() != self.ir.ins.len()
        {
            return Ok(false);
        }
        let Some(bud_r) = self.env.budget_reg else {
            return Ok(false);
        };
        let n_ins = self.ir.ins.len();
        let loop_ref = REF_BIAS + loop_idx as Ref;
        let is_body_ref = |r: Ref| TraceIr::is_ins(r) && r > loop_ref;

        for k in loop_idx + 1..n_ins {
            if self.al.ins[k].npre != 0 || self.al.ins[k].npost != 0 || self.al.ins[k].has_stores()
            {
                return Ok(false);
            }
        }

        // 1. Collect 1..=4 Num PHIs.
        let mut first_body = loop_idx + 1;
        while first_body < n_ins && self.ir.ins[first_body].op == TOp::Phi {
            first_body += 1;
        }
        let n_phis = first_body - (loop_idx + 1);
        if n_phis == 0 || n_phis > 4 || first_body >= n_ins {
            return Ok(false);
        }
        struct FPhi {
            r: Ref,
            x: X,
            back: Ref,
            back_idx: usize,
        }
        let mut phis: Vec<FPhi> = Vec::with_capacity(n_phis);
        for k in loop_idx + 1..first_body {
            let ins = self.ir.ins[k];
            let Loc::X(x) = self.al.ins[k].dst else {
                return Ok(false);
            };
            if ins.t != Ty::Num || !is_body_ref(ins.b) {
                return Ok(false);
            }
            phis.push(FPhi {
                r: REF_BIAS + k as Ref,
                x,
                back: ins.b,
                back_idx: usize::from(ins.b - REF_BIAS),
            });
        }

        // 2. Last instruction must be `FCMP` `iv_back <= lim` (up) or `lim <= iv_back` (down).
        let exit_idx = n_ins - 1;
        let exit_ins = self.ir.ins[exit_idx];
        if exit_ins.op != TOp::Fcmp {
            return Ok(false);
        }
        let exit_bits = aux_bits(exit_ins.aux);
        if (exit_bits & 15) != 3 || ((exit_bits >> 4) & 1) == 0 {
            return Ok(false);
        }
        let mut iv_pos: Option<(usize, bool, Ref, usize)> = None;
        for (pi, phi) in phis.iter().enumerate() {
            if exit_ins.a == phi.back && exit_ins.b < loop_ref {
                iv_pos = Some((pi, true, exit_ins.b, 1));
                break;
            } else if exit_ins.b == phi.back && exit_ins.a < loop_ref {
                iv_pos = Some((pi, false, exit_ins.a, 0));
                break;
            }
        }
        let Some((iv_pi, up, lim_r, lim_op_k)) = iv_pos else {
            return Ok(false);
        };
        if self.ir.ty_of(lim_r) != Ty::Num {
            return Ok(false);
        }
        let iv_phi = &phis[iv_pi];
        if iv_phi.back_idx < first_body || iv_phi.back_idx >= exit_idx {
            return Ok(false);
        }
        let iv_bi = self.ir.ins[iv_phi.back_idx];
        if iv_bi.op != TOp::Fadd || iv_bi.t != Ty::Num || iv_bi.flags & F_GUARD != 0 {
            return Ok(false);
        }
        let (step_r, step_op_k) = if iv_bi.a == iv_phi.r && iv_bi.b < loop_ref {
            (iv_bi.b, 1usize)
        } else if iv_bi.b == iv_phi.r && iv_bi.a < loop_ref {
            (iv_bi.a, 0usize)
        } else {
            return Ok(false);
        };
        if self.ir.ty_of(step_r) != Ty::Num {
            return Ok(false);
        }

        // `iv_back` must only be used by `exit_idx` (and `iv_phi`).
        for k in first_body..exit_idx {
            let bi = self.ir.ins[k];
            let (ra, rb) = bi.op.ref_operands();
            if (ra && bi.a == iv_phi.back)
                || (rb && bi.b == iv_phi.back)
                || bi.third() == Some(iv_phi.back)
            {
                return Ok(false);
            }
        }

        // Non-IV PHIs must update in place with no back-edge moves, and no body op may read a
        // PHI after its own update writes it.
        for (pi, phi) in phis.iter().enumerate() {
            if pi == iv_pi {
                continue;
            }
            if phi.back_idx < first_body
                || phi.back_idx >= exit_idx
                || self.al.ins[phi.back_idx].dst != Loc::X(phi.x)
            {
                return Ok(false);
            }
            for k in phi.back_idx + 1..exit_idx {
                let bi = self.ir.ins[k];
                let (ra, rb) = bi.op.ref_operands();
                if (ra && bi.a == phi.r) || (rb && bi.b == phi.r) || bi.third() == Some(phi.r) {
                    return Ok(false);
                }
            }
        }
        // Only the IV PHI may appear in `al.backedge_seq`.
        for m in &self.al.backedge_seq {
            if m.dst != Loc::X(iv_phi.x) {
                return Ok(false);
            }
        }

        // 3. Validate all body ops in `first_body..exit_idx`.
        let mut live_x_mask: u16 = 0;
        for phi in &phis {
            live_x_mask |= 1 << phi.x;
        }
        for &(_, lx) in &self.loop_fconsts {
            live_x_mask |= 1 << lx;
        }
        let mut fconsts: Vec<u64> = Vec::new();
        let mut body_ops: Vec<usize> = Vec::new();
        let record_loc = |l: Loc, fc: &mut Vec<u64>, mask: &mut u16| -> bool {
            match l {
                Loc::X(x) => {
                    *mask |= 1 << x;
                    true
                }
                Loc::Const(c) => {
                    let b = self.kbits_of(c);
                    if let Some(&(_, lx)) = self.loop_fconsts.iter().find(|&&(cb, _)| cb == b) {
                        *mask |= 1 << lx;
                    } else if !fc.contains(&b) {
                        fc.push(b);
                    }
                    true
                }
                _ => false,
            }
        };
        if !record_loc(
            self.al.ins[exit_idx].ops[lim_op_k],
            &mut fconsts,
            &mut live_x_mask,
        ) {
            return Ok(false);
        }
        if !record_loc(
            self.al.ins[iv_phi.back_idx].ops[step_op_k],
            &mut fconsts,
            &mut live_x_mask,
        ) {
            return Ok(false);
        }
        for k in first_body..exit_idx {
            if k == p.poll_idx || k == p.budget_idx || k == iv_phi.back_idx {
                continue;
            }
            let ins = self.ir.ins[k];
            if ins.flags & F_GUARD != 0 || ins.t != Ty::Num {
                return Ok(false);
            }
            if !matches!(
                ins.op,
                TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv | TOp::Fsqrt
            ) {
                return Ok(false);
            }
            let Loc::X(d) = self.al.ins[k].dst else {
                return Ok(false);
            };
            live_x_mask |= 1 << d;
            let (ra, rb) = ins.op.ref_operands();
            let ops = self.al.ins[k].ops;
            if ra && !record_loc(ops[0], &mut fconsts, &mut live_x_mask) {
                return Ok(false);
            }
            if rb && !record_loc(ops[1], &mut fconsts, &mut live_x_mask) {
                return Ok(false);
            }
            body_ops.push(k);
        }

        // 4. Allocate free GPRs (`r_rem`, `r_cnt`) and free XMMs (scratch + constants + X0/X1 saves).
        let mut live_g_mask: u16 = 1 << bud_r;
        for k in first_body..n_ins {
            let bi = self.ir.ins[k];
            if bi.flags & F_GUARD != 0 || matches!(bi.op, TOp::Poll | TOp::Budget) {
                let s = aux_snap(bi.aux) as usize;
                if let Some(es) = self.snaps.get(s) {
                    for sl in &es.slots {
                        if let ValSrc::Reg(g) = sl.src {
                            live_g_mask |= 1 << g;
                        }
                        if let ValSrc::Reg(g) = sl.k {
                            live_g_mask |= 1 << g;
                        }
                    }
                }
            }
        }
        let mut free_g: Vec<V> = Vec::new();
        for g in [0u8, 1, 2, 3, 4, 6, 8, 9] {
            if live_g_mask & (1 << g) == 0 {
                free_g.push(g);
            }
        }
        if free_g.len() < 2 {
            return Ok(false);
        }
        let r_rem = free_g[0];
        let r_cnt = free_g[1];

        let mut free_x: Vec<X> = Vec::new();
        for x in 0..16u8 {
            if live_x_mask & (1 << x) == 0 {
                free_x.push(x);
            }
        }
        let mut pop_x = || free_x.pop();
        let Some(xt1) = pop_x() else { return Ok(false) };
        let Some(xt2) = pop_x() else { return Ok(false) };
        let save_x0 = if live_x_mask & 1 != 0 {
            let Some(s) = pop_x() else { return Ok(false) };
            Some(s)
        } else {
            None
        };
        let save_x1 = if live_x_mask & 2 != 0 {
            let Some(s) = pop_x() else { return Ok(false) };
            Some(s)
        } else {
            None
        };
        let mut const_xs: Vec<(u64, X)> = Vec::new();
        for &bits in &fconsts {
            if let Some(&(_, lx)) = self.loop_fconsts.iter().find(|&&(cb, _)| cb == bits) {
                const_xs.push((bits, lx));
            } else {
                let Some(cx) = pop_x() else { return Ok(false) };
                const_xs.push((bits, cx));
            }
        }
        let resolve_x = |l: Loc| -> X {
            match l {
                Loc::X(x) => x,
                Loc::Const(c) => {
                    let b = self.kbits_of(c);
                    self.loop_fconsts
                        .iter()
                        .find(|&&(cb, _)| cb == b)
                        .or_else(|| const_xs.iter().find(|&&(cb, _)| cb == b))
                        .expect("fc")
                        .1
                }
                _ => unreachable!(),
            }
        };
        let step_x = resolve_x(self.al.ins[iv_phi.back_idx].ops[step_op_k]);
        let lim_x = resolve_x(self.al.ins[exit_idx].ops[lim_op_k]);
        let iv_x = iv_phi.x;
        // Pre-resolve every body op so we don't keep an immutable borrow of `self` across `push`.
        enum ResolvedFop {
            Sqrt { d: X, a: X },
            Bin { op: FOp, d: X, a: X, b: X },
        }
        let mut resolved_ops: Vec<ResolvedFop> = Vec::with_capacity(body_ops.len());
        for &k in &body_ops {
            let ins = self.ir.ins[k];
            let Loc::X(d) = self.al.ins[k].dst else {
                unreachable!()
            };
            if d == step_x || d == lim_x {
                return Ok(false);
            }
            let ops = self.al.ins[k].ops;
            resolved_ops.push(match ins.op {
                TOp::Fsqrt => ResolvedFop::Sqrt {
                    d,
                    a: resolve_x(ops[0]),
                },
                TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv => ResolvedFop::Bin {
                    op: match ins.op {
                        TOp::Fadd => FOp::Add,
                        TOp::Fsub => FOp::Sub,
                        TOp::Fmul => FOp::Mul,
                        TOp::Fdiv => FOp::Div,
                        _ => unreachable!(),
                    },
                    d,
                    a: resolve_x(ops[0]),
                    b: resolve_x(ops[1]),
                },
                _ => unreachable!(),
            });
        }

        // 5. Emit entry exactness check (runs once per loop entry).
        let x_poll = self.plain_guard_label(p.poll_idx)?;
        let (entry_fail, skip, chunk_entry, chunk_repoll, inner, cnt_ok, no_cap) = (
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
        );
        // Load any non-hoisted float constants once (only into free XMMs, safe even on bail).
        for &(bits, cx) in &const_xs {
            if !self.loop_fconsts.iter().any(|&(_, lx)| lx == cx) {
                self.ldf_const(cx, bits);
            }
        }
        if let Some(s) = save_x0 {
            self.push(Op::MovF(s, 0));
        }
        if let Some(s) = save_x1 {
            self.push(Op::MovF(s, 1));
        }
        // Check `2 * step` is an exact non-zero integer in `[1, 2^24]` (or `[-2^24, -1]`).
        self.ldf_const(xt1, 2.0f64.to_bits());
        self.push(Op::FBin3 {
            op: FOp::Mul,
            dst: xt2,
            a: step_x,
            b: xt1,
        });
        self.push(Op::F2IExact {
            dst: r_cnt,
            src: xt2,
            to: entry_fail,
        });
        if up {
            self.br(Cc::Le, r_cnt, Src::Imm(0), entry_fail);
            self.br(Cc::Gt, r_cnt, Src::Imm(1 << 24), entry_fail);
        } else {
            self.br(Cc::Ge, r_cnt, Src::Imm(0), entry_fail);
            self.br(Cc::Lt, r_cnt, Src::Imm(-(1 << 24)), entry_fail);
        }
        // Check `2 * iv` is an exact integer in `[-2^48, 2^48]`.
        self.push(Op::FBin3 {
            op: FOp::Mul,
            dst: xt2,
            a: iv_x,
            b: xt1,
        });
        self.push(Op::F2IExact {
            dst: r_rem,
            src: xt2,
            to: entry_fail,
        });
        self.push(Op::Mov(7, 1u64 << 48));
        self.br(Cc::Gt, r_rem, Src::V(7), entry_fail);
        self.push(Op::Mov(7, (-(1i64 << 48)) as u64));
        self.br(Cc::Lt, r_rem, Src::V(7), entry_fail);
        // Estimate `rem = floor((lim - iv) / step) - 1`, capped at `2^26 - 1` so
        // `|2 * (iv + m * step)| <= 2^48 + 2^50 < 2^51 < 2^53` for all `m <= rem`.
        self.push(Op::FBin3 {
            op: FOp::Sub,
            dst: xt1,
            a: lim_x,
            b: iv_x,
        });
        self.push(Op::FBin3 {
            op: FOp::Div,
            dst: xt1,
            a: xt1,
            b: step_x,
        });
        self.push(Op::F2IFloor {
            dst: r_rem,
            src: xt1,
            to: entry_fail,
        });
        self.br(Cc::Lt, r_rem, Src::Imm(5), entry_fail);
        self.br(Cc::Le, r_rem, Src::Imm(1 << 26), no_cap);
        self.push(Op::Mov(r_rem, 1u64 << 26));
        self.bind(no_cap);
        self.push(Op::Sub(r_rem, Src::Imm(1)));
        // Safety-belt bound verification: `iv + rem * step <= lim` (up) or `lim <= iv + rem * step` (down).
        self.push(Op::I2Fx(xt1, r_rem));
        self.push(Op::FBin3 {
            op: FOp::Mul,
            dst: xt1,
            a: xt1,
            b: step_x,
        });
        self.push(Op::FBin3 {
            op: FOp::Add,
            dst: xt1,
            a: iv_x,
            b: xt1,
        });
        if up {
            self.push(Op::FBrNotX {
                cc: Cc::Le,
                a: xt1,
                b: lim_x,
                to: entry_fail,
            });
        } else {
            self.push(Op::FBrNotX {
                cc: Cc::Le,
                a: lim_x,
                b: xt1,
                to: entry_fail,
            });
        }
        // Restore X0/X1 before entering the chunked loop (they may be live PHIs/invariants).
        if let Some(s) = save_x0 {
            self.push(Op::MovF(0, s));
        }
        if let Some(s) = save_x1 {
            self.push(Op::MovF(1, s));
        }
        if !p.skip_init_poll {
            self.poll_ops(x_poll);
        }
        self.push(Op::Jmp(chunk_entry));

        // 6. Chunked exact inner loop.
        self.bind(chunk_repoll);
        self.br(Cc::Lt, r_rem, Src::Imm(4), skip);
        self.poll_ops(x_poll);
        self.bind(chunk_entry);
        self.push(Op::MovR(r_cnt, r_rem));
        self.push(Op::Mov(7, p.kmax as u64));
        self.br(Cc::Le, r_cnt, Src::V(7), cnt_ok);
        self.push(Op::MovR(r_cnt, 7));
        self.bind(cnt_ok);
        self.push(Op::MovR(7, r_cnt));
        if p.n > 0 && (p.n as u32).is_power_of_two() {
            let sh = (p.n as u32).trailing_zeros();
            if sh > 0 {
                self.push(Op::ShlI(7, sh as u8));
            }
        } else {
            self.push(Op::Mul(7, Src::Imm(p.n)));
        }
        self.br(Cc::Lt, bud_r, Src::V(7), skip);
        self.push(Op::Sub(bud_r, Src::V(7)));
        self.push(Op::Sub(r_rem, Src::V(r_cnt)));
        if self.env.count_iterations {
            self.ld(7, W::B8, spill_m(ITER_SLOT));
            self.push(Op::Add(7, Src::V(r_cnt)));
            self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
        }

        self.bind(inner);
        for rop in &resolved_ops {
            match *rop {
                ResolvedFop::Sqrt { d, a } => self.push(Op::FSqrt(d, a)),
                ResolvedFop::Bin { op, d, a, b } => self.push(Op::FBin3 { op, dst: d, a, b }),
            }
        }
        self.push(Op::FBin3 {
            op: FOp::Add,
            dst: iv_x,
            a: iv_x,
            b: step_x,
        });
        self.push(Op::Sub(r_cnt, Src::Imm(1)));
        self.br(Cc::Ne, r_cnt, Src::Imm(0), inner);
        self.push(Op::Jmp(chunk_repoll));

        self.bind(entry_fail);
        if let Some(s) = save_x0 {
            self.push(Op::MovF(0, s));
        }
        if let Some(s) = save_x1 {
            self.push(Op::MovF(1, s));
        }
        self.bind(skip);
        Ok(true)
    }

    /// Wave 14: hoisted-budget 2x ping-pong pre-loop for bounded `while` float loops under
    /// `PollClampPlan` (e.g. `jit-trace/short_inner`: `while k < 20 and zr*zr + zi*zi < 4.0 do ...`).
    /// Eliminates per-iteration `BUDGET`/`POLL` checks AND both `movaps` back-edge copies by
    /// alternating between `(phi0, phi1)` and `(alt0, alt1)`. Exact snapshots, budget refunds,
    /// and strict IEEE-754 bit-exactness are preserved on every exit.
    fn try_emit_bounded_while_fp(
        &mut self,
        loop_idx: usize,
        p: PollClampPlan,
    ) -> Result<bool, AsmError> {
        if self.env.exitstorm.is_some()
            || self.env.seg_oracle
            || self.env.lazy
            || self.ir.rec_call.is_some()
            || self.ir.rec_ret.is_some()
            || self.al.ins.len() != self.ir.ins.len()
        {
            return Ok(false);
        }
        let Some(bud_r) = self.env.budget_reg else {
            return Ok(false);
        };
        let n_ins = self.ir.ins.len();
        let loop_ref = REF_BIAS + loop_idx as Ref;
        let is_body_ref = |r: Ref| TraceIr::is_ins(r) && r > loop_ref;

        for k in loop_idx + 1..n_ins {
            if self.al.ins[k].npre != 0 || self.al.ins[k].npost != 0 || self.al.ins[k].has_stores()
            {
                return Ok(false);
            }
        }

        // 1. Collect PHIs: exactly 1 integer counter PHI (`step == +1`) + exactly 2 float PHIs.
        let mut first_body = loop_idx + 1;
        while first_body < n_ins && self.ir.ins[first_body].op == TOp::Phi {
            first_body += 1;
        }
        if first_body - (loop_idx + 1) != 3 || first_body >= n_ins {
            return Ok(false);
        }
        let mut k_phi: Option<(Ref, V, Ref)> = None;
        let mut fphis: Vec<(Ref, X, Ref)> = Vec::new();
        for k in loop_idx + 1..first_body {
            let ins = self.ir.ins[k];
            let r = REF_BIAS + k as Ref;
            if !is_body_ref(ins.b) {
                return Ok(false);
            }
            match (ins.t, self.al.ins[k].dst) {
                (Ty::Int, Loc::G(g)) if k_phi.is_none() => {
                    let bi = self.ir.at(ins.b);
                    if bi.op != TOp::Add || bi.flags & F_GUARD != 0 {
                        return Ok(false);
                    }
                    let ok_step = (bi.a == r && self.ir.as_int(bi.b) == Some(1))
                        || (bi.b == r && self.ir.as_int(bi.a) == Some(1));
                    if !ok_step || self.al.ins[usize::from(ins.b - REF_BIAS)].dst != Loc::G(g) {
                        return Ok(false);
                    }
                    k_phi = Some((r, g, ins.b));
                }
                (Ty::Num, Loc::X(x)) => {
                    fphis.push((r, x, ins.b));
                }
                _ => return Ok(false),
            }
        }
        let Some((k_r, k_g, k_back)) = k_phi else {
            return Ok(false);
        };
        if fphis.len() != 2 || fphis[0].1 == fphis[1].1 {
            return Ok(false);
        }

        // 2. Scan body: exactly 1 `LT k < K` guard right before all FP ops, 1 `FCMP` guard,
        //    pure `Ty::Num` FP ops, and `k_back = ADD k, #1`.
        let mut lt_info: Option<(usize, i32)> = None;
        let mut fcmp_info: Option<(usize, Cc, Ref, Ref)> = None;
        let mut fp_ops: Vec<usize> = Vec::new();
        for k in first_body..n_ins {
            if k == p.poll_idx || k == p.budget_idx {
                continue;
            }
            let r = REF_BIAS + k as Ref;
            if r == k_back {
                continue;
            }
            let ins = self.ir.ins[k];
            if ins.op == TOp::Lt
                && ins.flags & F_GUARD != 0
                && lt_info.is_none()
                && fp_ops.is_empty()
            {
                let Some(lim) = self.ir.as_int(ins.b) else {
                    return Ok(false);
                };
                if ins.a != k_r || !(2..=p.kmax).contains(&lim) {
                    return Ok(false);
                }
                let s = aux_snap(ins.aux) as usize;
                if self.ir.snaps.get(s).is_none_or(|sn| sn.refund != p.n) {
                    return Ok(false);
                }
                lt_info = Some((k, lim as i32));
                continue;
            }
            if ins.op == TOp::Fcmp && ins.flags & F_GUARD != 0 && fcmp_info.is_none() {
                let bits = aux_bits(ins.aux);
                let cc = match bits & 15 {
                    2 => Cc::Lt,
                    3 => Cc::Le,
                    4 => Cc::Gt,
                    5 => Cc::Ge,
                    _ => return Ok(false),
                };
                if (bits >> 4) & 1 == 0 {
                    return Ok(false);
                }
                if !is_body_ref(ins.a) && ins.a >= loop_ref {
                    return Ok(false);
                }
                if !is_body_ref(ins.b) && ins.b >= loop_ref {
                    return Ok(false);
                }
                fcmp_info = Some((k, cc, ins.a, ins.b));
                continue;
            }
            if ins.flags & F_GUARD != 0 || ins.t != Ty::Num {
                return Ok(false);
            }
            if !matches!(
                ins.op,
                TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv | TOp::Fsqrt
            ) {
                return Ok(false);
            }
            if !matches!(self.al.ins[k].dst, Loc::X(_)) {
                return Ok(false);
            }
            fp_ops.push(k);
        }
        let (Some((lt_idx, lim_k)), Some((fcmp_idx, fcmp_cc, fcmp_a, fcmp_b))) =
            (lt_info, fcmp_info)
        else {
            return Ok(false);
        };
        if fp_ops.is_empty() {
            return Ok(false);
        }
        // Only allow the two float PHIs' back-edges to be written by `fp_ops`.
        let p0_r = fphis[0].0;
        let p1_r = fphis[1].0;
        let p0_x = fphis[0].1;
        let p1_x = fphis[1].1;
        let p0_back = fphis[0].2;
        let p1_back = fphis[1].2;
        let p0_bi = usize::from(p0_back - REF_BIAS);
        let p1_bi = usize::from(p1_back - REF_BIAS);
        if !fp_ops.contains(&p0_bi)
            || !fp_ops.contains(&p1_bi)
            || p0_bi <= fcmp_idx
            || p1_bi <= fcmp_idx
        {
            return Ok(false);
        }
        // Neither `p0_back` nor `p1_back` may be read by another body op (Phase A/B write them directly into the alt pair).
        for &k in &fp_ops {
            let bi = self.ir.ins[k];
            let (ra, rb) = bi.op.ref_operands();
            if (ra && (bi.a == p0_back || bi.a == p1_back))
                || (rb && (bi.b == p0_back || bi.b == p1_back))
            {
                return Ok(false);
            }
        }

        // 3. Collect all live GPRs (need 1 free GPR for `r_rem`, plus `r_k0` if `count_iterations`).
        let mut live_g: u16 = (1 << bud_r) | (1 << k_g);
        for k in [p.poll_idx, lt_idx, fcmp_idx] {
            let s = aux_snap(self.ir.ins[k].aux) as usize;
            if let Some(es) = self.snaps.get(s) {
                for sl in &es.slots {
                    if let ValSrc::Reg(g) = sl.src {
                        live_g |= 1 << g;
                    }
                    if let ValSrc::Reg(g) = sl.k {
                        live_g |= 1 << g;
                    }
                }
            }
        }
        let mut free_g: Vec<V> = Vec::new();
        for g in [0u8, 1, 2, 3, 4, 6, 8, 9] {
            if live_g & (1 << g) == 0 {
                free_g.push(g);
            }
        }
        let need_g = if self.env.count_iterations { 2 } else { 1 };
        if free_g.len() < need_g {
            return Ok(false);
        }
        let r_rem = free_g[0];
        let r_k0 = if self.env.count_iterations {
            Some(free_g[1])
        } else {
            None
        };

        // 4. Collect used XMMs and constants; allocate 2 ping-pong alt regs + clean dst regs for body ops.
        let mut used_x: u16 = (1 << p0_x) | (1 << p1_x);
        for &(_, lx) in &self.loop_fconsts {
            used_x |= 1 << lx;
        }
        let mut fconsts: Vec<u64> = Vec::new();
        let note_op_loc = |l: Loc, mask: &mut u16, fc: &mut Vec<u64>| -> bool {
            match l {
                Loc::X(x) => {
                    *mask |= 1 << x;
                    true
                }
                Loc::Const(c) => {
                    let b = self.kbits_of(c);
                    if let Some(&(_, lx)) = self.loop_fconsts.iter().find(|&&(cb, _)| cb == b) {
                        *mask |= 1 << lx;
                    } else if !fc.contains(&b) {
                        fc.push(b);
                    }
                    true
                }
                _ => false,
            }
        };
        for &k in &fp_ops {
            let ins = self.ir.ins[k];
            let (ra, rb) = ins.op.ref_operands();
            let ops = self.al.ins[k].ops;
            if ra && !is_body_ref(ins.a) && !note_op_loc(ops[0], &mut used_x, &mut fconsts) {
                return Ok(false);
            }
            if rb && !is_body_ref(ins.b) && !note_op_loc(ops[1], &mut used_x, &mut fconsts) {
                return Ok(false);
            }
        }
        let fcmp_ops = self.al.ins[fcmp_idx].ops;
        if !is_body_ref(fcmp_a) && !note_op_loc(fcmp_ops[0], &mut used_x, &mut fconsts) {
            return Ok(false);
        }
        if !is_body_ref(fcmp_b) && !note_op_loc(fcmp_ops[1], &mut used_x, &mut fconsts) {
            return Ok(false);
        }
        // Snapshot of `fcmp_idx` must only read `k_phi`, `p0`, `p1`, invariants, or pre-`fcmp_idx` body refs.
        let fcmp_snap_id = aux_snap(self.ir.ins[fcmp_idx].aux);
        let mut fcmp_fixups: Vec<(X, X)> = Vec::new();
        let mut free_x: Vec<X> = (0..16u8).filter(|&x| used_x & (1 << x) == 0).collect();
        let Some(alt0_x) = free_x.pop() else {
            return Ok(false);
        };
        let Some(alt1_x) = free_x.pop() else {
            return Ok(false);
        };
        let mut const_xs: Vec<(u64, X)> = Vec::new();
        for &bits in &fconsts {
            if let Some(&(_, lx)) = self.loop_fconsts.iter().find(|&&(cb, _)| cb == bits) {
                const_xs.push((bits, lx));
            } else {
                let Some(cx) = free_x.pop() else {
                    return Ok(false);
                };
                const_xs.push((bits, cx));
            }
        }
        // Assign every intermediate body op its own clean XMM register (never colliding with p0/p1/alt0/alt1/consts/invs).
        let mut temp_pool = free_x;
        let mut body_dst: Vec<Option<X>> = vec![None; n_ins];
        let mut safe_temp_mask = used_x | (1 << alt0_x) | (1 << alt1_x);
        for &(_, cx) in &const_xs {
            safe_temp_mask |= 1 << cx;
        }
        for &k in &fp_ops {
            if k == p0_bi || k == p1_bi {
                continue;
            }
            let orig_d = match self.al.ins[k].dst {
                Loc::X(x) => x,
                _ => unreachable!(),
            };
            if safe_temp_mask & (1 << orig_d) == 0 {
                body_dst[k] = Some(orig_d);
                safe_temp_mask |= 1 << orig_d;
                temp_pool.retain(|&x| x != orig_d);
            } else if let Some(tx) = temp_pool.pop() {
                body_dst[k] = Some(tx);
                safe_temp_mask |= 1 << tx;
            } else {
                return Ok(false);
            }
        }
        // Verify `fcmp` snapshot entries that reference body ops map to exact expected XMMs.
        if let Some(locs) = self.al.snap_locs.get(fcmp_snap_id as usize) {
            for (ei, e) in self.ir.snap_entries(fcmp_snap_id).iter().enumerate() {
                if is_body_ref(e.r) && e.r != p0_r && e.r != p1_r && e.r != k_r {
                    let bx = usize::from(e.r - REF_BIAS);
                    let Some(cur_x) = body_dst[bx] else {
                        return Ok(false);
                    };
                    let Some(&Loc::X(want_x)) = locs.get(ei) else {
                        return Ok(false);
                    };
                    if cur_x != want_x {
                        fcmp_fixups.push((want_x, cur_x));
                    }
                }
            }
        }

        // Pre-resolve every body op for Phase A (`(p0, p1) -> (alt0, alt1)`) and Phase B (`(alt0, alt1) -> (p0, p1)`).
        enum PpOp {
            Sqrt { d: X, a: X },
            Bin { op: FOp, d: X, a: X, b: X },
        }
        let resolve_ref = |r: Ref, loc: Loc, ph0: X, ph1: X| -> Option<X> {
            if r == p0_r {
                return Some(ph0);
            }
            if r == p1_r {
                return Some(ph1);
            }
            if is_body_ref(r) {
                return body_dst[usize::from(r - REF_BIAS)];
            }
            match loc {
                Loc::X(x) => Some(x),
                Loc::Const(c) => {
                    let b = self.kbits_of(c);
                    self.loop_fconsts
                        .iter()
                        .find(|&&(cb, _)| cb == b)
                        .or_else(|| const_xs.iter().find(|&&(cb, _)| cb == b))
                        .map(|&(_, x)| x)
                }
                _ => None,
            }
        };
        let build_phase =
            |in0: X, in1: X, out0: X, out1: X| -> Option<(Vec<PpOp>, Vec<PpOp>, X, X)> {
                let mut pre = Vec::new();
                let mut post = Vec::new();
                for &k in &fp_ops {
                    let ins = self.ir.ins[k];
                    let ops = self.al.ins[k].ops;
                    let d = if k == p0_bi {
                        out0
                    } else if k == p1_bi {
                        out1
                    } else {
                        body_dst[k]?
                    };
                    let op = match ins.op {
                        TOp::Fsqrt => PpOp::Sqrt {
                            d,
                            a: resolve_ref(ins.a, ops[0], in0, in1)?,
                        },
                        TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv => PpOp::Bin {
                            op: match ins.op {
                                TOp::Fadd => FOp::Add,
                                TOp::Fsub => FOp::Sub,
                                TOp::Fmul => FOp::Mul,
                                TOp::Fdiv => FOp::Div,
                                _ => unreachable!(),
                            },
                            d,
                            a: resolve_ref(ins.a, ops[0], in0, in1)?,
                            b: resolve_ref(ins.b, ops[1], in0, in1)?,
                        },
                        _ => unreachable!(),
                    };
                    if k < fcmp_idx {
                        pre.push(op);
                    } else {
                        post.push(op);
                    }
                }
                let fa = resolve_ref(fcmp_a, fcmp_ops[0], in0, in1)?;
                let fb = resolve_ref(fcmp_b, fcmp_ops[1], in0, in1)?;
                Some((pre, post, fa, fb))
            };
        let Some((pre_a, post_a, fa_a, fb_a)) = build_phase(p0_x, p1_x, alt0_x, alt1_x) else {
            return Ok(false);
        };
        let Some((pre_b, post_b, fa_b, fb_b)) = build_phase(alt0_x, alt1_x, p0_x, p1_x) else {
            return Ok(false);
        };

        // 5. Emit entry check + 2x ping-pong loop!
        let x_poll = self.plain_guard_label(p.poll_idx)?;
        let x_lt = self.plain_guard_label(lt_idx)?;
        let x_fcmp = self.plain_guard_label(fcmp_idx)?;
        let (skip, phase_a, lt_exit_a, lt_exit_b, fcmp_exit_a, fcmp_exit_b) = (
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
        );
        let mul_n = |cx: &mut Self, r: V, n: i32| {
            if n > 0 && (n as u32).is_power_of_two() {
                let sh = (n as u32).trailing_zeros();
                if sh > 0 {
                    cx.push(Op::ShlI(r, sh as u8));
                }
            } else {
                cx.push(Op::Mul(r, Src::Imm(n)));
            }
        };

        // Load any non-hoisted float constants once into free XMMs.
        for &(bits, cx) in &const_xs {
            if !self.loop_fconsts.iter().any(|&(_, lx)| lx == cx) {
                self.ldf_const(cx, bits);
            }
        }
        // `rem = K - k`: must be in `1..=p.kmax`.
        self.push(Op::Mov(r_rem, lim_k as u64));
        self.push(Op::Sub(r_rem, Src::V(k_g)));
        self.br(Cc::Le, r_rem, Src::Imm(0), skip);
        self.br(Cc::Gt, r_rem, Src::Imm(p.kmax as i32), skip);
        // Check `bud_r >= (rem + 1) * p.n` (so every possible exit including `k == K` is paid for).
        self.push(Op::Lea(7, rm(r_rem, 1)));
        mul_n(self, 7, p.n);
        self.br(Cc::Lt, bud_r, Src::V(7), skip);
        if !p.skip_init_poll {
            self.poll_ops(x_poll);
        }
        // Charge `rem * p.n` up front.
        self.push(Op::Sub(7, Src::Imm(p.n)));
        self.push(Op::Sub(bud_r, Src::V(7)));
        if let Some(rk0) = r_k0 {
            self.push(Op::MovR(rk0, k_g));
        }

        // Phase A: reads `(p0, p1)`, writes next directly into `(alt0, alt1)`.
        self.head_pad();
        self.bind(phase_a);
        for op in &pre_a {
            match *op {
                PpOp::Sqrt { d, a } => self.push(Op::FSqrt(d, a)),
                PpOp::Bin { op, d, a, b } => self.push(Op::FBin3 { op, dst: d, a, b }),
            }
        }
        self.push(Op::FBrNotX {
            cc: fcmp_cc,
            a: fa_a,
            b: fb_a,
            to: fcmp_exit_a,
        });
        for op in &post_a {
            match *op {
                PpOp::Sqrt { d, a } => self.push(Op::FSqrt(d, a)),
                PpOp::Bin { op, d, a, b } => self.push(Op::FBin3 { op, dst: d, a, b }),
            }
        }
        self.push(Op::Add(k_g, Src::Imm(1)));
        self.br(Cc::Eq, k_g, Src::Imm(lim_k), lt_exit_b);

        // Phase B: reads `(alt0, alt1)`, writes next directly into `(p0, p1)`.
        for op in &pre_b {
            match *op {
                PpOp::Sqrt { d, a } => self.push(Op::FSqrt(d, a)),
                PpOp::Bin { op, d, a, b } => self.push(Op::FBin3 { op, dst: d, a, b }),
            }
        }
        self.push(Op::FBrNotX {
            cc: fcmp_cc,
            a: fa_b,
            b: fb_b,
            to: fcmp_exit_b,
        });
        for op in &post_b {
            match *op {
                PpOp::Sqrt { d, a } => self.push(Op::FSqrt(d, a)),
                PpOp::Bin { op, d, a, b } => self.push(Op::FBin3 { op, dst: d, a, b }),
            }
        }
        self.push(Op::Add(k_g, Src::Imm(1)));
        self.br(Cc::Ne, k_g, Src::Imm(lim_k), phase_a);

        // Exit `LT` from Phase B (`(p0, p1)` are already current).
        self.bind(lt_exit_a);
        if r_k0.is_some() {
            self.ld(7, W::B8, spill_m(ITER_SLOT));
            self.push(Op::Add(7, Src::V(r_rem)));
            self.push(Op::Add(7, Src::Imm(1)));
            self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
        }
        self.push(Op::Sub(bud_r, Src::Imm(p.n)));
        self.push(Op::Jmp(x_lt));

        // Exit `LT` from Phase A (`(alt0, alt1)` hold the latest PHIs).
        self.bind(lt_exit_b);
        self.push(Op::MovF(p0_x, alt0_x));
        self.push(Op::MovF(p1_x, alt1_x));
        self.push(Op::Jmp(lt_exit_a));

        // Exit `FCMP` from Phase B (`(alt0, alt1)` hold the current PHIs).
        self.bind(fcmp_exit_b);
        self.push(Op::MovF(p0_x, alt0_x));
        self.push(Op::MovF(p1_x, alt1_x));

        // Exit `FCMP` from Phase A (`(p0, p1)` are already current; refund `(K - 1 - k) * p.n`).
        self.bind(fcmp_exit_a);
        for &(want_x, cur_x) in &fcmp_fixups {
            self.push(Op::MovF(want_x, cur_x));
        }
        if let Some(rk0) = r_k0 {
            self.push(Op::MovR(r_rem, k_g));
            self.push(Op::Sub(r_rem, Src::V(rk0)));
            self.push(Op::Add(r_rem, Src::Imm(1)));
            self.ld(7, W::B8, spill_m(ITER_SLOT));
            self.push(Op::Add(7, Src::V(r_rem)));
            self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
        }
        self.push(Op::Mov(7, (lim_k - 1) as u64));
        self.push(Op::Sub(7, Src::V(k_g)));
        mul_n(self, 7, p.n);
        self.push(Op::Add(bud_r, Src::V(7)));
        self.push(Op::Jmp(x_fcmp));

        self.bind(skip);
        Ok(true)
    }

    /// 8x unrolled strided tag-only array fill pre-loop (e.g. sieve inner marking loop
    /// `for i = p*p, limit, p do is_prime[i] = false end`). Emits a single chunk bounds check
    /// (`j - 1 + 7 * step < asize`) and 8 byte stores per loop branch, bailing cleanly to the
    /// exact scalar loop on any remaining tail or bounds failure.
    fn try_emit_strided_tag_fill(&mut self, loop_idx: usize, p: BhPlan) {
        if !p.drop_poll
            || self.env.lazy
            || self.ir.rec_call.is_some()
            || self.ir.rec_ret.is_some()
            || self.al.ins.len() != self.ir.ins.len()
        {
            return;
        }
        let n_ins = self.ir.ins.len();
        let loop_ref = REF_BIAS + loop_idx as Ref;
        let is_body_ref = |r: Ref| TraceIr::is_ins(r) && r > loop_ref;
        for k in loop_idx + 1..n_ins {
            if self.al.ins[k].npre != 0 || self.al.ins[k].npost != 0 {
                return;
            }
        }
        let mut first_body = loop_idx + 1;
        while first_body < n_ins && self.ir.ins[first_body].op == TOp::Phi {
            first_body += 1;
        }
        // Exactly 2 PHIs: `cnt` (step -1) and `iv` (loop-invariant register step).
        if first_body != loop_idx + 3 {
            return;
        }
        let mut cnt_phi: Option<(Ref, V, Ref)> = None;
        let mut iv_phi: Option<(Ref, V, V, Ref)> = None;
        for k in loop_idx + 1..first_body {
            let ins = self.ir.ins[k];
            let r = REF_BIAS + k as Ref;
            let back = ins.b;
            if ins.t != Ty::Int || !is_body_ref(back) {
                return;
            }
            let Loc::G(g) = self.al.ins[k].dst else {
                return;
            };
            let bi = self.ir.at(back);
            if bi.op != TOp::Add || bi.flags & F_GUARD != 0 {
                return;
            }
            let back_idx = usize::from(back - REF_BIAS);
            if g == p.cnt && cnt_phi.is_none() {
                let step = if bi.a == r {
                    self.ir.as_int(bi.b)
                } else if bi.b == r {
                    self.ir.as_int(bi.a)
                } else {
                    None
                };
                if step == Some(-1) {
                    cnt_phi = Some((r, g, back));
                    continue;
                }
            }
            if iv_phi.is_some() {
                return;
            }
            let (step_r, step_op) = if bi.a == r && !is_body_ref(bi.b) && TraceIr::is_ins(bi.b) {
                (bi.b, 1)
            } else if bi.b == r && !is_body_ref(bi.a) && TraceIr::is_ins(bi.a) {
                (bi.a, 0)
            } else {
                return;
            };
            if self.ir.ty_of(step_r) != Ty::Int {
                return;
            }
            let Loc::G(step_g) = self.ops(back_idx)[step_op] else {
                return;
            };
            iv_phi = Some((r, g, step_g, back));
        }
        let (Some((cnt_r, cnt_g, cnt_back)), Some((iv_r, j_g, step_g, iv_back))) =
            (cnt_phi, iv_phi)
        else {
            return;
        };

        let mut idx_add: Option<Ref> = None;
        let mut bound_asize: Option<V> = None;
        let mut aref_r: Option<Ref> = None;
        let mut store_info: Option<(V, u8)> = None;
        let mut ne_seen = false;
        for k in first_body..n_ins {
            let ins = self.ir.ins[k];
            let r = REF_BIAS + k as Ref;
            if k == p.poll_idx || k == p.budget_idx || r == cnt_back || r == iv_back {
                continue;
            }
            if ins.op == TOp::Ne && ins.a == cnt_r && self.ir.as_int(ins.b) == Some(0) {
                if ne_seen {
                    return;
                }
                ne_seen = true;
                continue;
            }
            match ins.op {
                TOp::Add if ins.t == Ty::Int && ins.flags & F_GUARD == 0 => {
                    if idx_add.is_some() || ins.a != iv_r || self.ir.as_int(ins.b) != Some(-1) {
                        return;
                    }
                    idx_add = Some(r);
                }
                TOp::Ult if ins.flags & F_GUARD != 0 => {
                    if bound_asize.is_some() || is_body_ref(ins.b) || idx_add != Some(ins.a) {
                        return;
                    }
                    let Loc::G(ag) = self.ops(k)[1] else {
                        return;
                    };
                    bound_asize = Some(ag);
                }
                TOp::Aref => {
                    if aref_r.is_some()
                        || !self.al.fused[k]
                        || is_body_ref(ins.a)
                        || aref_disp(ins.aux) != 0
                        || idx_add != Some(ins.b)
                    {
                        return;
                    }
                    aref_r = Some(r);
                }
                TOp::Astore => {
                    if store_info.is_some() || aref_r != Some(ins.a) {
                        return;
                    }
                    let Loc::G(base_g) = self.ops(k)[0] else {
                        return;
                    };
                    let vt = self.ir.ty_of(ins.b);
                    if !matches!(vt, Ty::True | Ty::False) {
                        return;
                    }
                    let Some(tag) = tag_of(vt) else {
                        return;
                    };
                    store_info = Some((base_g, tag));
                }
                _ => return,
            }
        }
        let Some((base_g, tag)) = store_info else {
            return;
        };
        if !ne_seen {
            return;
        }
        let invariant_ok = |g: V| {
            g != 7
                && g != cnt_g
                && g != j_g
                && (first_body..n_ins).all(|k| self.al.ins[k].dst != Loc::G(g))
        };
        if !invariant_ok(base_g)
            || !invariant_ok(step_g)
            || bound_asize.is_some_and(|ag| !invariant_ok(ag))
        {
            return;
        }

        let vec_skip = self.label();
        let vec_head = self.label();
        let vec_bail = self.label();
        self.br(Cc::Ult, cnt_g, Src::Imm(8), vec_skip);
        if let Some(asize_g) = bound_asize {
            // Require `1 <= step < 2^26` and `j - 1 < asize` (u32) so `j - 1 + 7*step` cannot overflow.
            self.br(Cc::Le, step_g, Src::Imm(0), vec_skip);
            self.br(Cc::Uge, step_g, Src::Imm(1 << 26), vec_skip);
            self.push(Op::Lea(7, rm(j_g, -1)));
            self.br(Cc::Uge, 7, Src::V(asize_g), vec_skip);
        }
        self.bind(vec_head);
        if let Some(asize_g) = bound_asize {
            self.push(Op::MovR(7, step_g));
            self.push(Op::ShlI(7, 3));
            self.push(Op::Sub(7, Src::V(step_g)));
            self.push(Op::Add(7, Src::V(j_g)));
            self.push(Op::Sub(7, Src::Imm(1)));
            self.br(Cc::Uge, 7, Src::V(asize_g), vec_bail);
        }
        for _ in 0..8 {
            self.push(Op::StI {
                w: W::B1,
                m: Mi {
                    base: base_g,
                    idx: j_g,
                    scale: 1,
                    off: 3,
                },
                src: Src::Imm(i32::from(tag)),
            });
            self.push(Op::Add(j_g, Src::V(step_g)));
        }
        if self.env.count_iterations {
            self.ld(7, W::B8, spill_m(ITER_SLOT));
            self.push(Op::Add(7, Src::Imm(8)));
            self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
        }
        self.push(Op::Sub(cnt_g, Src::Imm(8)));
        self.br(Cc::Uge, cnt_g, Src::Imm(8), vec_head);
        self.bind(vec_bail);
        self.bind(vec_skip);
    }

    /// 8x unrolled strided tag-only array fill pre-loop for 1-PHI peeled `while` loops
    /// (`while j <= lim do flags[j] = true/false; j = j + step end`, Lua 5.5 packed tags only).
    /// Bails cleanly to the scalar `loop_l` on any tail `< 8`, interrupt, budget exhaustion, or guard failure.
    fn try_emit_while_strided_tag_fill(&mut self, loop_idx: usize) -> bool {
        if cfg!(rustynail_lua54)
            || !self.env.avx2_vec
            || self.env.lazy
            || self.ir.rec_call.is_some()
            || self.ir.rec_ret.is_some()
            || self.al.ins.len() != self.ir.ins.len()
        {
            return false;
        }
        let Some(br) = self.env.budget_reg else {
            return false;
        };
        let n_ins = self.ir.ins.len();
        let loop_ref = REF_BIAS + loop_idx as Ref;
        let is_body_ref = |r: Ref| TraceIr::is_ins(r) && r > loop_ref;
        for k in loop_idx + 1..n_ins {
            if self.al.ins[k].npre != 0 || self.al.ins[k].npost != 0 {
                return false;
            }
        }
        let mut first_body = loop_idx + 1;
        while first_body < n_ins && self.ir.ins[first_body].op == TOp::Phi {
            first_body += 1;
        }
        // Exactly 1 PHI: `iv` (`j_g`).
        if first_body != loop_idx + 2 {
            return false;
        }
        let phi_ins = self.ir.ins[loop_idx + 1];
        let iv_r = REF_BIAS + (loop_idx + 1) as Ref;
        let back = phi_ins.b;
        if phi_ins.t != Ty::Int || !is_body_ref(back) {
            return false;
        }
        let Loc::G(j_g) = self.al.ins[loop_idx + 1].dst else {
            return false;
        };
        let back_idx = usize::from(back - REF_BIAS);
        let bi = self.ir.ins[back_idx];
        if bi.op != TOp::Add || bi.t != Ty::Int || bi.flags & F_GUARD != 0 {
            return false;
        }
        enum Step {
            One,
            Reg(V),
        }
        let step = if bi.a == iv_r && self.ir.as_int(bi.b) == Some(1) {
            Step::One
        } else if bi.b == iv_r && self.ir.as_int(bi.a) == Some(1) {
            Step::One
        } else if bi.a == iv_r && !is_body_ref(bi.b) && TraceIr::is_ins(bi.b) {
            if self.ir.ty_of(bi.b) != Ty::Int {
                return false;
            }
            let Loc::G(sg) = self.ops(back_idx)[1] else {
                return false;
            };
            Step::Reg(sg)
        } else if bi.b == iv_r && !is_body_ref(bi.a) && TraceIr::is_ins(bi.a) {
            if self.ir.ty_of(bi.a) != Ty::Int {
                return false;
            }
            let Loc::G(sg) = self.ops(back_idx)[0] else {
                return false;
            };
            Step::Reg(sg)
        } else {
            return false;
        };

        let mut poll_seen = false;
        let mut budget_n: Option<i32> = None;
        let mut lim_g: Option<V> = None;
        let mut idx_add: Option<Ref> = None;
        let mut asize_g: Option<V> = None;
        let mut aref_r: Option<Ref> = None;
        let mut store_info: Option<(V, u8)> = None;
        for k in first_body..n_ins {
            let ins = self.ir.ins[k];
            let r = REF_BIAS + k as Ref;
            if r == back {
                continue;
            }
            match ins.op {
                TOp::Poll if !poll_seen => {
                    poll_seen = true;
                }
                TOp::Budget if budget_n.is_none() => {
                    let nb = i32::from(ins.a);
                    if nb <= 0 || nb * 8 > 1024 {
                        return false;
                    }
                    budget_n = Some(nb);
                }
                TOp::Le
                    if ins.flags & F_GUARD != 0
                        && lim_g.is_none()
                        && ins.a == iv_r
                        && !is_body_ref(ins.b) =>
                {
                    let Loc::G(lg) = self.ops(k)[1] else {
                        return false;
                    };
                    lim_g = Some(lg);
                }
                TOp::Add
                    if ins.t == Ty::Int
                        && ins.flags & F_GUARD == 0
                        && idx_add.is_none()
                        && ins.a == iv_r
                        && self.ir.as_int(ins.b) == Some(-1) =>
                {
                    idx_add = Some(r);
                }
                TOp::Ult
                    if ins.flags & F_GUARD != 0
                        && asize_g.is_none()
                        && idx_add == Some(ins.a)
                        && !is_body_ref(ins.b) =>
                {
                    let Loc::G(ag) = self.ops(k)[1] else {
                        return false;
                    };
                    asize_g = Some(ag);
                }
                TOp::Aref
                    if aref_r.is_none()
                        && self.al.fused[k]
                        && !is_body_ref(ins.a)
                        && aref_disp(ins.aux) == 0
                        && idx_add == Some(ins.b) =>
                {
                    aref_r = Some(r);
                }
                TOp::Astore if store_info.is_none() && aref_r == Some(ins.a) => {
                    let Loc::G(base_g) = self.ops(k)[0] else {
                        return false;
                    };
                    let vt = self.ir.ty_of(ins.b);
                    if !matches!(vt, Ty::True | Ty::False) {
                        return false;
                    }
                    let Some(tag) = tag_of(vt) else {
                        return false;
                    };
                    store_info = Some((base_g, tag));
                }
                _ => return false,
            }
        }
        let (true, Some(nb), Some(lim_g), Some(asize_g), Some((base_g, tag))) =
            (poll_seen, budget_n, lim_g, asize_g, store_info)
        else {
            return false;
        };
        let invariant_ok = |g: V| {
            g != 7
                && g != j_g
                && g != br
                && (first_body..n_ins).all(|k| self.al.ins[k].dst != Loc::G(g))
        };
        if !invariant_ok(base_g) || !invariant_ok(lim_g) || !invariant_ok(asize_g) {
            return false;
        }
        if let Step::Reg(sg) = step {
            if !invariant_ok(sg) {
                return false;
            }
        }

        let (vec_skip, vec_head, vec_undo_budget, vec_bail) =
            (self.label(), self.label(), self.label(), self.label());
        // Check `j >= 1` and `lim >= 0`.
        self.br(Cc::Lt, j_g, Src::Imm(1), vec_skip);
        self.br(Cc::Lt, lim_g, Src::Imm(0), vec_skip);
        if let Step::Reg(sg) = step {
            self.br(Cc::Le, sg, Src::Imm(0), vec_skip);
            self.br(Cc::Uge, sg, Src::Imm(1 << 26), vec_skip);
        }
        self.bind(vec_head);
        // Interrupt check per 8-iteration chunk.
        if let Some(off) = self.env.poll_off {
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: M {
                    base: Base::Cnt,
                    off,
                },
                imm: 0,
                to: vec_bail,
            });
        } else if self.env.interrupt != 0 {
            self.push(Op::Mov(7, self.env.interrupt));
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: M {
                    base: Base::Reg(7),
                    off: 0,
                },
                imm: 0,
                to: vec_bail,
            });
        }
        match step {
            Step::One => {
                // `lim - j >= 7` (overflow-safe since `j >= 1` and `lim >= 0`).
                self.push(Op::MovR(7, lim_g));
                self.push(Op::Sub(7, Src::V(j_g)));
                self.br(Cc::Lt, 7, Src::Imm(7), vec_bail);
                // `j + 6 < asize` (guarantees all 8 indices `j-1..j+6 < asize`).
                self.br(Cc::Uge, j_g, Src::V(asize_g), vec_bail);
                self.push(Op::Lea(7, rm(j_g, 6)));
                self.br(Cc::Uge, 7, Src::V(asize_g), vec_bail);
            }
            Step::Reg(sg) => {
                // First ensure `j < asize` (u32), so `j + 7*step < 2^32` cannot overflow `i64`.
                self.br(Cc::Uge, j_g, Src::V(asize_g), vec_bail);
                self.push(Op::MovR(7, sg));
                self.push(Op::ShlI(7, 3));
                self.push(Op::Sub(7, Src::V(sg)));
                self.push(Op::Add(7, Src::V(j_g)));
                self.br(Cc::Gt, 7, Src::V(lim_g), vec_bail);
                self.push(Op::Sub(7, Src::Imm(1)));
                self.br(Cc::Uge, 7, Src::V(asize_g), vec_bail);
            }
        }
        self.push(Op::SubJl {
            d: br,
            imm: 8 * nb,
            to: vec_undo_budget,
        });
        match step {
            Step::One => {
                let tag8 = u64::from(tag) * 0x0101_0101_0101_0101u64;
                self.push(Op::Mov(7, tag8));
                self.push(Op::StI {
                    w: W::B8,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 3,
                    },
                    src: Src::V(7),
                });
                self.push(Op::Add(j_g, Src::Imm(8)));
            }
            Step::Reg(sg) => {
                for _ in 0..8 {
                    self.push(Op::StI {
                        w: W::B1,
                        m: Mi {
                            base: base_g,
                            idx: j_g,
                            scale: 1,
                            off: 3,
                        },
                        src: Src::Imm(i32::from(tag)),
                    });
                    self.push(Op::Add(j_g, Src::V(sg)));
                }
            }
        }
        if self.env.count_iterations {
            self.ld(7, W::B8, spill_m(ITER_SLOT));
            self.push(Op::Add(7, Src::Imm(8)));
            self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
        }
        self.push(Op::Jmp(vec_head));
        self.bind(vec_undo_budget);
        self.push(Op::Add(br, Src::Imm(8 * nb)));
        self.bind(vec_bail);
        self.bind(vec_skip);
        true
    }

    /// 8-wide / 16-wide AVX2 SIMD vectorization for dense integer array reductions (`s = s +/- a[i]`)
    /// and array fills (`a[i] = i`, `a[i] = const`, `a[i] = true/false`), supporting both hoisted
    /// bounds and in-body `ULT(i - 1, asize)` growing-array guards. Falls back cleanly to the
    /// unmodified scalar loop (`loop_l`) for the tail iterations or any tag / bounds bailout.
    fn try_emit_avx2_int_loop(&mut self, loop_idx: usize, p: BhPlan) {
        if !p.drop_poll
            || self.env.lazy
            || self.ir.rec_call.is_some()
            || self.ir.rec_ret.is_some()
            || self.al.ins.len() != self.ir.ins.len()
        {
            return;
        }
        let n_ins = self.ir.ins.len();
        let loop_ref = REF_BIAS + loop_idx as Ref;
        let is_body_ref = |r: Ref| TraceIr::is_ins(r) && r > loop_ref;

        for k in loop_idx + 1..n_ins {
            if self.al.ins[k].npre != 0 || self.al.ins[k].npost != 0 {
                return;
            }
        }

        // 1. Classify all loop PHIs (all must be Ty::Int in GPRs).
        #[derive(Clone, Copy)]
        struct IvPhi {
            r: Ref,
            g: V,
            step: i32,
            init: Ref,
            back: Ref,
        }
        #[derive(Clone, Copy)]
        struct IntRed {
            r: Ref,
            g: V,
            is_sub: bool,
            term: Ref,
            back: Ref,
        }
        let mut first_body = loop_idx + 1;
        while first_body < n_ins && self.ir.ins[first_body].op == TOp::Phi {
            first_body += 1;
        }
        if first_body == loop_idx + 1 {
            return;
        }
        let mut cnt_phi: Option<(Ref, V, Ref)> = None;
        let mut iv_phis: Vec<IvPhi> = Vec::new();
        let mut int_red: Option<IntRed> = None;
        for k in loop_idx + 1..first_body {
            let ins = self.ir.ins[k];
            let r = REF_BIAS + k as Ref;
            let back = ins.b;
            if ins.t != Ty::Int || !is_body_ref(back) {
                return;
            }
            let Loc::G(g) = self.al.ins[k].dst else {
                return;
            };
            let bi = self.ir.at(back);
            if bi.flags & F_GUARD != 0 {
                return;
            }
            if bi.op == TOp::Add {
                let step = if bi.a == r {
                    self.ir.as_int(bi.b)
                } else if bi.b == r {
                    self.ir.as_int(bi.a)
                } else {
                    None
                };
                if let Some(step) = step.filter(|&s| s == 1 || s == -1) {
                    if g == p.cnt && step == -1 && cnt_phi.is_none() {
                        cnt_phi = Some((r, g, back));
                    } else {
                        iv_phis.push(IvPhi {
                            r,
                            g,
                            step: step as i32,
                            init: ins.a,
                            back,
                        });
                    }
                    continue;
                }
            }
            // Otherwise check if this is an integer ADD/SUB reduction PHI.
            if int_red.is_some() {
                return;
            }
            let (is_sub, term) = match bi.op {
                TOp::Add if bi.a == r => (false, bi.b),
                TOp::Add if bi.b == r => (false, bi.a),
                TOp::Sub if bi.a == r => (true, bi.b),
                _ => return,
            };
            if !is_body_ref(term) {
                return;
            }
            int_red = Some(IntRed {
                r,
                g,
                is_sub,
                term,
                back,
            });
        }
        let Some((cnt_r, cnt_g, cnt_back)) = cnt_phi else {
            return;
        };
        if !iv_phis.iter().any(|iv| iv.step == 1) {
            return;
        }
        if let Some(red) = int_red {
            for k in first_body..n_ins {
                let r = REF_BIAS + k as Ref;
                if r == red.back {
                    continue;
                }
                let bi = self.ir.ins[k];
                let (ra, rb) = bi.op.ref_operands();
                if (ra && bi.a == red.r) || (rb && bi.b == red.r) || bi.third() == Some(red.r) {
                    return;
                }
            }
        }

        // 2. Validate every body instruction.
        enum FillVal {
            TagOnly(u8),
            IvInt,
            ConstG(u8, V),
            ConstX(u8, X),
            ConstImm(u8, u64),
        }
        enum Kind {
            Sum {
                red: IntRed,
                base_g: V,
                j_g: V,
                neg_g: V,
            },
            Fill {
                base_g: V,
                j_g: V,
                neg_g: Option<V>,
                val: FillVal,
            },
            ShiftCmp {
                base_g: V,
                j_g: V,
                neg_g: V,
                piv_g: V,
                piv_gt_val: bool,
            },
            TagScan {
                base_g: V,
                j_g: V,
                tag: u8,
            },
        }
        let mut idx_add: Option<(Ref, IvPhi)> = None;
        let mut bound_ult: Option<(V, V)> = None;
        let mut aref_info: Option<(Ref, Ref, IvPhi, Option<IvPhi>)> = None;
        let mut aref_nxt: Option<(Ref, Ref, IvPhi, IvPhi)> = None;
        let mut shift_aload: Option<(Ref, V)> = None;
        let mut shift_cmp: Option<(Ref, V, bool)> = None;
        let mut shift_st_cur = false;
        let mut shift_st_nxt = false;
        let mut kind: Option<Kind> = None;
        let mut ne_seen = false;
        for k in first_body..n_ins {
            let ins = self.ir.ins[k];
            let r = REF_BIAS + k as Ref;
            if k == p.poll_idx || k == p.budget_idx {
                continue;
            }
            if ins.op == TOp::Ne && ins.a == cnt_r && self.ir.as_int(ins.b) == Some(0) {
                if ne_seen {
                    return;
                }
                ne_seen = true;
                continue;
            }
            if r == cnt_back
                || iv_phis.iter().any(|iv| iv.back == r)
                || int_red.is_some_and(|red| red.back == r)
            {
                continue;
            }
            match ins.op {
                TOp::Add if ins.t == Ty::Int && ins.flags & F_GUARD == 0 => {
                    if idx_add.is_some() || self.ir.as_int(ins.b) != Some(-1) {
                        return;
                    }
                    let Some(&j_phi) = iv_phis.iter().find(|iv| iv.r == ins.a && iv.step == 1)
                    else {
                        return;
                    };
                    idx_add = Some((r, j_phi));
                }
                TOp::Ult if ins.flags & F_GUARD != 0 => {
                    if bound_ult.is_some() || is_body_ref(ins.b) {
                        return;
                    }
                    let Some((idx_r, j_phi)) = idx_add else {
                        return;
                    };
                    if ins.a != idx_r {
                        return;
                    }
                    let Loc::G(bg) = self.ops(k)[1] else {
                        return;
                    };
                    if bg == cnt_g
                        || bg == 7
                        || iv_phis.iter().any(|iv| iv.g == bg)
                        || int_red.is_some_and(|red| red.g == bg)
                    {
                        return;
                    }
                    bound_ult = Some((j_phi.g, bg));
                }
                TOp::Aref => {
                    if !self.al.fused[k] || is_body_ref(ins.a) {
                        return;
                    }
                    let disp = aref_disp(ins.aux);
                    if disp == 0 && aref_info.is_none() {
                        let Some((idx_r, j_phi)) = idx_add else {
                            return;
                        };
                        if ins.b != idx_r {
                            return;
                        }
                        let neg_phi = match ins.third() {
                            Some(nr) => {
                                let Some(&np) =
                                    iv_phis.iter().find(|iv| iv.r == nr && iv.step == -1)
                                else {
                                    return;
                                };
                                if !TraceIr::is_ins(np.init)
                                    || self.ir.at(np.init).op != TOp::Neg
                                    || self.ir.at(np.init).a != j_phi.init
                                {
                                    return;
                                }
                                Some(np)
                            }
                            None => None,
                        };
                        aref_info = Some((r, ins.a, j_phi, neg_phi));
                    } else if disp == -1 && aref_nxt.is_none() && int_red.is_none() {
                        let Some((_, base_r, j_phi, Some(neg_phi))) = aref_info else {
                            return;
                        };
                        if ins.a != base_r || ins.b != j_phi.r || ins.third() != Some(neg_phi.r) {
                            return;
                        }
                        aref_nxt = Some((r, ins.a, j_phi, neg_phi));
                    } else {
                        return;
                    }
                }
                TOp::Aload => {
                    if aux_bits(ins.aux) & 1 == 0 {
                        return;
                    }
                    if int_red.is_none()
                        && aref_nxt.is_none()
                        && kind.is_none()
                        && matches!(ins.t, Ty::False | Ty::True)
                        && ins.flags & F_ANYSTR == 0
                    {
                        let Some((ar_r, _, j_phi, _)) = aref_info else {
                            return;
                        };
                        if ins.a != ar_r {
                            return;
                        }
                        let Loc::G(base_g) = self.ops(k)[0] else {
                            return;
                        };
                        let Some(tag) = tag_of(ins.t) else {
                            return;
                        };
                        kind = Some(Kind::TagScan {
                            base_g,
                            j_g: j_phi.g,
                            tag,
                        });
                        continue;
                    }
                    if ins.t != Ty::Int {
                        return;
                    }
                    if let Some(red) = int_red {
                        if kind.is_some() || red.term != r {
                            return;
                        }
                        let Some((ar_r, _, j_phi, Some(neg_phi))) = aref_info else {
                            return;
                        };
                        if ins.a != ar_r {
                            return;
                        }
                        let Loc::G(base_g) = self.ops(k)[0] else {
                            return;
                        };
                        kind = Some(Kind::Sum {
                            red,
                            base_g,
                            j_g: j_phi.g,
                            neg_g: neg_phi.g,
                        });
                    } else {
                        let Some((an_r, _, _, _)) = aref_nxt else {
                            return;
                        };
                        if shift_aload.is_some() || ins.a != an_r {
                            return;
                        }
                        let Loc::G(base_g) = self.ops(k)[0] else {
                            return;
                        };
                        shift_aload = Some((r, base_g));
                    }
                }
                TOp::Lt | TOp::Gt if ins.flags & F_GUARD != 0 && int_red.is_none() => {
                    let Some((al_r, _)) = shift_aload else {
                        return;
                    };
                    if shift_cmp.is_some() {
                        return;
                    }
                    let (piv_r, piv_op_idx, piv_gt_val) = if ins.a == al_r && !is_body_ref(ins.b) {
                        (ins.b, 1, ins.op == TOp::Lt)
                    } else if ins.b == al_r && !is_body_ref(ins.a) {
                        (ins.a, 0, ins.op == TOp::Gt)
                    } else {
                        return;
                    };
                    if self.ir.ty_of(piv_r) != Ty::Int {
                        return;
                    }
                    let Loc::G(piv_g) = self.ops(k)[piv_op_idx] else {
                        return;
                    };
                    shift_cmp = Some((piv_r, piv_g, piv_gt_val));
                }
                TOp::Astore => {
                    if int_red.is_some() {
                        return;
                    }
                    if let (
                        Some((ac_r, _, _, _)),
                        Some((an_r, _, _, _)),
                        Some((al_r, _)),
                        Some((piv_r, _, _)),
                    ) = (aref_info, aref_nxt, shift_aload, shift_cmp)
                    {
                        if ins.a == ac_r && ins.b == al_r && !shift_st_cur {
                            shift_st_cur = true;
                            continue;
                        }
                        if ins.a == an_r && ins.b == piv_r && !shift_st_nxt {
                            shift_st_nxt = true;
                            continue;
                        }
                        return;
                    }
                    if kind.is_some() {
                        return;
                    }
                    let Some((ar_r, _, j_phi, neg_phi)) = aref_info else {
                        return;
                    };
                    if ins.a != ar_r {
                        return;
                    }
                    let ops = self.ops(k);
                    let Loc::G(base_g) = ops[0] else {
                        return;
                    };
                    let vt = self.ir.ty_of(ins.b);
                    let Some(tag) = tag_of(vt) else {
                        return;
                    };
                    let val = match vt {
                        Ty::True | Ty::False => FillVal::TagOnly(tag),
                        Ty::Int if ins.b == j_phi.r => {
                            if neg_phi.is_none() {
                                return;
                            }
                            FillVal::IvInt
                        }
                        Ty::Int | Ty::Num if !is_body_ref(ins.b) => {
                            if neg_phi.is_none() {
                                return;
                            }
                            match ops[2] {
                                Loc::G(vg) if vt == Ty::Int => FillVal::ConstG(tag, vg),
                                Loc::X(vx) if vt == Ty::Num => FillVal::ConstX(tag, vx),
                                Loc::Const(kr) => FillVal::ConstImm(tag, self.kbits_of(kr)),
                                _ => return,
                            }
                        }
                        _ => return,
                    };
                    kind = Some(Kind::Fill {
                        base_g,
                        j_g: j_phi.g,
                        neg_g: neg_phi.map(|p| p.g),
                        val,
                    });
                }
                _ => return,
            }
        }
        if kind.is_none()
            && bound_ult.is_none()
            && shift_st_cur
            && shift_st_nxt
            && !mutants::active("aidx_disp_ignored")
            && !mutants::active("aidx_off8")
        {
            if let (
                Some((_, _, j_phi, Some(neg_phi))),
                Some((_, base_g)),
                Some((_, piv_g, piv_gt_val)),
            ) = (aref_info, shift_aload, shift_cmp)
            {
                let clob = |g: V| {
                    g == 7
                        || g == cnt_g
                        || iv_phis.iter().any(|iv| iv.g == g)
                        || (first_body..n_ins).any(|k| self.al.ins[k].dst == Loc::G(g))
                };
                if !clob(base_g) && !clob(piv_g) && base_g != piv_g {
                    kind = Some(Kind::ShiftCmp {
                        base_g,
                        j_g: j_phi.g,
                        neg_g: neg_phi.g,
                        piv_g,
                        piv_gt_val,
                    });
                }
            }
        }
        let Some(kind) = kind else {
            return;
        };
        if !ne_seen {
            return;
        }
        let _ = cnt_r;

        // 3. Find free YMM registers (any XMM unused in the loop body).
        let mut used_x = 0u16;
        for k in loop_idx..n_ins {
            if let Loc::X(x) = self.al.ins[k].dst {
                used_x |= 1u16 << x;
            }
            for &loc in &self.al.ins[k].ops {
                if let Loc::X(x) = loc {
                    used_x |= 1u16 << x;
                }
            }
        }
        for &(_, lx) in &self.loop_fconsts {
            used_x |= 1u16 << lx;
        }
        let mut free_ymms: Vec<X> = Vec::new();
        for x in 0..16u8 {
            if (used_x & (1u16 << x)) == 0 {
                free_ymms.push(x);
            }
        }

        let vec_skip = self.label();
        let vec_head = self.label();
        let vec_bail = self.label();

        match kind {
            Kind::Fill {
                base_g,
                j_g,
                val: FillVal::TagOnly(tag),
                ..
            } => {
                // 16-wide tag-only fill (e.g. `is_prime[i] = true/false`): 4x 32-bit tag stores, zero YMMs.
                self.br(Cc::Ult, cnt_g, Src::Imm(16), vec_skip);
                if let Some((bj, bg)) = bound_ult {
                    self.push(Op::Lea(7, rm(bj, -1)));
                    self.br(Cc::Uge, 7, Src::V(bg), vec_skip);
                }
                let tag4 = i32::from_le_bytes([tag; 4]);
                self.bind(vec_head);
                if let Some((bj, bg)) = bound_ult {
                    self.push(Op::Lea(7, rm(bj, 14)));
                    self.br(Cc::Uge, 7, Src::V(bg), vec_bail);
                }
                for w in 0..4i32 {
                    self.push(Op::StI {
                        w: W::B4,
                        m: Mi {
                            base: base_g,
                            idx: j_g,
                            scale: 1,
                            off: 3 + 4 * w,
                        },
                        src: Src::Imm(tag4),
                    });
                }
                if self.env.count_iterations {
                    self.ld(7, W::B8, spill_m(ITER_SLOT));
                    self.push(Op::Add(7, Src::Imm(16)));
                    self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
                }
                self.push(Op::Sub(cnt_g, Src::Imm(16)));
                for iv in &iv_phis {
                    self.push(Op::Add(iv.g, Src::Imm(16 * iv.step)));
                }
                self.br(Cc::Uge, cnt_g, Src::Imm(16), vec_head);
                self.bind(vec_bail);
                self.bind(vec_skip);
            }
            Kind::TagScan { base_g, j_g, tag } => {
                // 8-wide tag-only scan (e.g. sieve outer loop skipping `is_prime[p] == false`):
                // checks 8 consecutive tag bytes with two 32-bit `cmp`s before advancing.
                self.br(Cc::Ult, cnt_g, Src::Imm(8), vec_skip);
                if let Some((bj, bg)) = bound_ult {
                    self.push(Op::Lea(7, rm(bj, -1)));
                    self.br(Cc::Uge, 7, Src::V(bg), vec_skip);
                }
                let tag4 = i32::from_le_bytes([tag; 4]);
                self.bind(vec_head);
                if let Some((bj, bg)) = bound_ult {
                    self.push(Op::Lea(7, rm(bj, 6)));
                    self.br(Cc::Uge, 7, Src::V(bg), vec_bail);
                }
                self.push(Op::BrMi {
                    cc: Cc::Ne,
                    w: W::B4,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 3,
                    },
                    imm: tag4,
                    to: vec_bail,
                });
                self.push(Op::BrMi {
                    cc: Cc::Ne,
                    w: W::B4,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 7,
                    },
                    imm: tag4,
                    to: vec_bail,
                });
                if self.env.count_iterations {
                    self.ld(7, W::B8, spill_m(ITER_SLOT));
                    self.push(Op::Add(7, Src::Imm(8)));
                    self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
                }
                self.push(Op::Sub(cnt_g, Src::Imm(8)));
                for iv in &iv_phis {
                    self.push(Op::Add(iv.g, Src::Imm(8 * iv.step)));
                }
                self.br(Cc::Uge, cnt_g, Src::Imm(8), vec_head);
                self.bind(vec_bail);
                self.bind(vec_skip);
            }
            Kind::ShiftCmp {
                base_g,
                j_g,
                neg_g,
                piv_g,
                piv_gt_val,
            } => {
                // 8-wide AVX2 loop-carried shift-compare (e.g. bubble-sort inner loop:
                // `v = a[j+1]; guard(v < piv); a[j] = v; a[j+1] = piv`).
                // Checks all 8 tags and all 8 comparisons BEFORE mutating any memory or register,
                // bailing cleanly to the exact scalar loop on any mismatch.
                if free_ymms.len() < 5 {
                    return;
                }
                let (y0, y1, y_piv, ym0, ym1) = (
                    free_ymms[0],
                    free_ymms[1],
                    free_ymms[2],
                    free_ymms[3],
                    free_ymms[4],
                );
                self.br(Cc::Ult, cnt_g, Src::Imm(8), vec_skip);
                // Ensure `a[j]`'s tag is `LUA_VNUMINT`; inside the loop `a[j+1..j+8]` are verified
                // `LUA_VNUMINT`, so shifting preserves the tag invariant across all 8 elements.
                self.push(Op::StI {
                    w: W::B1,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 3,
                    },
                    src: Src::Imm(i32::from(rn_core::value::LUA_VNUMINT)),
                });
                self.push(Op::GtoF(y_piv, piv_g));
                self.push(Op::VBroadcastSd {
                    dst: y_piv,
                    src: y_piv,
                });
                let tag4 = i32::from_le_bytes([rn_core::value::LUA_VNUMINT; 4]);
                self.bind(vec_head);
                self.push(Op::BrMi {
                    cc: Cc::Ne,
                    w: W::B4,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 4,
                    },
                    imm: tag4,
                    to: vec_bail,
                });
                self.push(Op::BrMi {
                    cc: Cc::Ne,
                    w: W::B4,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 8,
                    },
                    imm: tag4,
                    to: vec_bail,
                });
                self.push(Op::VLdPdI {
                    dst: y0,
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -32,
                    },
                });
                self.push(Op::VLdPdI {
                    dst: y1,
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -64,
                    },
                });
                if piv_gt_val {
                    self.push(Op::VPCmpGtQ {
                        dst: ym0,
                        a: y_piv,
                        b: y0,
                    });
                    self.push(Op::VPCmpGtQ {
                        dst: ym1,
                        a: y_piv,
                        b: y1,
                    });
                } else {
                    self.push(Op::VPCmpGtQ {
                        dst: ym0,
                        a: y0,
                        b: y_piv,
                    });
                    self.push(Op::VPCmpGtQ {
                        dst: ym1,
                        a: y1,
                        b: y_piv,
                    });
                }
                self.push(Op::VAndPd {
                    dst: ym0,
                    a: ym0,
                    b: ym1,
                });
                self.push(Op::VMovMskPd { dst: 7, src: ym0 });
                self.br(Cc::Ne, 7, Src::Imm(0xF), vec_bail);
                self.push(Op::VStPdI {
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -24,
                    },
                    src: y0,
                });
                self.push(Op::VStPdI {
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -56,
                    },
                    src: y1,
                });
                self.push(Op::StI {
                    w: W::B8,
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -64,
                    },
                    src: Src::V(piv_g),
                });
                if self.env.count_iterations {
                    self.ld(7, W::B8, spill_m(ITER_SLOT));
                    self.push(Op::Add(7, Src::Imm(8)));
                    self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
                }
                self.push(Op::Sub(cnt_g, Src::Imm(8)));
                for iv in &iv_phis {
                    self.push(Op::Add(iv.g, Src::Imm(8 * iv.step)));
                }
                self.br(Cc::Uge, cnt_g, Src::Imm(8), vec_head);
                self.bind(vec_bail);
                self.push(Op::VZeroUpper);
                self.bind(vec_skip);
            }
            Kind::Sum {
                red,
                base_g,
                j_g,
                neg_g,
            } => {
                if free_ymms.len() < 2 {
                    return;
                }
                let (y0, y1) = (free_ymms[0], free_ymms[1]);
                self.br(Cc::Ult, cnt_g, Src::Imm(8), vec_skip);
                if let Some((bj, bg)) = bound_ult {
                    self.push(Op::Lea(7, rm(bj, -1)));
                    self.br(Cc::Uge, 7, Src::V(bg), vec_skip);
                }
                self.push(Op::VXorPd {
                    dst: y0,
                    a: y0,
                    b: y0,
                });
                self.push(Op::VXorPd {
                    dst: y1,
                    a: y1,
                    b: y1,
                });
                let tag4 = i32::from_le_bytes([rn_core::value::LUA_VNUMINT; 4]);
                self.bind(vec_head);
                if let Some((bj, bg)) = bound_ult {
                    self.push(Op::Lea(7, rm(bj, 6)));
                    self.br(Cc::Uge, 7, Src::V(bg), vec_bail);
                }
                self.push(Op::BrMi {
                    cc: Cc::Ne,
                    w: W::B4,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 3,
                    },
                    imm: tag4,
                    to: vec_bail,
                });
                self.push(Op::BrMi {
                    cc: Cc::Ne,
                    w: W::B4,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 7,
                    },
                    imm: tag4,
                    to: vec_bail,
                });
                self.push(Op::VPAddQM {
                    dst: y0,
                    a: y0,
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -24,
                    },
                });
                self.push(Op::VPAddQM {
                    dst: y1,
                    a: y1,
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -56,
                    },
                });
                if self.env.count_iterations {
                    self.ld(7, W::B8, spill_m(ITER_SLOT));
                    self.push(Op::Add(7, Src::Imm(8)));
                    self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
                }
                self.push(Op::Sub(cnt_g, Src::Imm(8)));
                for iv in &iv_phis {
                    self.push(Op::Add(iv.g, Src::Imm(8 * iv.step)));
                }
                self.br(Cc::Uge, cnt_g, Src::Imm(8), vec_head);
                self.bind(vec_bail);
                self.push(Op::VPAddQ {
                    dst: y0,
                    a: y0,
                    b: y1,
                });
                self.push(Op::VExtractF128 {
                    dst: y1,
                    src: y0,
                    imm: 1,
                });
                self.push(Op::VPAddQ128 {
                    dst: y0,
                    a: y0,
                    b: y1,
                });
                self.push(Op::VUnpckHPd {
                    dst: y1,
                    a: y0,
                    b: y0,
                });
                self.push(Op::VPAddQ128 {
                    dst: y0,
                    a: y0,
                    b: y1,
                });
                self.push(Op::FtoG(7, y0));
                if red.is_sub {
                    self.push(Op::Sub(red.g, Src::V(7)));
                } else {
                    self.push(Op::Add(red.g, Src::V(7)));
                }
                self.push(Op::VZeroUpper);
                self.bind(vec_skip);
            }
            Kind::Fill {
                base_g,
                j_g,
                neg_g: Some(neg_g),
                val: FillVal::IvInt,
            } => {
                if free_ymms.len() < 3 {
                    return;
                }
                let (y0, y1, y_step) = (free_ymms[0], free_ymms[1], free_ymms[2]);
                self.br(Cc::Ult, cnt_g, Src::Imm(8), vec_skip);
                if let Some((bj, bg)) = bound_ult {
                    self.push(Op::Lea(7, rm(bj, -1)));
                    self.br(Cc::Uge, 7, Src::V(bg), vec_skip);
                }
                // Pack `y0 = [j+3, j+2, j+1, j]` (array payloads live backwards below `base`).
                self.push(Op::Lea(7, rm(j_g, 3)));
                self.push(Op::GtoF(y0, 7));
                self.push(Op::Lea(7, rm(j_g, 2)));
                self.push(Op::GtoF(y1, 7));
                self.push(Op::VUnpckLPd {
                    dst: y0,
                    a: y0,
                    b: y1,
                });
                self.push(Op::Lea(7, rm(j_g, 1)));
                self.push(Op::GtoF(y1, 7));
                self.push(Op::GtoF(y_step, j_g));
                self.push(Op::VUnpckLPd {
                    dst: y1,
                    a: y1,
                    b: y_step,
                });
                self.push(Op::VInsertF128 {
                    dst: y0,
                    a: y0,
                    b: y1,
                    imm: 1,
                });
                self.push(Op::Mov(7, 4));
                self.push(Op::GtoF(y_step, 7));
                self.push(Op::VBroadcastSd {
                    dst: y_step,
                    src: y_step,
                });
                self.push(Op::VPAddQ {
                    dst: y1,
                    a: y0,
                    b: y_step,
                });
                self.push(Op::VPAddQ {
                    dst: y_step,
                    a: y_step,
                    b: y_step,
                });
                let tag4 = i32::from_le_bytes([rn_core::value::LUA_VNUMINT; 4]);
                self.bind(vec_head);
                if let Some((bj, bg)) = bound_ult {
                    self.push(Op::Lea(7, rm(bj, 6)));
                    self.br(Cc::Uge, 7, Src::V(bg), vec_bail);
                }
                self.push(Op::StI {
                    w: W::B4,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 3,
                    },
                    src: Src::Imm(tag4),
                });
                self.push(Op::StI {
                    w: W::B4,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 7,
                    },
                    src: Src::Imm(tag4),
                });
                self.push(Op::VStPdI {
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -24,
                    },
                    src: y0,
                });
                self.push(Op::VStPdI {
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -56,
                    },
                    src: y1,
                });
                self.push(Op::VPAddQ {
                    dst: y0,
                    a: y0,
                    b: y_step,
                });
                self.push(Op::VPAddQ {
                    dst: y1,
                    a: y1,
                    b: y_step,
                });
                if self.env.count_iterations {
                    self.ld(7, W::B8, spill_m(ITER_SLOT));
                    self.push(Op::Add(7, Src::Imm(8)));
                    self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
                }
                self.push(Op::Sub(cnt_g, Src::Imm(8)));
                for iv in &iv_phis {
                    self.push(Op::Add(iv.g, Src::Imm(8 * iv.step)));
                }
                self.br(Cc::Uge, cnt_g, Src::Imm(8), vec_head);
                self.bind(vec_bail);
                self.push(Op::VZeroUpper);
                self.bind(vec_skip);
            }
            Kind::Fill {
                base_g,
                j_g,
                neg_g: Some(neg_g),
                val,
            } => {
                if free_ymms.is_empty() {
                    return;
                }
                let y0 = free_ymms[0];
                let tag = match val {
                    FillVal::ConstG(t, _) | FillVal::ConstX(t, _) | FillVal::ConstImm(t, _) => t,
                    _ => return,
                };
                self.br(Cc::Ult, cnt_g, Src::Imm(8), vec_skip);
                if let Some((bj, bg)) = bound_ult {
                    self.push(Op::Lea(7, rm(bj, -1)));
                    self.br(Cc::Uge, 7, Src::V(bg), vec_skip);
                }
                match val {
                    FillVal::ConstG(_, vg) => {
                        self.push(Op::GtoF(y0, vg));
                        self.push(Op::VBroadcastSd { dst: y0, src: y0 });
                    }
                    FillVal::ConstX(_, vx) => {
                        self.push(Op::VBroadcastSd { dst: y0, src: vx });
                    }
                    FillVal::ConstImm(_, bits) => {
                        self.push(Op::Mov(7, bits));
                        self.push(Op::GtoF(y0, 7));
                        self.push(Op::VBroadcastSd { dst: y0, src: y0 });
                    }
                    _ => return,
                }
                let tag4 = i32::from_le_bytes([tag; 4]);
                self.bind(vec_head);
                if let Some((bj, bg)) = bound_ult {
                    self.push(Op::Lea(7, rm(bj, 6)));
                    self.br(Cc::Uge, 7, Src::V(bg), vec_bail);
                }
                self.push(Op::StI {
                    w: W::B4,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 3,
                    },
                    src: Src::Imm(tag4),
                });
                self.push(Op::StI {
                    w: W::B4,
                    m: Mi {
                        base: base_g,
                        idx: j_g,
                        scale: 1,
                        off: 7,
                    },
                    src: Src::Imm(tag4),
                });
                self.push(Op::VStPdI {
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -24,
                    },
                    src: y0,
                });
                self.push(Op::VStPdI {
                    m: Mi {
                        base: base_g,
                        idx: neg_g,
                        scale: 8,
                        off: -56,
                    },
                    src: y0,
                });
                if self.env.count_iterations {
                    self.ld(7, W::B8, spill_m(ITER_SLOT));
                    self.push(Op::Add(7, Src::Imm(8)));
                    self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
                }
                self.push(Op::Sub(cnt_g, Src::Imm(8)));
                for iv in &iv_phis {
                    self.push(Op::Add(iv.g, Src::Imm(8 * iv.step)));
                }
                self.br(Cc::Uge, cnt_g, Src::Imm(8), vec_head);
                self.bind(vec_bail);
                self.push(Op::VZeroUpper);
                self.bind(vec_skip);
            }
            _ => {}
        }
    }

    /// 3/4-wide AVX2 vectorization for peeled float-IV loops with pure FP DAG bodies,
    /// write-only constant-index `ASTORE`s, and `FCMP` guards (e.g., ray-sphere subpixel loops).
    ///
    /// Computes exact sequential `e0, e1 = e0+step, e2 = e1+step, e3 = e2+step` in scalar SSE
    /// (preserving 100% IEEE-754 bit-exactness even for non-power-of-2 steps), evaluates the body
    /// in 256-bit `YMM` (`vsqrtpd`/`vdivpd`/`vaddpd`/`vsubpd`/`vmulpd`/`vcmppd`), commits lane 3's
    /// write-only stores only when all active lanes pass every body `FCMP`, and exits directly to
    /// the loop-bound guard snapshot when 3 lanes finish the loop (or loops back on 4+ lanes).
    fn try_emit_avx2_fvec_loop(&mut self, loop_idx: usize) -> Result<(), AsmError> {
        if self.env.exitstorm.is_some()
            || self.env.seg_oracle
            || self.ir.rec_call.is_some()
            || self.ir.rec_ret.is_some()
        {
            return Ok(());
        }
        let n = self.ir.ins.len();
        if loop_idx + 4 >= n {
            return Ok(());
        }
        let loop_ref = REF_BIAS + loop_idx as Ref;

        // 1. Exactly one PHI at `loop_idx + 1`, of type `Ty::Num`, updated by `FADD(phi, step)`.
        let phi_idx = loop_idx + 1;
        let phi_ins = self.ir.ins[phi_idx];
        if phi_ins.op != TOp::Phi || phi_ins.t != Ty::Num {
            return Ok(());
        }
        let Loc::X(phi_x) = self.al.ins[phi_idx].dst else {
            return Ok(());
        };
        let phi_r = REF_BIAS + phi_idx as Ref;
        let phi_back = phi_ins.b;
        if phi_back < loop_ref {
            return Ok(());
        }
        let back_idx = usize::from(phi_back - REF_BIAS);
        let back_ins = self.ir.ins[back_idx];
        if back_ins.op != TOp::Fadd || back_ins.t != Ty::Num {
            return Ok(());
        }
        let (step_r, step_op_k) = if back_ins.a == phi_r && back_ins.b < loop_ref {
            (back_ins.b, 1usize)
        } else if back_ins.b == phi_r && back_ins.a < loop_ref {
            (back_ins.a, 0usize)
        } else {
            return Ok(());
        };
        if self.ir.ty_of(step_r) != Ty::Num {
            return Ok(());
        }
        // Only a trivial back-edge move (if any, targeting `phi_x`).
        if self.al.backedge_seq.len() > 1
            || self
                .al
                .backedge_seq
                .first()
                .is_some_and(|m| m.dst != Loc::X(phi_x))
        {
            return Ok(());
        }

        // 2. Last instruction must be the loop-bound `FCMP` comparing `phi_back` against an invariant `lim_r`.
        let exit_idx = n - 1;
        if back_idx >= exit_idx {
            return Ok(());
        }
        let exit_ins = self.ir.ins[exit_idx];
        if exit_ins.op != TOp::Fcmp {
            return Ok(());
        }
        let (lim_r, lim_op_k, iv_is_lhs) = if exit_ins.a == phi_back && exit_ins.b < loop_ref {
            (exit_ins.b, 1usize, true)
        } else if exit_ins.b == phi_back && exit_ins.a < loop_ref {
            (exit_ins.a, 0usize, false)
        } else {
            return Ok(());
        };
        if self.ir.ty_of(lim_r) != Ty::Num {
            return Ok(());
        }
        let exit_bits = aux_bits(exit_ins.aux);
        let exit_cc = match exit_bits & 15 {
            2 => Cc::Lt,
            3 => Cc::Le,
            4 => Cc::Gt,
            5 => Cc::Ge,
            _ => return Ok(()),
        };
        let exit_expect = (exit_bits >> 4) & 1 != 0;
        let exit_snap_id = aux_snap(exit_ins.aux);
        let exit_snap = &self.ir.snaps[exit_snap_id as usize];
        if exit_snap.refund != 0 {
            return Ok(());
        }
        // Exit snapshot must only depend on loop-invariant refs or `phi_r`.
        for e in self.ir.snap_entries(exit_snap_id) {
            if e.r >= loop_ref && e.r != phi_r {
                return Ok(());
            }
        }

        #[derive(Clone, Copy)]
        enum InvSrc {
            X(X),
            Spill(u16),
            Const(u64),
        }
        let mut inv_x_mask: u16 = 0;
        let mut resolve_inv_num = |ins_idx: usize, op_k: usize| -> Option<InvSrc> {
            match self.al.ins[ins_idx].ops[op_k] {
                Loc::Const(c) => Some(InvSrc::Const(self.kbits_of(c))),
                Loc::X(x) => {
                    if let Some(m) = self
                        .al
                        .pre(ins_idx)
                        .iter()
                        .rev()
                        .find(|m| m.reg == Loc::X(x))
                    {
                        return Some(InvSrc::Spill(m.slot));
                    }
                    inv_x_mask |= 1u16 << x;
                    Some(InvSrc::X(x))
                }
                _ => None,
            }
        };
        let Some(step_src) = resolve_inv_num(back_idx, step_op_k) else {
            return Ok(());
        };
        let Some(lim_src) = resolve_inv_num(exit_idx, lim_op_k) else {
            return Ok(());
        };
        // Require `step` and `lim` in invariant XMMs so scalar bound checks need zero extra spills.
        let (InvSrc::X(step_x), InvSrc::X(lim_x)) = (step_src, lim_src) else {
            return Ok(());
        };

        // 3. Validate every body instruction in `(loop_idx + 2)..exit_idx`.
        let mut has_poll = false;
        let mut budget_n: i32 = 0;
        let mut has_heavy_fp = false;

        #[derive(Clone, Copy)]
        enum VOp {
            Bin(FOp),
            Sqrt,
            Fcmp(u8),
        }
        #[derive(Clone, Copy)]
        enum VecOperand {
            Body(usize),
            Inv(InvSrc),
        }
        struct VecStep {
            ir_idx: usize,
            op: VOp,
            a: VecOperand,
            b: Option<VecOperand>,
        }
        struct DefStore {
            base: V,
            toff: i32,
            poff: i32,
            val: VecOperand,
        }

        let mut steps: Vec<VecStep> = Vec::new();
        let mut stores: Vec<DefStore> = Vec::new();
        let mut body_consts: Vec<u64> = Vec::new();
        let mut is_body_fp = vec![false; n];
        is_body_fp[phi_idx] = true;

        let mut add_const = |bits: u64| -> bool {
            if !body_consts.contains(&bits) {
                if body_consts.len() >= 2 {
                    return false;
                }
                body_consts.push(bits);
            }
            true
        };

        for j in (loop_idx + 2)..exit_idx {
            if j == back_idx {
                continue;
            }
            let ins = self.ir.ins[j];
            match ins.op {
                TOp::Phi => return Ok(()),
                TOp::Poll => {
                    has_poll = true;
                }
                TOp::Budget => {
                    budget_n = budget_n.saturating_add(i32::from(ins.a));
                }
                TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv | TOp::Fsqrt => {
                    if ins.t != Ty::Num {
                        return Ok(());
                    }
                    if matches!(ins.op, TOp::Fdiv | TOp::Fsqrt) {
                        has_heavy_fp = true;
                    }
                    let op_a = if ins.a >= loop_ref {
                        let ia = usize::from(ins.a - REF_BIAS);
                        if !is_body_fp[ia] {
                            return Ok(());
                        }
                        VecOperand::Body(ia)
                    } else {
                        let Some(s) = resolve_inv_num(j, 0) else {
                            return Ok(());
                        };
                        if let InvSrc::Const(bits) = s {
                            if !add_const(bits) {
                                return Ok(());
                            }
                        }
                        VecOperand::Inv(s)
                    };
                    let op_b = if ins.op == TOp::Fsqrt {
                        None
                    } else if ins.b >= loop_ref {
                        let ib = usize::from(ins.b - REF_BIAS);
                        if !is_body_fp[ib] {
                            return Ok(());
                        }
                        Some(VecOperand::Body(ib))
                    } else {
                        let Some(s) = resolve_inv_num(j, 1) else {
                            return Ok(());
                        };
                        if let InvSrc::Const(bits) = s {
                            if !add_const(bits) {
                                return Ok(());
                            }
                        }
                        Some(VecOperand::Inv(s))
                    };
                    let vop = match ins.op {
                        TOp::Fadd => VOp::Bin(FOp::Add),
                        TOp::Fsub => VOp::Bin(FOp::Sub),
                        TOp::Fmul => VOp::Bin(FOp::Mul),
                        TOp::Fdiv => VOp::Bin(FOp::Div),
                        TOp::Fsqrt => VOp::Sqrt,
                        _ => unreachable!(),
                    };
                    is_body_fp[j] = true;
                    steps.push(VecStep {
                        ir_idx: j,
                        op: vop,
                        a: op_a,
                        b: op_b,
                    });
                }
                TOp::Fcmp => {
                    let bits = aux_bits(ins.aux);
                    let exp = (bits >> 4) & 1 != 0;
                    // Exact quiet AVX VCMPPD predicate imm8 matching `eval_fcmp(bits & 15, a, b) == exp`.
                    let imm = match (bits & 15, exp) {
                        (0, true) => 0x00,  // EQ_OQ
                        (0, false) => 0x04, // NEQ_UQ
                        (1, true) => 0x04,  // NEQ_UQ
                        (1, false) => 0x00, // EQ_OQ
                        (2, true) => 0x11,  // LT_OQ
                        (2, false) => 0x15, // NLT_UQ
                        (3, true) => 0x12,  // LE_OQ
                        (3, false) => 0x16, // NLE_UQ
                        (4, true) => 0x1E,  // GT_OQ
                        (4, false) => 0x1A, // NGT_UQ
                        (5, true) => 0x1D,  // GE_OQ
                        (5, false) => 0x19, // NGE_UQ
                        _ => return Ok(()),
                    };
                    let op_a = if ins.a >= loop_ref {
                        let ia = usize::from(ins.a - REF_BIAS);
                        if !is_body_fp[ia] {
                            return Ok(());
                        }
                        VecOperand::Body(ia)
                    } else {
                        let Some(s) = resolve_inv_num(j, 0) else {
                            return Ok(());
                        };
                        if let InvSrc::Const(bits) = s {
                            if !add_const(bits) {
                                return Ok(());
                            }
                        }
                        VecOperand::Inv(s)
                    };
                    let op_b = if ins.b >= loop_ref {
                        let ib = usize::from(ins.b - REF_BIAS);
                        if !is_body_fp[ib] {
                            return Ok(());
                        }
                        VecOperand::Body(ib)
                    } else {
                        let Some(s) = resolve_inv_num(j, 1) else {
                            return Ok(());
                        };
                        if let InvSrc::Const(bits) = s {
                            if !add_const(bits) {
                                return Ok(());
                            }
                        }
                        VecOperand::Inv(s)
                    };
                    steps.push(VecStep {
                        ir_idx: j,
                        op: VOp::Fcmp(imm),
                        a: op_a,
                        b: Some(op_b),
                    });
                }
                TOp::Aref => {
                    if !self.al.fused[j] || ins.a >= loop_ref || aref_disp(ins.aux) != 0 {
                        return Ok(());
                    }
                }
                TOp::Astore => {
                    if self.ir.ty_of(ins.b) != Ty::Num || ins.a < loop_ref {
                        return Ok(());
                    }
                    let ar_idx = usize::from(ins.a - REF_BIAS);
                    let ar = self.ir.ins[ar_idx];
                    if ar.op != TOp::Aref || !self.al.fused[ar_idx] || ar.a >= loop_ref {
                        return Ok(());
                    }
                    let Loc::G(base) = self.al.ins[j].ops[0] else {
                        return Ok(());
                    };
                    if self.al.pre(j).iter().any(|m| m.reg == Loc::G(base)) {
                        return Ok(());
                    }
                    let Loc::Const(idx_c) = self.al.ins[j].ops[1] else {
                        return Ok(());
                    };
                    let Ok((toff, poff)) = const_index_offsets(self.kbits_of(idx_c)) else {
                        return Ok(());
                    };
                    let val = if ins.b >= loop_ref {
                        let ib = usize::from(ins.b - REF_BIAS);
                        if !is_body_fp[ib] {
                            return Ok(());
                        }
                        VecOperand::Body(ib)
                    } else if let Loc::Const(vc) = self.al.ins[j].ops[2] {
                        VecOperand::Inv(InvSrc::Const(self.kbits_of(vc)))
                    } else {
                        return Ok(());
                    };
                    stores.push(DefStore {
                        base,
                        toff,
                        poff,
                        val,
                    });
                }
                _ => return Ok(()),
            }
        }
        if !has_heavy_fp || steps.is_empty() {
            return Ok(());
        }
        // Check `phi_x` is not also used as an invariant register (impossible, but guard).
        if (inv_x_mask & (1u16 << phi_x)) != 0 {
            return Ok(());
        }

        // 4. Collect free YMM registers (`phi_x` is saved to `slot_e0`, kept distinct from `s1..s4` & `tmp_bc`).
        let mut non_phi_free: Vec<X> = (0..16u8)
            .filter(|&x| x != phi_x && (inv_x_mask & (1u16 << x)) == 0)
            .collect();
        if non_phi_free.len() < 5 {
            return Ok(());
        }
        let tmp_bc = non_phi_free.pop().unwrap();
        let s1 = non_phi_free[0];
        let s2 = non_phi_free[1];
        let s3 = non_phi_free[2];
        let s4 = non_phi_free[3];
        let mut free_x = non_phi_free;
        free_x.push(phi_x);

        // Reject any step where both operands are invariants (would collide on `tmp_bc`).
        for st in &steps {
            if matches!(st.a, VecOperand::Inv(_)) && matches!(st.b, Some(VecOperand::Inv(_))) {
                return Ok(());
            }
        }

        // Compute last use of each body IR index (deferred stores extend lifetime past all steps).
        let mut last_use = vec![0usize; n];
        let after_all = steps.len();
        for (si, st) in steps.iter().enumerate() {
            if let VecOperand::Body(ia) = st.a {
                last_use[ia] = last_use[ia].max(si);
            }
            if let Some(VecOperand::Body(ib)) = st.b {
                last_use[ib] = last_use[ib].max(si);
            }
        }
        for ds in &stores {
            if let VecOperand::Body(iv) = ds.val {
                last_use[iv] = after_all;
            }
        }

        // Linear YMM allocation over `steps` using `free_x`.
        let mut reg_of: Vec<Option<X>> = vec![None; n];
        let mut used_pool = vec![false; free_x.len()];
        // Assign `e_vec` (`phi_idx`) to `free_x[0]`.
        let e_vec_y = free_x[0];
        reg_of[phi_idx] = Some(e_vec_y);
        used_pool[0] = true;
        let mut step_dst: Vec<Option<X>> = vec![None; steps.len()];
        for (si, st) in steps.iter().enumerate() {
            // Free operands whose last use is THIS step? Free AFTER reading, or reuse for dst!
            let mut dst_slot: Option<usize> = None;
            if !matches!(st.op, VOp::Fcmp(_)) {
                // First check if a dead operand register can be reused directly.
                for op in [Some(st.a), st.b].into_iter().flatten() {
                    if let VecOperand::Body(ir_i) = op {
                        if last_use[ir_i] == si {
                            if let Some(y) = reg_of[ir_i] {
                                if let Some(pi) = free_x.iter().position(|&r| r == y) {
                                    dst_slot = Some(pi);
                                    break;
                                }
                            }
                        }
                    }
                }
                if dst_slot.is_none() {
                    dst_slot = used_pool.iter().position(|&u| !u);
                }
                let Some(pi) = dst_slot else {
                    return Ok(());
                };
                used_pool[pi] = true;
                let y = free_x[pi];
                reg_of[st.ir_idx] = Some(y);
                step_dst[si] = Some(y);
            }
            // Release any dead operands not reused as dst.
            for op in [Some(st.a), st.b].into_iter().flatten() {
                if let VecOperand::Body(ir_i) = op {
                    if last_use[ir_i] == si {
                        if let Some(y) = reg_of[ir_i] {
                            if step_dst[si] != Some(y) {
                                if let Some(pi) = free_x.iter().position(|&r| r == y) {
                                    used_pool[pi] = false;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Check `guard_label(exit_idx)` works before emitting anything.
        let exit_l = self.guard_label(exit_idx)?;

        // ---- 5. Emit 3/4-wide AVX2 float-IV loop ----
        let vloop = self.label();
        let lane3_setup = self.label();
        let vbody = self.label();
        let vec_bail = self.label();
        let done = self.label();

        let slot_e0 = spill_m(self.ext_slot(2));
        let slot_elast = spill_m(self.ext_slot(3));
        let slot_enext = spill_m(self.ext_slot(4));
        let slot_flag = spill_m(self.ext_slot(5));
        let const_slots = [spill_m(self.ext_slot(6)), spill_m(self.ext_slot(7))];

        // Pre-store body float constants (at most 2) to ext slots before entering AVX2.
        for (ci, &bits) in body_consts.iter().enumerate() {
            self.push(Op::Mov(7, bits));
            self.st(W::B8, const_slots[ci], Src::V(7));
        }

        // Helper: jump to `fail` if `iv` fails the loop-bound comparison against `lim_x`.
        let emit_bound_fail = |cx: &mut Self, iv_x: X, fail: L| {
            let (a, b) = if iv_is_lhs {
                (iv_x, lim_x)
            } else {
                (lim_x, iv_x)
            };
            if exit_expect {
                cx.push(Op::FBrNotX {
                    cc: exit_cc,
                    a,
                    b,
                    to: fail,
                });
            } else {
                cx.push(Op::FBrX {
                    cc: exit_cc,
                    a,
                    b,
                    to: fail,
                });
            }
        };

        self.bind(vloop);
        // Save `e0` (`phi_x`) for scalar fallback.
        self.push(Op::StF {
            m: slot_e0,
            src: phi_x,
        });
        // Poll check (if body has POLL).
        if has_poll && !mutants::active("poll_skip") {
            if let Some(off) = self.env.poll_off {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: M {
                        base: Base::Cnt,
                        off,
                    },
                    imm: 0,
                    to: done,
                });
            } else if self.env.interrupt != 0 {
                self.push(Op::Mov(7, self.env.interrupt));
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: rm(7, 0),
                    imm: 0,
                    to: done,
                });
            }
        }
        // Compute sequential scalar `e1 = e0 + step`, `e2 = e1 + step`, `e3 = e2 + step` (100% IEEE-754 exact).
        self.push(Op::MovF(s1, phi_x));
        self.push(Op::FBin {
            op: FOp::Add,
            dst: s1,
            src: step_x,
        });
        emit_bound_fail(self, s1, done);

        self.push(Op::MovF(s2, s1));
        self.push(Op::FBin {
            op: FOp::Add,
            dst: s2,
            src: step_x,
        });
        emit_bound_fail(self, s2, done);

        // Need at least `4 * budget_n` budget to avoid ever going negative on either 3 or 4 lanes.
        let need_bud = budget_n.saturating_mul(4);
        if need_bud > 0 {
            if let Some(br) = self.env.budget_reg {
                self.br(Cc::Lt, br, Src::Imm(need_bud), done);
            } else {
                self.ld(
                    7,
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                );
                self.br(Cc::Lt, 7, Src::Imm(need_bud), done);
            }
        }

        // Check `e3 = e2 + step`: if in bounds -> 4 lanes, else -> 3 lanes!
        self.push(Op::MovF(s3, s2));
        self.push(Op::FBin {
            op: FOp::Add,
            dst: s3,
            src: step_x,
        });
        emit_bound_fail(self, s3, lane3_setup);

        // 4-lane setup: `e_last = e3`, `e_next = e3 + step`, `flag = 1`, `lane3 = s3`.
        self.push(Op::StF {
            m: slot_elast,
            src: s3,
        });
        self.push(Op::MovF(s4, s3));
        self.push(Op::FBin {
            op: FOp::Add,
            dst: s4,
            src: step_x,
        });
        self.push(Op::StF {
            m: slot_enext,
            src: s4,
        });
        self.st(W::B8, slot_flag, Src::Imm(1));
        self.push(Op::Jmp(vbody));

        // 3-lane setup: `e_last = e2`, `lane3 = s2`, `flag = 0`.
        self.bind(lane3_setup);
        self.push(Op::StF {
            m: slot_elast,
            src: s2,
        });
        self.push(Op::MovF(s3, s2));
        self.st(W::B8, slot_flag, Src::Imm(0));

        // ---- Enter 256-bit AVX2 region: pack [e0, s1, s2, s3] into `e_vec_y` ----
        self.bind(vbody);
        // `tmp_bc` = [e0, s1], `s2` = [s2, s3], `e_vec_y` = [e0, s1, s2, s3].
        self.push(Op::VUnpckLPd {
            dst: tmp_bc,
            a: phi_x,
            b: s1,
        });
        self.push(Op::VUnpckLPd {
            dst: s2,
            a: s2,
            b: s3,
        });
        self.push(Op::VInsertF128 {
            dst: e_vec_y,
            a: tmp_bc,
            b: s2,
            imm: 1,
        });

        // Helper: materialize a `VecOperand` into a YMM register (using `tmp_bc` for invariants).
        let load_op = |cx: &mut Self, op: VecOperand, scratch: X| -> X {
            match op {
                VecOperand::Body(ir_i) => reg_of[ir_i].unwrap(),
                VecOperand::Inv(InvSrc::X(rx)) => {
                    cx.push(Op::VBroadcastSd {
                        dst: scratch,
                        src: rx,
                    });
                    scratch
                }
                VecOperand::Inv(InvSrc::Spill(sp)) => {
                    cx.push(Op::VBroadcastSdM {
                        dst: scratch,
                        m: spill_m(sp),
                    });
                    scratch
                }
                VecOperand::Inv(InvSrc::Const(bits)) => {
                    let ci = body_consts.iter().position(|&b| b == bits).unwrap();
                    cx.push(Op::VBroadcastSdM {
                        dst: scratch,
                        m: const_slots[ci],
                    });
                    scratch
                }
            }
        };

        // Emit vectorized body steps.
        for (si, st) in steps.iter().enumerate() {
            match st.op {
                VOp::Sqrt => {
                    let ya = load_op(self, st.a, tmp_bc);
                    let yd = step_dst[si].unwrap();
                    self.push(Op::VFSqrtPd { dst: yd, src: ya });
                }
                VOp::Bin(fop) => {
                    let yd = step_dst[si].unwrap();
                    let ya = load_op(self, st.a, tmp_bc);
                    let yb = load_op(self, st.b.unwrap(), tmp_bc);
                    self.push(Op::VFBinPd {
                        op: fop,
                        dst: yd,
                        a: ya,
                        b: yb,
                    });
                }
                VOp::Fcmp(imm) => {
                    let ya = load_op(self, st.a, tmp_bc);
                    let yb = load_op(self, st.b.unwrap(), tmp_bc);
                    self.push(Op::VCmpPd {
                        dst: tmp_bc,
                        a: ya,
                        b: yb,
                        imm,
                    });
                    self.push(Op::VMovMskPd {
                        dst: 7,
                        src: tmp_bc,
                    });
                    self.br(Cc::Ne, 7, Src::Imm(0xF), vec_bail);
                }
            }
        }

        // All body guards passed on all lanes! Extract lane 3 of each stored body YMM in-place.
        let mut extracted_mask: u16 = 0;
        for ds in &stores {
            if let VecOperand::Body(iv) = ds.val {
                let y = reg_of[iv].unwrap();
                if (extracted_mask & (1u16 << y)) == 0 {
                    extracted_mask |= 1u16 << y;
                    self.push(Op::VExtractF128 {
                        dst: y,
                        src: y,
                        imm: 1,
                    });
                    self.push(Op::VUnpckHPd { dst: y, a: y, b: y });
                }
            }
        }
        self.push(Op::VZeroUpper);

        // Commit deferred write-only array stores for the last lane.
        let flt_tag = i32::from(LUA_VNUMFLT);
        for ds in &stores {
            self.st(W::B1, rm(ds.base, ds.toff), Src::Imm(flt_tag));
            match ds.val {
                VecOperand::Body(iv) => {
                    self.push(Op::StF {
                        m: rm(ds.base, ds.poff),
                        src: reg_of[iv].unwrap(),
                    });
                }
                VecOperand::Inv(InvSrc::Const(bits)) => {
                    self.push(Op::Mov(7, bits));
                    self.st(W::B8, rm(ds.base, ds.poff), Src::V(7));
                }
                _ => unreachable!(),
            }
        }

        // Branch on 3-lane vs 4-lane completion.
        let is_4lane = self.label();
        let exit_3_or_4 = self.label();
        self.ld(7, W::B8, slot_flag);
        self.br(Cc::Ne, 7, Src::Imm(0), is_4lane);

        // 3-lane completion: charge 3 * budget_n, load `phi_x = e2`, exit directly to `exit_l`!
        if budget_n > 0 {
            let cost3 = budget_n.saturating_mul(3);
            if let Some(br) = self.env.budget_reg {
                self.push(Op::Sub(br, Src::Imm(cost3)));
            } else {
                self.ld(
                    7,
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                );
                self.push(Op::Sub(7, Src::Imm(cost3)));
                self.st(
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                    Src::V(7),
                );
            }
        }
        if self.env.count_iterations {
            self.ld(7, W::B8, spill_m(ITER_SLOT));
            self.push(Op::Add(7, Src::Imm(3)));
            self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
        }
        self.push(Op::Jmp(exit_3_or_4));

        // 4-lane completion: charge 4 * budget_n; if `e_next` still in bounds, loop back to `vloop`!
        self.bind(is_4lane);
        if budget_n > 0 {
            let cost4 = budget_n.saturating_mul(4);
            if let Some(br) = self.env.budget_reg {
                self.push(Op::Sub(br, Src::Imm(cost4)));
            } else {
                self.ld(
                    7,
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                );
                self.push(Op::Sub(7, Src::Imm(cost4)));
                self.st(
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                    Src::V(7),
                );
            }
        }
        if self.env.count_iterations {
            self.ld(7, W::B8, spill_m(ITER_SLOT));
            self.push(Op::Add(7, Src::Imm(4)));
            self.st(W::B8, spill_m(ITER_SLOT), Src::V(7));
        }
        self.push(Op::LdF {
            dst: phi_x,
            m: slot_enext,
        });
        emit_bound_fail(self, phi_x, exit_3_or_4);
        self.push(Op::Jmp(vloop));

        // Loop ended after 3 or 4 lanes: load `phi_x = e_last` and exit directly to `exit_l`!
        self.bind(exit_3_or_4);
        self.push(Op::LdF {
            dst: phi_x,
            m: slot_elast,
        });
        self.push(Op::Jmp(exit_l));

        // Bailout from AVX2 body guard failure: zero upper YMMs, restore `e0`, run scalar loop!
        self.bind(vec_bail);
        self.push(Op::VZeroUpper);
        self.push(Op::LdF {
            dst: phi_x,
            m: slot_e0,
        });
        self.bind(done);
        Ok(())
    }

    /// Section 59 (`budhoist`): whether the loop's budget can be hoisted (see [`BhPlan`]): a `cloop` loop (`cloop`: guard `g`, count register `c`) without
    /// helper calls or shape guards, its body starting with `POLL; BUDGET n`, the count PHI used by the loop control only, in `c` at every body exit and
    /// never spilled, and the bias slot within the exit area.
    fn bh_pure_call(_ir: &TraceIr, env: &AsmEnv, x: &Ins) -> bool {
        let bh_call = env.libx & 2 != 0 && !mutants::active("bhcall_never");
        let bh_tbar = env.bh_tbar && !mutants::active("bhtbar_never");
        (bh_call
            && (x.op == TOp::Calln
                || x.op == TOp::Tbar
                || (x.op == TOp::Lib
                    && matches!(
                        x.aux & 0xFF,
                        lib::STREQ
                            | lib::STRLT
                            | lib::STRLE
                            | lib::BYTE
                            | lib::FIND
                            | lib::FINDS
                            | lib::FINDP
                            | lib::FINDM
                            | lib::RANDOM
                            | lib::RANDF
                            | lib::TYPE
                            | lib::CCALLS
                    ))))
            || (bh_tbar && x.op == TOp::Tbar)
    }

    fn pc_plan(&mut self, e2_end: Option<usize>) -> Option<PollClampPlan> {
        let (ir, al, env) = (self.ir, self.al, self.env);
        if self.bh.is_some()
            || !env.budhoist
            || env.pollk == 0
            || env.budget_reg.is_none()
            || mutants::active("poll_skip")
            || mutants::active("budget_no_check")
            || mutants::active("budget_no_store")
        {
            return None;
        }
        let l = usize::from(ir.loop_at? - REF_BIAS);
        if usize::from(al.nspill) + usize::from(BH_SLOT_K) + 1 > usize::from(ITER_SLOT)
            || e2_end.is_some_and(|e| e > l)
        {
            return None;
        }
        if ir.ins[l..].iter().any(|x| {
            (super::ra::is_call(ir, x) && !Self::bh_pure_call(ir, env, x)) || x.op == TOp::Hshape
        }) {
            return None;
        }
        let n = ir.ins.len();
        let pi = (l + 1..n).find(|&j| ir.ins[j].op != TOp::Phi)?;
        let bi = pi + 1;
        if bi >= n || ir.ins[pi].op != TOp::Poll || ir.ins[bi].op != TOp::Budget {
            return None;
        }
        if ir.ins[bi + 1..n]
            .iter()
            .any(|x| matches!(x.op, TOp::Poll | TOp::Budget))
        {
            return None;
        }
        let nb = i32::from(ir.ins[bi].a);
        if nb <= 0 {
            return None;
        }
        let cap = (1i64 << 30) / i64::from(nb);
        let kmax = i64::from(env.pollk).min(cap);
        if kmax < 2 {
            return None;
        }
        let pre_has_call = ir.ins[..l].iter().any(|x| super::ra::is_call(ir, x));
        let skip_init_poll = !pre_has_call && ir.ins.first().is_some_and(|x| x.op == TOp::Poll);
        Some(PollClampPlan {
            loop_idx: l,
            poll_idx: pi,
            budget_idx: bi,
            n: nb,
            kmax,
            skip_init_poll,
            refill: self.label(),
            resume: self.label(),
        })
    }

    fn pc_setup(&mut self, p: PollClampPlan) -> Result<(), AsmError> {
        let r = self
            .env
            .budget_reg
            .expect("a poll-clamped loop needs the budget register");
        let x_poll = self.plain_guard_label(p.poll_idx)?;
        let bias = spill_m(self.ext_slot(BH_SLOT_K));
        let kn = (p.kmax * i64::from(p.n)) as i32;
        if !p.skip_init_poll {
            self.poll_ops(x_poll);
        }
        let (no_clamp, done) = (self.label(), self.label());
        self.br(Cc::Le, r, Src::Imm(kn), no_clamp);
        self.push(Op::MovR(7, r));
        self.push(Op::Sub(7, Src::Imm(kn)));
        self.st(W::B8, bias, Src::V(7));
        self.push(Op::Mov(r, kn as u64));
        self.push(Op::Jmp(done));
        self.bind(no_clamp);
        self.st(W::B8, bias, Src::Imm(0));
        self.bind(done);
        Ok(())
    }

    fn bh_plan(&mut self, cloop: Option<(usize, V)>, e2_end: Option<usize>) -> Option<BhPlan> {
        let (ir, al, env) = (self.ir, self.al, self.env);
        if !env.budhoist || env.budget_reg.is_none() {
            return None;
        }
        let (g, c) = cloop?;
        let l = usize::from(ir.loop_at? - REF_BIAS);
        // Section 111A-L (`bhcall`): a barrier and the slow path of a string comparison cannot raise, leave the trace or run Lua code
        // (nothing reads the budget, nothing ends the chunk): such call sites do not keep the budget in the loop (MUTANT `bhcall_never`:
        // they do). Section 111B.8 (`budhoist` bit 1): a body whose only helper calls are write barriers (`TBAR`: the collector's barrier
        // runs no Lua code and touches neither the budget word nor the poll flag; its call site saves the count and budget registers like
        // any other live value) is hoisted too (MUTANT `bhtbar_never`: no such body is). Section 111-I: the two admissions compose (a call
        // site either one admits does not keep the budget in the loop).
        let bh_tbar = env.bh_tbar && !mutants::active("bhtbar_never");
        let calls = ir.ins[l..]
            .iter()
            .any(|x| super::ra::is_call(ir, x) && !Self::bh_pure_call(ir, env, x));
        if !calls && bh_tbar && ir.ins[l..].iter().any(|x| super::ra::is_call(ir, x)) {
            BH_TBAR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if calls
            || usize::from(al.nspill) + usize::from(BH_SLOT_K) + 1 > usize::from(ITER_SLOT)
            || e2_end.is_some_and(|e| e > l)
        {
            return None;
        }
        let n = ir.ins.len();
        // (the PHIs follow the `LOOP` marker)
        let pi = (l + 1..n).find(|&j| ir.ins[j].op != TOp::Phi)?;
        let bi = pi + 1;
        if bi >= g || ir.ins[pi].op != TOp::Poll || ir.ins[bi].op != TOp::Budget {
            return None;
        }
        let cref = ir.ins[g].a;
        if !TraceIr::is_ins(cref) {
            return None;
        }
        let ci = usize::from(cref - REF_BIAS);
        if ci <= l
            || ir.ins[ci].op != TOp::Phi
            || al.ins[ci].dst != Loc::G(c)
            || al.ins[ci].has_stores()
            || al.forced_spills.iter().any(|&(_, r)| r == cref)
        {
            return None;
        }
        for j in l + 1..n {
            let x = ir.ins[j];
            if (j > bi && matches!(x.op, TOp::Poll | TOp::Budget)) || x.op == TOp::Hshape {
                return None;
            }
            if j != g && j != g + 1 && j != ci && (x.a == cref || x.b == cref) {
                return None;
            }
            if x.flags & F_GUARD != 0 || matches!(x.op, TOp::Poll | TOp::Budget) {
                let s = aux_snap(x.aux);
                let locs = al.snap_locs.get(s as usize)?;
                let mut found = false;
                for (k, e) in ir.snap_entries(s).iter().enumerate() {
                    if e.r == cref {
                        if locs.get(k) != Some(&Loc::G(c)) {
                            return None;
                        }
                        found = true;
                    }
                }
                if !found {
                    return None;
                }
            }
        }
        let nb = i32::from(ir.ins[bi].a);
        if nb <= 0 {
            return None;
        }
        // (every product `k * n` stays below 2^30)
        let cap = (1i64 << 30) / i64::from(nb);
        let kmax = if env.pollk > 0 {
            i64::from(env.pollk).min(cap)
        } else {
            cap
        };
        if kmax < 2 {
            return None;
        }
        // Section 63 (`bhmin`): a loop whose recording saw fewer than `bhmin` iterations left keeps the per-iteration `POLL; BUDGET` body (both forms are
        // exact; a short loop that is mostly left early pays `setup` per entry and the refund trampoline per exit and saves little)
        if u64::from(env.bhmin) > ir.rec_trip && !mutants::active("bhmin_ignored") {
            BH_KEPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        let pre_has_call = ir.ins[..l].iter().any(|x| super::ra::is_call(ir, x));
        let skip_init_poll = env.pollk > 0
            && !pre_has_call
            && ir.ins.first().is_some_and(|x| x.op == TOp::Poll)
            && !mutants::active("poll_skip");
        BH_HOISTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(BhPlan {
            loop_idx: l,
            poll_idx: pi,
            budget_idx: bi,
            cnt: c,
            n: nb,
            kmax,
            drop_poll: env.pollk > 0,
            skip_init_poll,
            setup: self.label(),
        })
    }

    /// N1c: emits the tail planned by [`Self::cloop_plan`] (the guard `g`, the count register, the other in-place adds).
    /// When `snap_clob` is true, at least one back-edge move overwrites a register/slot read by `g`'s exit snapshot, so the
    /// exit test runs before the back-edge moves and tail adds (nothing to undo on real loop exit; chunk end applies them before `setup`).
    #[allow(clippy::too_many_arguments)]
    fn cloop_tail(
        &mut self,
        g: usize,
        cnt: V,
        pre_moves: &[(V, V)],
        adds: &[(V, Src)],
        undo: &[(V, i32)],
        skip_moves: &[usize],
        snap_clob: bool,
        loop_l: L,
    ) -> Result<(), AsmError> {
        let x = self.guard_label(g)?;
        let al: &'a Allocation = self.al;
        let imm = if mutants::active("cloop_cnt_imm2") {
            2
        } else {
            1
        };
        if snap_clob {
            let cold = self.label();
            self.br(Cc::Eq, cnt, Src::Imm(0), cold);
            self.push(Op::Sub(cnt, Src::Imm(imm)));
            for (mi, m) in al.backedge_seq.iter().enumerate() {
                if !skip_moves.contains(&mi) {
                    self.emit_move(*m);
                }
            }
            for &(d, s) in pre_moves {
                self.push(Op::MovR(d, s));
            }
            for &(d, s) in adds {
                self.push(Op::Add(d, s));
            }
            self.push(Op::Jmp(loop_l));
            self.bind_loop_end(true);
            self.bind(cold);
            let chunk_end = match self.bh {
                Some(_)
                    if self.env.entrytrim & 1 != 0
                        && mutants::active("entrytrim_direct_with_bias") =>
                {
                    None
                }
                Some(p) => {
                    let ce = self.label();
                    self.ld(7, W::B8, spill_m(self.ext_slot(BH_SLOT_K)));
                    self.br(Cc::Ne, 7, Src::Imm(0), ce);
                    Some((ce, p.setup))
                }
                _ => None,
            };
            let direct = match self.bh {
                Some(p) if self.env.entrytrim & 1 != 0 && !mutants::active("bh_bias_skip") => {
                    Some(p)
                }
                _ => None,
            };
            if let Some(p) = direct {
                let plain = self.plain_guard_label(g)?;
                if g < p.budget_idx {
                    let r = self
                        .env
                        .budget_reg
                        .expect("a hoisted budget needs the budget register");
                    self.push(Op::Add(r, Src::Imm(p.n)));
                }
                self.push(Op::Jmp(plain));
            } else {
                self.push(Op::Jmp(x));
            }
            if let Some((ce, setup)) = chunk_end {
                self.bind(ce);
                self.push(Op::Sub(cnt, Src::Imm(imm)));
                for (mi, m) in al.backedge_seq.iter().enumerate() {
                    if !skip_moves.contains(&mi) {
                        self.emit_move(*m);
                    }
                }
                for &(d, s) in pre_moves {
                    self.push(Op::MovR(d, s));
                }
                for &(d, s) in adds {
                    self.push(Op::Add(d, s));
                }
                self.ld(7, W::B8, spill_m(self.ext_slot(BH_SLOT_K)));
                if mutants::active("bh_chunk_end_bias_long") {
                    self.push(Op::Add(7, Src::Imm(1)));
                }
                self.push(Op::Add(cnt, Src::V(7)));
                if let Some(p) = self.bh.filter(|p| p.skip_init_poll) {
                    let x_poll = self.plain_guard_label(p.poll_idx)?;
                    self.poll_ops(x_poll);
                }
                self.push(Op::Jmp(setup));
            }
            for j in g..self.ir.ins.len() {
                self.track_tags(j);
            }
            return Ok(());
        }
        // section 102.3 (`cloop` bit 1): the back-edge moves (checked by `cloop_plan`)
        for (mi, m) in al.backedge_seq.iter().enumerate() {
            if !skip_moves.contains(&mi) {
                self.emit_move(*m);
            }
        }
        for &(d, s) in pre_moves {
            self.push(Op::MovR(d, s));
        }
        for &(d, s) in adds {
            self.push(Op::Add(d, s));
        }
        self.push(Op::SubJae {
            d: cnt,
            imm,
            to: loop_l,
        });
        self.bind_loop_end(true);
        // Section 59: the chunk ended; a nonzero bias means the loop goes on: the true count of the next head is `-1 + bias`, back to `setup`
        let chunk_end = match self.bh {
            Some(_)
                if self.env.entrytrim & 1 != 0 && mutants::active("entrytrim_direct_with_bias") =>
            {
                None
            }
            Some(p) => {
                let ce = self.label();
                self.ld(7, W::B8, spill_m(self.ext_slot(BH_SLOT_K)));
                self.br(Cc::Ne, 7, Src::Imm(0), ce);
                Some((ce, p.setup))
            }
            _ => None,
        };
        // the loop ends (`count == 0` in front of the subtraction): the registers get their values in front of the guard back
        if !mutants::active("cloop_no_fixup_cnt") {
            self.push(Op::Add(cnt, Src::Imm(1)));
        }
        // (the index registers: their stack slots are dead at the loop's end, no program can observe them, so no mutant exists for a wrong
        // restore; the snapshot still gets the exact value)
        for &(d, s) in adds.iter().rev() {
            self.push(Op::Sub(d, s));
        }
        // Undo reversible back-edge moves (`d <- d + imm`) on real loop exit (chunk end skips this since the loop continues).
        for &(d, step) in undo.iter().rev() {
            self.push(Op::Sub(d, Src::Imm(step)));
        }
        // Section 179AN (`entrytrim` bit 0): this is the zero-bias fall-through (`cnt == 0`, bias 0: the refund trampoline of the guard would add
        // `extra * n` and nothing else), so the loop leaves through the plain exit; `extra` is 1 only when the guard stands in front of the body's
        // `BUDGET` position
        let direct = match self.bh {
            Some(p) if self.env.entrytrim & 1 != 0 && !mutants::active("bh_bias_skip") => Some(p),
            _ => None,
        };
        if let Some(p) = direct {
            let plain = self.plain_guard_label(g)?;
            if g < p.budget_idx {
                let r = self
                    .env
                    .budget_reg
                    .expect("a hoisted budget needs the budget register");
                self.push(Op::Add(r, Src::Imm(p.n)));
            }
            self.push(Op::Jmp(plain));
        } else {
            self.push(Op::Jmp(x));
        }
        if let Some((ce, setup)) = chunk_end {
            self.bind(ce);
            if mutants::active("bh_chunk_end_bias_long") {
                self.push(Op::Add(7, Src::Imm(1)));
            }
            self.push(Op::Add(cnt, Src::V(7)));
            if let Some(p) = self.bh.filter(|p| p.skip_init_poll) {
                let x_poll = self.plain_guard_label(p.poll_idx)?;
                self.poll_ops(x_poll);
            }
            self.push(Op::Jmp(setup));
        }
        for j in g..self.ir.ins.len() {
            self.track_tags(j);
        }
        Ok(())
    }

    /// N1c (`cloop`): the tail of a peeled loop body that the counted-loop back-edge replaces. The body ends with the loop-ending guard `NE count, #0`, the
    /// count's `ADD count, #-1` and further integer `ADD reg, #imm` (the index, the carried negated index), every one in place (destination register = first
    /// operand register), nothing else, and the back-edge moves are empty. The guard and the adds are then
    /// `add reg, imm...; sub count, 1; jae head` (the borrow of the subtraction is the guard: `count == 0` before it) and the fall-through restores the
    /// registers (`add count, 1; sub reg, imm...`) before it leaves through the guard's own exit, so the snapshot sees the state in front of the adds.
    /// Returns the guard's index, the count register and the other adds in program order.
    #[allow(clippy::type_complexity)]
    fn cloop_plan(
        &self,
        e2_end: Option<usize>,
        fused_none: bool,
    ) -> Option<(
        usize,
        V,
        Vec<(V, V)>,
        Vec<(V, Src)>,
        Vec<(V, i32)>,
        Vec<usize>,
        bool,
    )> {
        let (ir, al) = (self.ir, self.al);
        if !self.env.cloop
            || ir.loop_at.is_none()
            || ir.rec_call.is_some()
            || ir.rec_ret.is_some()
            || self.env.side.is_some()
            || (!al.backedge_seq.is_empty() && !(self.env.cloop_mv && fused_none))
        {
            return None;
        }
        let n = ir.ins.len();
        let g = (0..n).rev().find(|&k| ir.ins[k].flags & F_GUARD != 0)?;
        if g + 2 > n || e2_end.is_some_and(|e| e > g) {
            return None;
        }
        let ng = ir.ins[g];
        let og = al.ins[g].ops;
        let Loc::G(c) = og[0] else { return None };
        if ng.op != TOp::Ne
            || ng.t != Ty::I64
            || !TraceIr::is_ins(ng.a)
            || ir.as_int(ng.b) != Some(0)
            || c == 7
            || !matches!(og[1], Loc::Const(_))
        {
            return None;
        }
        let ng_locs = al.snap_locs.get(aux_snap(ng.aux) as usize)?;
        let mut pre_moves: Vec<(V, V)> = Vec::new();
        let mut adds: Vec<(V, Src)> = Vec::new();
        let mut skip_moves: Vec<usize> = Vec::new();
        for j in g..n {
            let a = &al.ins[j];
            if a.has_pre() || a.has_post() || a.has_stores() {
                return None;
            }
            if j == g {
                continue;
            }
            let ins = ir.ins[j];
            let (Loc::G(d), Loc::G(x)) = (a.dst, a.ops[0]) else {
                return None;
            };
            if ins.op != TOp::Add || ins.t != Ty::Int || ins.flags & F_GUARD != 0 || d == 7 {
                return None;
            }
            // Lag-1 constant-step swap: `d = x + #imm` followed by `V7 <- d; d <- x; x <- V7`
            // becomes `mov d, x; add x, #imm` when `d` is dead at exit `g`.
            if j > g + 1 && d != x {
                if let Loc::Const(k) = a.ops[1] {
                    let v = fits(self.kbits_of(k) as i64)?;
                    if d == c || x == 7 || x == c || ng_locs.contains(&Loc::G(d)) {
                        return None;
                    }
                    let mi = al.backedge_seq.windows(3).position(|w| {
                        w[0].dst == Loc::G(7)
                            && w[0].src == Loc::G(d)
                            && w[1].dst == Loc::G(d)
                            && w[1].src == Loc::G(x)
                            && w[2].dst == Loc::G(x)
                            && w[2].src == Loc::G(7)
                    })?;
                    let is_swap = |k: usize| k >= mi && k < mi + 3;
                    if (mi..mi + 3).any(|k| skip_moves.contains(&k))
                        || al.backedge_seq.iter().enumerate().any(|(k, m)| {
                            !is_swap(k)
                                && (m.dst == Loc::G(d) || m.src == Loc::G(d) || m.dst == Loc::G(x))
                        })
                        || al.ins[j + 1..n].iter().any(|o| o.ops.contains(&Loc::G(d)))
                        || adds
                            .iter()
                            .any(|&(e, s)| e == x || e == d || s == Src::V(x) || s == Src::V(d))
                        || pre_moves
                            .iter()
                            .any(|&(pd, ps)| pd == d || ps == d || pd == x)
                    {
                        return None;
                    }
                    pre_moves.push((d, x));
                    adds.push((x, Src::Imm(v)));
                    skip_moves.extend([mi, mi + 1, mi + 2]);
                    continue;
                }
            }
            // Commutative back-edge-absorbed `ADD`: `d = x + y` followed by `backedge: y <- d`
            // (happens when `ADD` is canonicalized with the lower-ref loop-invariant step `x` first
            // and the induction PHI `y` second) is equivalent to in-place `y += x`.
            if j > g + 1 && d != x {
                let Loc::G(y) = a.ops[1] else {
                    return None;
                };
                if d == c
                    || x == 7
                    || x == c
                    || y == 7
                    || y == c
                    || y == x
                    || y == d
                    || ng_locs.contains(&Loc::G(d))
                {
                    return None;
                }
                let mi = al
                    .backedge_seq
                    .iter()
                    .position(|m| m.dst == Loc::G(y) && m.src == Loc::G(d))?;
                if skip_moves.contains(&mi)
                    || al
                        .backedge_seq
                        .iter()
                        .enumerate()
                        .any(|(k, m)| k != mi && (m.src == Loc::G(d) || m.dst == Loc::G(d)))
                    || al.ins[j + 1..n].iter().any(|o| o.ops.contains(&Loc::G(d)))
                    || adds.iter().any(|&(e, _)| e == y || e == x)
                    || adds.iter().any(|&(_, s)| s == Src::V(y))
                    || pre_moves
                        .iter()
                        .any(|&(pd, ps)| pd == y || pd == x || pd == d || ps == y || ps == d)
                {
                    return None;
                }
                adds.push((y, Src::V(x)));
                skip_moves.push(mi);
                continue;
            }
            // the step: a constant that fits an immediate, or a register nothing in the tail changes (a loop with a run-time step)
            let (imm, step) = match a.ops[1] {
                Loc::Const(k) => {
                    let v = fits(self.kbits_of(k) as i64)?;
                    (Some(v), Src::Imm(v))
                }
                Loc::G(y) if y != 7 && y != c && y != d => (None, Src::V(y)),
                _ => return None,
            };
            if d != x {
                return None;
            }
            if j == g + 1 {
                if ins.a != ng.a || d != c || imm != Some(-1) {
                    return None;
                }
            } else if d == c
                || adds.iter().any(|&(e, _)| e == d)
                || adds.iter().any(|&(_, s)| s == Src::V(d))
                || pre_moves
                    .iter()
                    .any(|&(pd, ps)| pd == d || ps == d || matches!(step, Src::V(y) if y == pd))
            {
                return None;
            } else {
                adds.push((d, step));
            }
        }
        // Section 102.3 (`cloop` bit 1): the back-edge moves go in front of the tail; each is register to register (or a constant into a register),
        // its destination is neither read through the loop-ending guard's snapshot nor by the tail (the count, the adds and their steps), and the
        // tail writes no source of a move
        let mut snap_clob = false;
        let mut undo: Vec<(V, i32)> = Vec::new();
        if !al.backedge_seq.is_empty() && skip_moves.len() < al.backedge_seq.len() {
            // (policy, section 102.3: not in a body with a float rounding op unless bit 2 is set: lib/m_floor's `roundsd`-bound loop lost 4-6 %
            // cycles with 27 % fewer instructions; a ban of every float body cost m_tointeger's -9 %)
            let l = usize::from(ir.loop_at? - REF_BIAS);
            if !self.env.cloop_fmv && ir.ins[l..].iter().any(|x| x.op == TOp::Ffloor) {
                return None;
            }
            let s = aux_snap(ng.aux);
            let locs = al.snap_locs.get(s as usize)?;
            let snap_ents = ir.snap_entries(s);
            let reg_of = |l: Loc| match l {
                Loc::G(n) => Some((false, n)),
                Loc::X(n) => Some((true, n)),
                _ => None,
            };
            for (mi, m) in al.backedge_seq.iter().enumerate() {
                if skip_moves.contains(&mi) {
                    continue;
                }
                // section 110.4 (`cloop` bit 3): a move of a register into a spill slot (a carried value that only snapshots read) is a
                // store in front of the tail: the tail reads no spill slot, the same snapshot rule holds (MUTANT `cloopsp_never`: inert)
                if let (Loc::Spill(_), true) = (
                    m.dst,
                    self.env.cloop_sp && !mutants::active("cloopsp_never"),
                ) {
                    let sr = reg_of(m.src)?;
                    if locs.contains(&m.dst) {
                        snap_clob = true;
                    }
                    if sr == (false, c) || adds.iter().any(|&(e, _)| (false, e) == sr) {
                        return None;
                    }
                    continue;
                }
                let d = reg_of(m.dst)?;
                if !(reg_of(m.src).is_some() || matches!(m.src, Loc::Const(_))) {
                    return None;
                }
                if !mutants::active("cloopmv_snap_ignored") && locs.contains(&m.dst) {
                    // If `m.src` is modified by `adds`, skip `rev_imm` and mark `snap_clob = true` directly.
                    let src_in_adds = matches!(reg_of(m.src), Some((false, sr)) if adds.iter().any(|&(e, _)| e == sr));
                    // Check if `m` is a reversible `G(dr) <- G(sr)` where `sr = old_dr + imm` (exact mod 2^64):
                    // if so, keep the single-branch `SubJae` loop and emit `sub dr, imm` on the cold exit path.
                    let rev_imm = if src_in_adds {
                        None
                    } else if let (Loc::G(dr), Loc::G(sr)) = (m.dst, m.src) {
                        let isolated = dr != sr
                            && al
                                .backedge_seq
                                .iter()
                                .filter(|o| o.dst == Loc::G(dr) || o.src == Loc::G(dr))
                                .count()
                                == 1
                            && al.backedge_seq.iter().all(|o| o.dst != Loc::G(sr));
                        if isolated {
                            let mut phi_ref = None;
                            let mut all_same = true;
                            for (k, e) in snap_ents.iter().enumerate() {
                                if locs.get(k) == Some(&Loc::G(dr)) {
                                    match phi_ref {
                                        None => phi_ref = Some(e.r),
                                        Some(r) if r == e.r => {}
                                        Some(_) => {
                                            all_same = false;
                                            break;
                                        }
                                    }
                                }
                            }
                            if let (true, Some(pr)) = (all_same, phi_ref) {
                                if TraceIr::is_ins(pr) {
                                    let pi = usize::from(pr - REF_BIAS);
                                    if pi > l
                                        && pi < g
                                        && ir.ins[pi].op == TOp::Phi
                                        && al.ins[pi].dst == Loc::G(dr)
                                        && TraceIr::is_ins(ir.ins[pi].b)
                                    {
                                        let ri = usize::from(ir.ins[pi].b - REF_BIAS);
                                        if ri > l
                                            && ri < g
                                            && ir.ins[ri].op == TOp::Add
                                            && ir.ins[ri].t == Ty::Int
                                            && ir.ins[ri].a == pr
                                            && al.ins[ri].dst == Loc::G(sr)
                                            && al.ins[pi + 1..g].iter().all(|a| a.dst != Loc::G(dr))
                                            && al.ins[ri + 1..g].iter().all(|a| a.dst != Loc::G(sr))
                                        {
                                            ir.as_int(ir.ins[ri].b).and_then(fits)
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(step) = rev_imm {
                        undo.push((d.1, step));
                    } else {
                        snap_clob = true;
                    }
                }
                if d == (false, c)
                    || d == (false, 7)
                    || adds
                        .iter()
                        .any(|&(e, st)| (false, e) == d || st == Src::V(d.1) && !d.0)
                {
                    return None;
                }
                if let Some((false, sr)) = reg_of(m.src) {
                    if sr == c {
                        return None;
                    }
                    // `backedge_seq` runs before `adds` on every path, so reading a register in `adds`
                    // is safe when `m` is reg-to-reg, no later move reads `m.dst`, and no move writes `sr`.
                    if adds.iter().any(|&(e, _)| e == sr) {
                        let safe =
                            m.dst != m.src
                                && al.backedge_seq.iter().enumerate().all(|(k, o)| {
                                    (k <= mi || o.src != m.dst) && o.dst != Loc::G(sr)
                                });
                        if !safe {
                            return None;
                        }
                    }
                }
            }
        }
        Some((g, c, pre_moves, adds, undo, skip_moves, snap_clob))
    }

    /// Q1: the last instruction of a looped body is an integer `ADD` (`x = a + b`, `x` in `D`) whose back-edge moves are exactly the
    /// 2-cycle `a <- D` (the PHI of `a` takes `x`), `D <- a` (the PHI living in `D` takes the old `a`): `mov D, a; add a, b` replaces
    /// `mov D, a; add D, b; mov V7, D; mov D, a; mov a, V7` (the generic form of a swap). Emits it and returns true, or emits nothing
    /// and returns false. Sound because no instruction follows (no guard reads `D` or the old `a` through a snapshot), `D` is read by
    /// no other move and holds nothing the add still needs (`b != D`), and the add wraps (sets no flag any code reads).
    fn last_add_in_place(&mut self, i: usize) -> bool {
        let (ins, a) = (self.ir.ins[i], &self.al.ins[i]);
        if ins.op != TOp::Add || ins.t != Ty::Int || a.has_pre() || a.has_post() || a.has_stores() {
            return false;
        }
        let (Loc::G(d), Loc::G(x)) = (a.dst, a.ops[0]) else {
            return false;
        };
        let bloc = a.ops[1];
        if d == x || d == 7 || x == 7 || bloc == Loc::G(d) {
            return false;
        }
        if !matches!(bloc, Loc::G(_) | Loc::Const(_)) {
            return false;
        }
        let live: Vec<&Move> = self
            .al
            .backedge_moves
            .iter()
            .filter(|m| m.dst != m.src && m.dst != Loc::None && m.src != Loc::None)
            .collect();
        let pat = live.len() == 2
            && live
                .iter()
                .any(|m| m.dst == Loc::G(x) && m.src == Loc::G(d))
            && live
                .iter()
                .any(|m| m.dst == Loc::G(d) && m.src == Loc::G(x));
        if !pat {
            return false;
        }
        if !mutants::active("phi_inplace_nocopy") {
            self.push(Op::MovR(d, x));
        }
        let s = self.src(bloc, 7);
        self.push(Op::Add(x, s));
        true
    }

    fn ins(&mut self, i: usize, loop_l: L) -> Result<(), AsmError> {
        if asmmap_on() {
            let l = self.label();
            self.bind(l);
            self.irmap.push((i as u32, l));
        }
        let ir = self.ir;
        let ins = ir.ins[i];
        let dst = self.dst(i);
        let ops = self.ops(i);
        match ins.op {
            TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr => {
                let b = if ins.op == TOp::Kpri {
                    0
                } else {
                    self.kbits_of(ins.a)
                };
                match dst {
                    Loc::G(d) => self.push(Op::Mov(d, b)),
                    Loc::X(d) => self.ldf_const(d, b),
                    _ => {}
                }
            }
            TOp::Sload => self.sload(i)?,
            TOp::Xload => {
                // Section 52 (`resink`): a replayed field value from the exit area's replay words
                let m = M {
                    base: Base::Cnt,
                    off: super::exit_area::FROM_R15
                        + (super::exit_area::RP + 8 * usize::from(ins.a)) as i32,
                };
                match dst {
                    Loc::G(d) => {
                        if matches!(ins.t, Ty::Nil | Ty::False | Ty::True) {
                            self.push(Op::Mov(d, 0));
                        } else {
                            self.ld(d, W::B8, m);
                        }
                    }
                    Loc::X(d) => self.push(Op::LdF { dst: d, m }),
                    _ => {}
                }
            }
            // N1a: a fused index sum is read by its accesses, nothing to emit
            TOp::Add if self.al.fused[i] => {}
            // Section 93.1: a flags mask fused into its compare
            TOp::Band if self.al.fused[i] => {}
            TOp::Add | TOp::Sub | TOp::Mul | TOp::Band | TOp::Bor | TOp::Bxor => self.ibin(i)?,
            TOp::Neg | TOp::Bnot => {
                let d = self.g(dst);
                match ops[0] {
                    Loc::Const(_) => {
                        let b = self.kbits_of(match ops[0] {
                            Loc::Const(r) => r,
                            _ => unreachable!(),
                        }) as i64;
                        let v = if ins.op == TOp::Neg {
                            b.wrapping_neg()
                        } else {
                            !b
                        };
                        self.push(Op::Mov(d, v as u64));
                    }
                    Loc::G(a) => {
                        if a != d {
                            self.push(Op::MovR(d, a));
                        }
                        self.push(if ins.op == TOp::Neg {
                            Op::Neg(d)
                        } else {
                            Op::Not(d)
                        });
                    }
                    l => panic!("operand {l:?}"),
                }
            }
            TOp::Shl | TOp::Shr => self.shift(i)?,
            TOp::Idiv | TOp::Mod => self.idivmod(i)?,
            TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv | TOp::Fmin | TOp::Fmax => self.fbin(i),
            TOp::Fneg | TOp::Fabs => {
                let d = Self::xreg(dst);
                self.load_x(d, ops[0]);
                self.push(if ins.op == TOp::Fneg {
                    Op::FNeg(d)
                } else {
                    Op::FAbs(d)
                });
            }
            TOp::Fsqrt => {
                let d = Self::xreg(dst);
                match ops[0] {
                    Loc::X(a) => self.push(Op::FSqrt(d, a)),
                    c => {
                        self.load_x(d, c);
                        self.push(Op::FSqrt(d, d));
                    }
                }
            }
            TOp::Ffloor => {
                let d = Self::xreg(dst);
                match ops[0] {
                    Loc::X(a) => self.push(Op::FFloor(d, a)),
                    c => {
                        self.load_x(d, c);
                        self.push(Op::FFloor(d, d));
                    }
                }
            }
            TOp::ConvNumInt => {
                let d = Self::xreg(dst);
                let a = self.reg(ops[0], 7);
                self.push(Op::I2Fx(d, a));
            }
            TOp::F2iExact => {
                let x = self.guard_label(i)?;
                let src = match ops[0] {
                    Loc::X(n) => n,
                    c => {
                        // X0 is unallocatable in a trace that has F2I_EXACT (`ra::op_clobbers`)
                        self.load_x(0, c);
                        0
                    }
                };
                // through V7: the micro-op writes its destination on the failing path too, and the destination
                // register may hold a value the exit restores
                // P2 (`f2ifl`): the operand is a floor (integral, or NaN / inf / out of range): `cvttsd2si` alone decides
                let fl = self.env.f2ifl
                    && ((TraceIr::is_ins(ins.a) && self.ir.at(ins.a).op == TOp::Ffloor)
                        || mutants::active("f2ifl_all"))
                    && !mutants::active("f2ifl_never");
                let d = self.g(dst);
                let direct = fl
                    && d != 7
                    && self
                        .snap_locs_of(aux_snap(ins.aux) as usize)
                        .is_some_and(|locs| !locs.contains(&Loc::G(d)));
                if fl {
                    self.push(Op::F2IFloor {
                        dst: if direct { d } else { 7 },
                        src,
                        to: x,
                    });
                } else {
                    self.push(Op::F2IExact { dst: 7, src, to: x });
                }
                if !direct {
                    self.push(Op::MovR(d, 7));
                }
            }
            // A1: the guard behind an inline `NEWREF` (the address of a node, never 0) is not assembled
            TOp::Ne if self.after_inline_newref(ins) => {}
            TOp::Eq | TOp::Ne | TOp::Lt | TOp::Le | TOp::Gt | TOp::Ge | TOp::Ult | TOp::Uge => {
                self.icmp(i)?;
                // section 111A-L (`streqx`): the inline outcomes of the fused compare two instructions back continue here
                if ins.op == TOp::Eq && i >= 2 && self.streq_fusable(i - 2).is_some() {
                    let l = self.streq_cont_label(i - 2);
                    self.bind(l);
                }
            }
            TOp::Fcmp => self.fcmp(i)?,
            TOp::Eqref => self.eqref(i)?,
            // Section 93.1: fused into the compare that uses it
            TOp::Fload if self.al.fused[i] => {}
            TOp::Fload => {
                let d = self.g(dst);
                let (w, off) = match ins.b {
                    b if b == Field::Asize as Ref => (W::B4, table::ASIZE),
                    b if b == Field::Array as Ref => (W::B8, table::ARRAY),
                    b if b == Field::Metatable as Ref => (W::B8, table::METATABLE),
                    b if b == Field::Flags as Ref => (W::B1, table::FLAGS),
                    b if b == Field::Lsizenode as Ref => (W::B1, table::LSIZENODE),
                    b if b == Field::Node as Ref => (W::B8, table::NODE),
                    b => return unsup(format!("table field {b}")),
                };
                let t = self.reg(ops[0], 7);
                self.ld(d, w, rm(t, off as i32));
            }
            TOp::Aref | TOp::Uref => {
                if !self.al.fused[i] {
                    if ins.op == TOp::Uref {
                        // an unfused UREF is the `UpVal` pointer
                        let d = self.g(dst);
                        self.upval_ptr(ops[0], ops[1], d)?;
                    } else {
                        return unsup("an AREF that is not fused into its memory users");
                    }
                }
            }
            TOp::Aload => self.aload(i)?,
            TOp::Astore => self.astore(i)?,
            TOp::Hrefk => self.hrefk(i)?,
            TOp::Hrefv => self.hrefv(i)?,
            TOp::Hmiss => self.hmiss(i)?,
            TOp::Hshape => self.hshape(i)?,
            TOp::Hload => self.hload(i)?,
            TOp::Hstore => self.hstore(i)?,
            TOp::Uload | TOp::Ustore | TOp::Uvrel | TOp::Uvge => self.uop(i)?,
            TOp::Retf => self.retf(i)?,
            TOp::Lroot => self.lroot_guard(i)?,
            TOp::Tailf => self.tailf(i, ops[0])?,
            TOp::Tbar => self.tbar(i)?,
            TOp::Atouch => self.atouch(i)?,
            TOp::Calln => self.calln(i)?,
            TOp::Tlen if matches!(self.ir.ty_of(ins.a), Ty::ShrStr | Ty::LngStr) => {
                // P-B: the length of a string is a load (`shrlen` byte / `u.len` word), no helper call
                let d = self.g(dst);
                let (w, off) = if self.ir.ty_of(ins.a) == Ty::ShrStr {
                    (
                        if mutants::active("tlen_str_wide") {
                            W::B8
                        } else {
                            W::B1
                        },
                        rn_core::jit_layout::string::SHRLEN,
                    )
                } else {
                    (W::B8, rn_core::jit_layout::string::LNGLEN)
                };
                let t = self.reg(ops[0], 7);
                self.ld(d, w, rm(t, off as i32));
            }
            TOp::Newref if ins.aux & nrplan::INLINE != 0 => self.newref_inline(i)?,
            TOp::Tnew
            | TOp::Newref
            | TOp::Tlen
            | TOp::Tset
            | TOp::Tnext
            | TOp::Snew
            | TOp::Concat
            | TOp::Strto
            | TOp::Lib => self.class_a(i)?,
            TOp::Sstore => {
                let slot = ins.aux as u16;
                self.store_slot(slot, ins.a, ops[0])?;
            }
            TOp::Tvirt => {
                if self.env.vcell == 0 {
                    return unsup("TVIRT without a virtual-byte cell");
                }
                let n = ins.aux as i32;
                self.push(Op::Mov(7, self.env.vcell));
                self.push(Op::AddM {
                    w: W::B8,
                    m: rm(7, 0),
                    imm: n,
                });
            }
            TOp::Loop => {
                for m in &self.al.entry_seq.clone() {
                    self.emit_move(*m);
                }
                if self.bh.is_none() && self.env.avx2_vec {
                    self.try_emit_avx2_fvec_loop(i)?;
                }
                // Hoist loop-body FP constants into completely unused XMM registers (X15..X2) when the body has no helper calls.
                let body_pure = self.ir.ins[i + 1..].iter().all(|ins| {
                    matches!(
                        ins.op,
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
                            | TOp::Astore
                            | TOp::Uref
                            | TOp::Uload
                            | TOp::Ustore
                            | TOp::Hrefk
                            | TOp::Hload
                            | TOp::Hstore
                            | TOp::Atouch
                            | TOp::Poll
                            | TOp::Budget
                            | TOp::Phi
                    )
                });
                if body_pure {
                    let mut used_x: u16 = 0b11; // keep X0, X1 free for scratch
                    for x in 2..16u8 {
                        if self.al.uses_xmm(x) {
                            used_x |= 1u16 << x;
                        }
                    }
                    // Reserve the scratch XMM register used by `fcmp` (`self.ffree_x` / highest unused XMM reg).
                    if let Some(fx) = self
                        .ffree_x
                        .unwrap_or_else(|| (0..16u8).rev().find(|&x| !self.al.uses_xmm(x)))
                    {
                        used_x |= 1u16 << fx;
                    }
                    let mut cands: Vec<u64> = Vec::new();
                    for k in i + 1..self.ir.ins.len() {
                        let bi = self.ir.ins[k];
                        if matches!(
                            bi.op,
                            TOp::Fadd
                                | TOp::Fsub
                                | TOp::Fmul
                                | TOp::Fdiv
                                | TOp::Fmin
                                | TOp::Fmax
                                | TOp::Fcmp
                        ) {
                            for o in self.al.ins[k].ops {
                                if let Loc::Const(r) = o {
                                    if self.ir.ty_of(r) == Ty::Num {
                                        let b = self.kbits_of(r);
                                        if !cands.contains(&b) {
                                            cands.push(b);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let mut next_x: u8 = 15;
                    let mut plan: Vec<(u64, X)> = Vec::new();
                    for b in cands {
                        while next_x >= 2 && (used_x & (1u16 << next_x)) != 0 {
                            next_x -= 1;
                        }
                        if next_x < 2 || (used_x & (1u16 << next_x)) != 0 {
                            break;
                        }
                        plan.push((b, next_x));
                        used_x |= 1u16 << next_x;
                        next_x -= 1;
                    }
                    for &(b, xr) in &plan {
                        self.ldf_const(xr, b);
                    }
                    self.loop_fconsts = plan;
                }
                if let Some(p) = self.bh {
                    self.bh_setup(p)?;
                    if self.env.avx2_vec {
                        self.try_emit_avx2_vec_loop(i, p);
                        self.try_emit_avx2_int_loop(i, p);
                        self.try_emit_strided_tag_fill(i, p);
                    }
                } else if self.pc.is_some() {
                    let prev_pc = self.pc.take();
                    if !self.try_emit_while_strided_tag_fill(i) {
                        self.pc = prev_pc;
                        if let Some(p) = self.pc {
                            if !self.try_emit_exact_float_for(i, p)? {
                                self.try_emit_bounded_while_fp(i, p)?;
                            }
                            self.pc_setup(p)?;
                        }
                    }
                } else {
                    self.try_emit_while_strided_tag_fill(i);
                }
                self.head_pad();
                self.bind(loop_l);
                self.count_iteration();
                self.in_loop = !self.loop_fconsts.is_empty();
            }
            TOp::Phi => {}
            // Section 59: the hoisted loop's body charges nothing (the chunk is charged at `setup`) and, with `pollk`, polls at `setup` only
            TOp::Budget if self.bh.is_some_and(|p| p.budget_idx == i) => {}
            TOp::Poll if self.bh.is_some_and(|p| p.poll_idx == i && p.drop_poll) => {}
            TOp::Poll if self.pc.is_some_and(|p| p.poll_idx == i) => {}
            TOp::Budget if self.pc.is_some_and(|p| p.budget_idx == i) => {
                let p = self.pc.unwrap();
                let r = self
                    .env
                    .budget_reg
                    .expect("a poll-clamped loop needs the budget register");
                self.push(Op::SubJl {
                    d: r,
                    imm: p.n,
                    to: p.refill,
                });
                self.bind(p.resume);
            }
            TOp::Poll => {
                if !mutants::active("poll_skip") {
                    let x = self.guard_label(i)?;
                    self.poll_ops(x);
                }
            }
            TOp::Budget => {
                let x = self.guard_label(i)?;
                let n = i32::from(ins.a);
                let cnt = M {
                    base: Base::Cnt,
                    off: 0,
                };
                if let Some(r) = self.env.budget_reg {
                    if self.env.budget_sub
                        && !mutants::active("budget_no_check")
                        && !mutants::active("budget_no_store")
                    {
                        // P2-3a: `sub r, n; jl refund` and the refund stub adds `n` back before the real exit (the exit sees the budget as
                        // the compare-first form left it)
                        let refund = self.label();
                        self.bud_cold.push((refund, x, n));
                        self.push(Op::SubJl {
                            d: r,
                            imm: n,
                            to: refund,
                        });
                    } else {
                        if !mutants::active("budget_no_check") {
                            self.br(Cc::Lt, r, Src::Imm(n), x);
                        }
                        if !mutants::active("budget_no_store") {
                            self.push(Op::Sub(r, Src::Imm(n)));
                        }
                    }
                } else {
                    self.ld(7, W::B4, cnt);
                    if !mutants::active("budget_no_check") {
                        self.br(Cc::Lt, 7, Src::Imm(n), x);
                    }
                    self.push(Op::Sub(7, Src::Imm(n)));
                    if !mutants::active("budget_no_store") {
                        self.st(W::B4, cnt, Src::V(7));
                    }
                }
            }
        }
        Ok(())
    }

    fn g(&self, loc: Loc) -> V {
        match loc {
            Loc::G(n) => n,
            l => panic!("destination {l:?} is not a general register"),
        }
    }

    // ---- SLOAD ----------------------------------------------------------------------------------------------------------

    fn sload(&mut self, i: usize) -> Result<(), AsmError> {
        self.sload_g(i, true)
    }

    /// `SLOAD` `i`; `guard == false`: without its type check (the second entry of a root, A2).
    fn sload_g(&mut self, i: usize, guard: bool) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let slot = ins.a;
        if aux_bits(ins.aux) & SLOAD_CARRIED != 0 {
            // R1: a carried load is placed by the entry sequences
            return Ok(());
        }
        if guard && aux_bits(ins.aux) & 1 != 0 && !mutants::active("entry_no_typecheck") {
            let x = self.guard_label(i)?;
            let tag = if aux_bits(ins.aux) & SLOAD_ANYNUM != 0 {
                let ok = self.label();
                self.ld(7, W::B1, fm(slot, 0));
                self.br(
                    Cc::Eq,
                    7,
                    Src::Imm(i32::from(rn_core::value::LUA_VNUMINT)),
                    ok,
                );
                self.br(
                    Cc::Ne,
                    7,
                    Src::Imm(i32::from(rn_core::value::LUA_VNUMFLT)),
                    x,
                );
                self.ld(7, W::B8, fm(slot, 8));
                self.br(Cc::Ge, 7, Src::Imm(0), ok);
                self.push(Op::Add(7, Src::V(7)));
                self.br(Cc::Eq, 7, Src::Imm(0), x);
                self.bind(ok);
                None
            } else {
                match ins.t {
                    Ty::Nil => {
                        // any nil variant (nil, empty, absent key): `tag & 0x0F == 0`
                        self.ld(7, W::B1, fm(slot, 0));
                        self.push(Op::And(7, Src::Imm(0x0F)));
                        self.br(Cc::Ne, 7, Src::Imm(0), x);
                        None
                    }
                    t => match tag_of(t) {
                        Some(g) => Some(g),
                        None => return unsup(format!("SLOAD of type {t:?}")),
                    },
                }
            };
            if let Some(tag) = tag {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: fm(slot, 0),
                    imm: i32::from(tag as i8),
                    to: x,
                });
            }
        }
        match self.dst(i) {
            Loc::G(d) => {
                if matches!(ins.t, Ty::Nil | Ty::False | Ty::True) {
                    self.push(Op::Mov(d, 0));
                } else {
                    self.ld(d, W::B8, fm(slot, 8));
                }
            }
            Loc::X(d) => self.push(Op::LdF {
                dst: d,
                m: fm(slot, 8),
            }),
            _ => {}
        }
        Ok(())
    }

    // ---- integer arithmetic -----------------------------------------------------------------------------------------------

    fn ibin(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let d = self.g(self.dst(i));
        let bloc = ops[1];
        if ins.op == TOp::Add && self.is_unbias_add(i) {
            let Loc::G(a) = ops[0] else {
                return unsup("unbiased byte not in a register");
            };
            if a != d {
                self.push(Op::MovR(d, a));
            }
            return Ok(());
        }
        if self.env.lea_add && ins.op == TOp::Add {
            if let (Loc::G(a), Loc::Const(k)) = (ops[0], bloc) {
                if let Some(imm) = fits(self.kbits_of(k) as i64) {
                    if a != d {
                        let imm = if mutants::active("leaadd_disp_off1") {
                            imm.wrapping_add(1)
                        } else {
                            imm
                        };
                        self.push(Op::Lea(d, rm(a, imm)));
                        return Ok(());
                    }
                }
            }
        }
        // the work register: `d`, unless `d` is the second operand's register (then `V7`)
        let w = if matches!(bloc, Loc::G(n) if n == d) && ops[0] != bloc {
            7
        } else {
            d
        };
        match ops[0] {
            Loc::G(a) => {
                if a != w {
                    self.push(Op::MovR(w, a));
                }
            }
            Loc::Const(r) => {
                let b = self.kbits_of(r);
                self.push(Op::Mov(w, b));
            }
            l => panic!("operand {l:?}"),
        }
        let s = self.src(bloc, 7);
        if matches!(s, Src::V(7)) && w == 7 {
            return unsup("two scratch operands");
        }
        self.push(match ins.op {
            TOp::Add => Op::Add(w, s),
            TOp::Sub => Op::Sub(w, s),
            TOp::Mul => Op::Mul(w, s),
            TOp::Band => Op::And(w, s),
            TOp::Bor => Op::Or(w, s),
            TOp::Bxor => Op::Xor(w, s),
            _ => unreachable!(),
        });
        if w != d {
            self.push(Op::MovR(d, w));
        }
        Ok(())
    }

    /// `shiftl(a, b)` for `Shl`, `shiftl(a, -b)` for `Shr` (logical).
    fn shift(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let d = self.g(self.dst(i));
        let neg = ins.op == TOp::Shr;
        match ops[1] {
            Loc::Const(r) => {
                let y = self.kbits_of(r) as i64;
                let y = if neg { y.wrapping_neg() } else { y };
                self.load_g(d, ops[0]);
                if (1..=63).contains(&y) {
                    self.push(Op::ShlI(d, y as u8));
                } else if (-63..=-1).contains(&y) {
                    self.push(Op::ShrI(d, (-y) as u8));
                } else if y != 0 {
                    self.push(Op::Mov(d, 0));
                }
            }
            Loc::G(b) if super::bmi2_on() => {
                // section 120D (S4): BMI2 `shlx` / `shrx` with the count in the scratch V7 (no register kept out of the allocation)
                // (MUTANT `bmi2_shift_dir`: a left shift by a negative count shifts left)
                self.push(Op::MovR(7, b));
                if neg {
                    self.push(Op::Neg(7));
                }
                self.load_g(d, ops[0]);
                let (lneg, lzero, lend) = (self.label(), self.label(), self.label());
                self.br(Cc::Lt, 7, Src::Imm(0), lneg);
                self.br(Cc::Ge, 7, Src::Imm(64), lzero);
                self.push(Op::ShlX(d, 7));
                self.push(Op::Jmp(lend));
                self.bind(lneg);
                self.push(Op::Neg(7));
                self.br(Cc::Lt, 7, Src::Imm(0), lzero); // y == i64::MIN
                self.br(Cc::Ge, 7, Src::Imm(64), lzero);
                if mutants::active("bmi2_shift_dir") {
                    self.push(Op::ShlX(d, 7));
                } else {
                    self.push(Op::ShrX(d, 7));
                }
                self.push(Op::Jmp(lend));
                self.bind(lzero);
                self.push(Op::Mov(d, 0));
                self.bind(lend);
            }
            Loc::G(b) => {
                // count in V6 (`ra::op_clobbers` keeps V6 out of the allocation of a trace with a variable shift)
                self.push(Op::MovR(6, b));
                if neg {
                    self.push(Op::Neg(6));
                }
                self.load_g(d, ops[0]);
                let (lneg, lzero, lend) = (self.label(), self.label(), self.label());
                self.br(Cc::Lt, 6, Src::Imm(0), lneg);
                self.br(Cc::Ge, 6, Src::Imm(64), lzero);
                self.push(Op::ShlV(d));
                self.push(Op::Jmp(lend));
                self.bind(lneg);
                self.push(Op::Neg(6));
                self.br(Cc::Lt, 6, Src::Imm(0), lzero); // y == i64::MIN
                self.br(Cc::Ge, 6, Src::Imm(64), lzero);
                self.push(Op::ShrV(d));
                self.push(Op::Jmp(lend));
                self.bind(lzero);
                self.push(Op::Mov(d, 0));
                self.bind(lend);
            }
            l => panic!("operand {l:?}"),
        }
        Ok(())
    }

    fn load_g(&mut self, d: V, loc: Loc) {
        match loc {
            Loc::G(a) => {
                if a != d {
                    self.push(Op::MovR(d, a));
                }
            }
            Loc::Const(r) => {
                let b = self.kbits_of(r);
                self.push(Op::Mov(d, b));
            }
            l => panic!("operand {l:?}"),
        }
    }

    /// B4-4: `d = a // c` or `a % c` (floor semantics) for a constant `3 <= c <= 2^62` that is not a power of two, with `(mg, sh) =
    /// magic_u63(c)`. With `s = a >> 63` (all ones for a negative `a`) and `m = a ^ s` (`a` for `a >= 0`, `!a = -a - 1` otherwise, so
    /// `0 <= m < 2^63`): `floor(a / c) = (m / c) ^ s` (the identity `floor(a / c) = !floor(!a / c)` for negative `a`), and `m / c` is
    /// `mulhi(m, mg) >> sh` for every 63-bit `m`. `a % c = a - c * floor(a / c)`. Registers: `V7`, `V8` (`rax`, `rdx`), and `t` = the
    /// destination (saved / restored temporary when the destination is the dividend's register).
    fn div_magic(&mut self, d: V, a: V, c: i64, mg: u64, sh: u8, is_mod: bool) {
        let t = if d != a {
            d
        } else {
            let t = (0..=6u8)
                .find(|&v| v != a && Some(v) != self.env.budget_reg)
                .expect("a free temporary");
            self.saved.clear();
            self.save(Loc::G(t));
            t
        };
        self.push(Op::MovR(t, a));
        self.push(Op::SarI(t, 63)); // t = s
        self.push(Op::MovR(8, a));
        if !mutants::active("divmagic_no_sign") {
            self.push(Op::Xor(8, Src::V(t))); // V8 = m
        }
        let sh = if mutants::active("divmagic_shift_off") {
            sh + 1
        } else {
            sh
        };
        self.push(Op::MulHiU {
            dst: 8,
            a: 8,
            k: mg,
        });
        if sh > 0 {
            self.push(Op::ShrI(8, sh));
        }
        if !is_mod {
            if t == d {
                self.push(Op::Xor(d, Src::V(8)));
            } else {
                self.push(Op::Xor(8, Src::V(t)));
                self.push(Op::MovR(d, 8));
            }
        } else {
            self.push(Op::Xor(8, Src::V(t))); // V8 = floor(a / c)
            match fits(c) {
                Some(i) => self.push(Op::Mul(8, Src::Imm(i))),
                None => {
                    self.push(Op::Mov(7, c as u64));
                    self.push(Op::Mul(8, Src::V(7)));
                }
            }
            if d != a {
                self.push(Op::MovR(d, a));
            }
            self.push(Op::Sub(d, Src::V(8)));
        }
        if t != d {
            self.restore_all();
            self.saved.clear();
        }
    }

    /// `//` and `%` (`number::idiv` / `imod`, floor semantics, zero divisor exits, `-1` special-cased).
    fn idivmod(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let is_mod = ins.op == TOp::Mod;
        let d = self.g(self.dst(i));
        let (aloc, bloc) = (ops[0], ops[1]);
        let lend = self.label();
        if ins.flags & F_GUARD != 0 {
            let x = self.guard_label(i)?;
            match bloc {
                Loc::G(b) => self.br(Cc::Eq, b, Src::Imm(0), x),
                Loc::Const(r) => {
                    if self.kbits_of(r) == 0 {
                        return unsup("constant zero divisor with a guard");
                    }
                }
                l => panic!("operand {l:?}"),
            }
        }
        // P-N: a constant power-of-two divisor needs no `idiv` and no sign fix-up (two's complement floor semantics):
        // `a % 2^k = a & (2^k - 1)`, `a // 2^k = a >> k` (arithmetic). `k <= 31` keeps the mask an immediate.
        if let Loc::Const(r) = bloc {
            let c = self.kbits_of(r) as i64;
            if c > 1 && (c as u64).is_power_of_two() && c <= (1 << 31) {
                self.load_g(d, aloc);
                let k = c.trailing_zeros() as u8;
                if is_mod {
                    let mask = if mutants::active("mod_pow2_mask_k") {
                        c
                    } else {
                        c - 1
                    };
                    self.push(Op::And(d, Src::Imm(mask.min(i64::from(i32::MAX)) as i32)));
                } else if mutants::active("idiv_pow2_logical") {
                    self.push(Op::ShrI(d, k));
                } else {
                    self.push(Op::SarI(d, k));
                }
                self.bind(lend);
                return Ok(());
            }
        }
        // B4-4 (`divmagic`): a positive constant divisor that is not a power of two: floor division by multiplication
        if let (true, Loc::Const(r), Loc::G(a)) = (self.env.divmagic, bloc, aloc) {
            let c = self.kbits_of(r) as i64;
            if let Some((mg, sh)) = magic_u63(c) {
                self.div_magic(d, a, c, mg, sh, is_mod);
                self.bind(lend);
                return Ok(());
            }
        }
        // the -1 divisor: q = 0 - a, r = 0 (also avoids the idiv overflow trap)
        let neg1 = |cx: &mut Self| {
            if is_mod {
                cx.push(Op::Mov(7, 0));
            } else {
                match aloc {
                    Loc::G(a) => {
                        cx.push(Op::Mov(7, 0));
                        cx.push(Op::Sub(7, Src::V(a)));
                    }
                    Loc::Const(r) => {
                        let v = (cx.kbits_of(r) as i64).wrapping_neg();
                        cx.push(Op::Mov(7, v as u64));
                    }
                    l => panic!("operand {l:?}"),
                }
            }
            cx.push(Op::MovR(d, 7));
        };
        let lm1 = self.label();
        match bloc {
            Loc::Const(r) => {
                let c = self.kbits_of(r) as i64;
                if c == -1 {
                    neg1(self);
                    self.bind(lend);
                    return Ok(());
                }
            }
            Loc::G(b) => self.br(Cc::Eq, b, Src::Imm(-1), lm1),
            l => panic!("operand {l:?}"),
        }
        // registers: a, b in V0..V6 (materialised into temps when constant), q and r temps
        let mut used: Vec<V> = Vec::new();
        if let Loc::G(a) = aloc {
            used.push(a);
        }
        if let Loc::G(b) = bloc {
            used.push(b);
        }
        let mut pick = |cx: &mut Self, prefer: Option<V>| -> V {
            let cands: Vec<V> = prefer
                .into_iter()
                .chain(0..=6)
                .filter(|v| !used.contains(v) && Some(*v) != cx.env.budget_reg)
                .collect();
            let v = cands[0];
            used.push(v);
            v
        };
        let tq = pick(self, Some(d));
        let tr = pick(self, Some(d));
        let ta = if let Loc::Const(_) = aloc {
            Some(pick(self, None))
        } else {
            None
        };
        let tb = if let Loc::Const(_) = bloc {
            Some(pick(self, None))
        } else {
            None
        };
        let temps: Vec<V> = [Some(tq), Some(tr), ta, tb].into_iter().flatten().collect();
        self.saved.clear();
        for &t in &temps {
            if t != d {
                self.save(Loc::G(t));
            }
        }
        let a = match (aloc, ta) {
            (Loc::G(a), _) => a,
            (Loc::Const(r), Some(t)) => {
                let b = self.kbits_of(r);
                self.push(Op::Mov(t, b));
                t
            }
            _ => unreachable!(),
        };
        let b = match (bloc, tb) {
            (Loc::G(b), _) => b,
            (Loc::Const(r), Some(t)) => {
                let v = self.kbits_of(r);
                self.push(Op::Mov(t, v));
                t
            }
            _ => unreachable!(),
        };
        let lfix = self.label();
        self.push(Op::SDivRem { q: tq, r: tr, a, b });
        self.br(Cc::Eq, tr, Src::Imm(0), lfix);
        self.push(Op::MovR(7, tr));
        self.push(Op::Xor(7, Src::V(b)));
        self.br(Cc::Ge, 7, Src::Imm(0), lfix);
        if is_mod {
            self.push(Op::Add(tr, Src::V(b)));
        } else {
            self.push(Op::Sub(tq, Src::Imm(1)));
        }
        self.bind(lfix);
        let res = if is_mod { tr } else { tq };
        if res != d {
            self.push(Op::MovR(d, res));
        }
        // restore the temporaries (never `d`: it is not in the list)
        self.restore_all();
        self.saved.clear();
        if let Loc::G(_) = bloc {
            self.push(Op::Jmp(lend));
            self.bind(lm1);
            neg1(self);
        }
        self.bind(lend);
        Ok(())
    }

    // ---- floats ---------------------------------------------------------------------------------------------------------

    /// Fuses a single dead-after-use spill reload into `FBinM` / `FBin3M` (`subsd xmm0, [r15+off]`).
    fn try_fbin_spill_fused(&mut self, i: usize) -> bool {
        if !self.fal.ins.is_empty() {
            return false;
        }
        let ins = self.ir.ins[i];
        let op = match ins.op {
            TOp::Fadd => FOp::Add,
            TOp::Fsub => FOp::Sub,
            TOp::Fmul => FOp::Mul,
            TOp::Fdiv => FOp::Div,
            TOp::Fmin => FOp::Min,
            TOp::Fmax => FOp::Max,
            _ => return false,
        };
        let pre = self.al.pre(i);
        if pre.len() != 1 {
            return false;
        }
        let rel = pre[0];
        let Loc::X(b) = rel.reg else {
            return false;
        };
        let a_ins = &self.al.ins[i];
        let (Loc::X(d), Loc::X(a), Loc::X(op1)) = (a_ins.dst, a_ins.ops[0], a_ins.ops[1]) else {
            return false;
        };
        if op1 != b || a == b || d == b {
            return false;
        }
        // Check that `X(b)` is dead right after instruction `i`.
        let mut dead = self.al.post(i).iter().any(|r| r.reg == Loc::X(b));
        if !dead {
            dead = true;
            for j in (i + 1)..self.ir.ins.len() {
                let jins = self.ir.ins[j];
                if matches!(jins.op, TOp::Loop | TOp::Calln | TOp::Retf) {
                    dead = false;
                    break;
                }
                if self.al.pre(j).iter().any(|r| r.reg == Loc::X(b)) {
                    break;
                }
                let ja = &self.al.ins[j];
                if ja.ops.contains(&Loc::X(b)) {
                    dead = false;
                    break;
                }
                if jins.flags & F_GUARD != 0 {
                    let s = aux_snap(jins.aux) as usize;
                    if self
                        .al
                        .snap_locs
                        .get(s)
                        .is_some_and(|sl| sl.contains(&Loc::X(b)))
                    {
                        dead = false;
                        break;
                    }
                }
                if ja.dst == Loc::X(b) || self.al.post(j).iter().any(|r| r.reg == Loc::X(b)) {
                    break;
                }
                if j + 1 == self.ir.ins.len() {
                    if self.al.backedge_moves.iter().any(|m| m.src == Loc::X(b))
                        || self.al.end_locs.contains(&Loc::X(b))
                    {
                        dead = false;
                    }
                }
            }
            if i + 1 == self.ir.ins.len()
                && (self.al.backedge_moves.iter().any(|m| m.src == Loc::X(b))
                    || self.al.end_locs.contains(&Loc::X(b)))
            {
                dead = false;
            }
        }
        if !dead {
            return false;
        }
        let m = self
            .home_of(rel.slot)
            .map_or_else(|| spill_m(rel.slot), |slot| fm(slot, 8));
        if d != a && std::is_x86_feature_detected!("avx") {
            self.push(Op::FBin3M { op, dst: d, a, m });
        } else {
            if d != a {
                self.push(Op::MovF(d, a));
            }
            self.push(Op::FBinM { op, dst: d, m });
        }
        true
    }

    fn fbin(&mut self, i: usize) {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let d = Self::xreg(self.dst(i));
        let op = match ins.op {
            TOp::Fadd => FOp::Add,
            TOp::Fsub => FOp::Sub,
            TOp::Fmul => FOp::Mul,
            TOp::Fdiv => FOp::Div,
            TOp::Fmin => FOp::Min,
            TOp::Fmax => FOp::Max,
            _ => unreachable!(),
        };
        // P2-3c: `x * 2.0` is `x + x` (bit-exact for every double: both are the correctly rounded `2x`, a NaN operand comes out quieted
        // with its payload and sign, zeros and infinities keep their sign)
        if self.env.fpool != 0 && op == FOp::Mul {
            let two = |c: Loc, cx: &Self| matches!(c, Loc::Const(r) if cx.kbits_of(r) == 2.0f64.to_bits() || (mutants::active("mul2_any_const") && cx.kbits_of(r) == 4.0f64.to_bits()));
            let (x, k) = if two(ops[1], self) {
                (ops[0], true)
            } else if two(ops[0], self) {
                (ops[1], true)
            } else {
                (ops[0], false)
            };
            if k {
                if let Loc::X(a) = x {
                    if d != a && std::is_x86_feature_detected!("avx") {
                        self.push(Op::FBin3 {
                            op: FOp::Add,
                            dst: d,
                            a,
                            b: a,
                        });
                    } else {
                        self.load_x(d, x);
                        self.push(Op::FBin {
                            op: FOp::Add,
                            dst: d,
                            src: d,
                        });
                    }
                    return;
                }
            }
        }
        // `d = a op b`; when AVX is available and `d != a`, use 3-operand VEX to skip the `movaps d, a` copy.
        if let Loc::X(a) = ops[0] {
            if d != a && std::is_x86_feature_detected!("avx") {
                match ops[1] {
                    Loc::X(b) => {
                        self.push(Op::FBin3 { op, dst: d, a, b });
                        return;
                    }
                    Loc::Const(r) if self.loop_fconst(self.kbits_of(r)).is_some() => {
                        let xr = self.loop_fconst(self.kbits_of(r)).expect("checked above");
                        self.push(Op::FBin3 {
                            op,
                            dst: d,
                            a,
                            b: xr,
                        });
                        return;
                    }
                    Loc::Const(r)
                        if self.env.fpool != 0 && self.fpool_m(self.kbits_of(r)).is_some() =>
                    {
                        let m = self.fpool_m(self.kbits_of(r)).expect("interned above");
                        self.push(Op::FBin3M { op, dst: d, a, m });
                        return;
                    }
                    _ => {}
                }
            }
        }
        // `d = a op b`; `d` may equal a's register, and equals b's only when both are the same value
        self.load_x(d, ops[0]);
        match ops[1] {
            Loc::X(b) => self.push(Op::FBin { op, dst: d, src: b }),
            Loc::Const(r) if self.loop_fconst(self.kbits_of(r)).is_some() => {
                let xr = self.loop_fconst(self.kbits_of(r)).expect("checked above");
                self.push(Op::FBin {
                    op,
                    dst: d,
                    src: xr,
                });
            }
            Loc::Const(r) if self.env.fpool != 0 && self.fpool_m(self.kbits_of(r)).is_some() => {
                let b = self.kbits_of(r);
                let m = self.fpool_m(b).expect("interned above");
                self.push(Op::FBinM { op, dst: d, m });
            }
            Loc::Const(r) => {
                // the constant is staged in `args[0]` (no register needed)
                let b = self.kbits_of(r);
                self.push(Op::Mov(7, b));
                self.st(W::B8, area_m(exit_area::ARGS), Src::V(7));
                self.push(Op::FBinM {
                    op,
                    dst: d,
                    m: area_m(exit_area::ARGS),
                });
            }
            l => panic!("operand {l:?}"),
        }
    }

    fn icmp(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let cc = match ins.op {
            TOp::Eq => Cc::Eq,
            TOp::Ne => Cc::Ne,
            TOp::Lt => Cc::Lt,
            TOp::Le => Cc::Le,
            TOp::Gt => Cc::Gt,
            TOp::Ge => Cc::Ge,
            TOp::Ult => Cc::Ult,
            _ => Cc::Uge,
        };
        let x = self.guard_label(i)?;
        if let (Loc::Const(p), Loc::Const(q)) = (ops[0], ops[1]) {
            // decided at assembly time: a failing guard is an unconditional exit
            let (u, v) = (self.kbits_of(p), self.kbits_of(q));
            let holds = match ins.op {
                TOp::Eq => u == v,
                TOp::Ne => u != v,
                TOp::Lt => (u as i64) < (v as i64),
                TOp::Le => (u as i64) <= (v as i64),
                TOp::Gt => (u as i64) > (v as i64),
                TOp::Ge => (u as i64) >= (v as i64),
                TOp::Ult => u < v,
                _ => u >= v,
            };
            if !holds {
                self.push(Op::Jmp(x));
            }
            return Ok(());
        }
        // Section 93.1 (`peep` bit 0): a fused `BAND` of the flags: `test byte [t + flags], c` (`ops[0]` is the table)
        if TraceIr::is_ins(ins.a)
            && self.al.fused[usize::from(ins.a - REF_BIAS)]
            && self.ir.at(ins.a).op == TOp::Band
        {
            let Some(c) = self.ir.as_int(self.ir.at(ins.a).b) else {
                return incons("fused BAND with a non-constant mask");
            };
            let t = self.reg(ops[0], 7);
            // (the guard asserts `(flags & c) <cc> 0`: leave on the negation)
            self.push(Op::TstM {
                cc: neg_cc(cc),
                m: rm(t, table::FLAGS as i32),
                imm: c as u8,
                to: x,
            });
            return Ok(());
        }
        // Section 93.1 (`peep` bit 0): a fused `FLOAD` operand: compare the field in memory (`ops[0]` is the table)
        if TraceIr::is_ins(ins.a) && self.al.fused[usize::from(ins.a - REF_BIAS)] {
            let f = self.ir.at(ins.a);
            let (w, off) = match f.b {
                b if b == Field::Asize as Ref => (W::B4, table::ASIZE),
                b if b == Field::Flags as Ref => (W::B1, table::FLAGS),
                b if b == Field::Lsizenode as Ref => (W::B1, table::LSIZENODE),
                b => return incons(format!("fused FLOAD of field {b}")),
            };
            let Some(c) = self.ir.as_int(ins.b) else {
                return incons("fused FLOAD compared with a non-constant");
            };
            let t = self.reg(ops[0], 7);
            self.push(Op::BrM {
                cc: neg_cc(cc),
                w,
                m: rm(t, off as i32),
                imm: c as i32,
                to: x,
            });
            return Ok(());
        }
        let a = match ops[0] {
            Loc::G(a) => a,
            Loc::Const(_) => self.reg(ops[0], 7),
            l => panic!("operand {l:?}"),
        };
        let b = match (ops[1], a) {
            (Loc::Const(_), 7) => match self.src(ops[1], 7) {
                Src::Imm(v) => Src::Imm(v),
                Src::V(_) => return unsup("compare of two wide constants"),
            },
            (l, _) => self.src(l, 7),
        };
        // the guard asserts the relation: leave on its negation
        self.br(neg_cc(cc), a, b, x);
        Ok(())
    }

    /// Wave 12: trailing `FCMP` guard inverted directly to jump back to `loop_l` (exact NaN semantics
    /// via `Op::FBrX`, eliminating the trailing `jmp loop_l` when no backedge moves are needed).
    fn fcmp_tail(&mut self, i: usize, loop_l: L) -> Result<bool, AsmError> {
        if mutants::active("fcmp_negated") {
            return Ok(false);
        }
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let bits = aux_bits(ins.aux);
        let cc = match bits & 15 {
            2 => Cc::Lt,
            3 => Cc::Le,
            4 => Cc::Gt,
            5 => Cc::Ge,
            _ => return Ok(false),
        };
        if (bits >> 4) & 1 == 0 {
            return Ok(false);
        }
        if matches!((ops[0], ops[1]), (Loc::Const(_), Loc::Const(_))) {
            return Ok(false);
        }
        let free_x = match self.ffree_x {
            Some(f) => f,
            None => (0..16u8).rev().find(|&x| !self.al.uses_xmm(x)),
        };
        let mut regs = [0u8; 2];
        let mut used: Vec<X> = ops[..2]
            .iter()
            .filter_map(|l| if let Loc::X(n) = l { Some(*n) } else { None })
            .collect();
        let mut need_load: Vec<(X, u64)> = Vec::new();
        for k in 0..2 {
            match ops[k] {
                Loc::X(n) => regs[k] = n,
                Loc::Const(r) => {
                    let b = self.kbits_of(r);
                    if let Some(xr) = self.loop_fconst(b) {
                        regs[k] = xr;
                        used.push(xr);
                    } else if let Some(t) = free_x.filter(|t| !used.contains(t)) {
                        used.push(t);
                        need_load.push((t, b));
                        regs[k] = t;
                    } else {
                        return Ok(false);
                    }
                }
                _ => return Ok(false),
            }
        }
        let x = self.guard_label(i)?;
        for (t, b) in need_load {
            self.ldf_const(t, b);
        }
        self.push(Op::FBrX {
            cc,
            a: regs[0],
            b: regs[1],
            to: loop_l,
        });
        self.push(Op::Jmp(x));
        self.bind_loop_end(false);
        Ok(true)
    }

    fn fcmp(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let bits = aux_bits(ins.aux);
        let cc = match bits & 15 {
            0 => Cc::Eq,
            1 => Cc::Ne,
            2 => Cc::Lt,
            3 => Cc::Le,
            4 => Cc::Gt,
            5 => Cc::Ge,
            c => return unsup(format!("FCMP condition {c}")),
        };
        let expect = bits >> 4 & 1 != 0;
        let x = self.guard_label(i)?;
        if let (Loc::Const(p), Loc::Const(q)) = (ops[0], ops[1]) {
            let (u, v) = (
                f64::from_bits(self.kbits_of(p)),
                f64::from_bits(self.kbits_of(q)),
            );
            if super::fold::eval_fcmp(bits & 15, u, v) != expect {
                self.push(Op::Jmp(x));
            }
            return Ok(());
        }
        // constant operands go through a temporary X register: one the allocation never uses (no save, no store/load
        // pair on the dependency chain of the compared value: mandelbrot's `zr*zr + zi*zi < 4.0` lost a third of its
        // speed to the save of the live register the old code picked), else a register saved around the compare
        let free_x = match self.ffree_x {
            Some(f) => f,
            None => (0..16u8).rev().find(|&x| !self.al.uses_xmm(x)),
        };
        self.saved.clear();
        let mut regs = [0u8; 2];
        let mut used: Vec<X> = ops[..2]
            .iter()
            .filter_map(|l| if let Loc::X(n) = l { Some(*n) } else { None })
            .collect();
        for k in 0..2 {
            match ops[k] {
                Loc::X(n) => regs[k] = n,
                Loc::Const(r) => {
                    if let Some(xr) = self.loop_fconst(self.kbits_of(r)) {
                        regs[k] = xr;
                        used.push(xr);
                        continue;
                    }
                    let t = match free_x {
                        Some(t) if !used.contains(&t) => t,
                        _ => {
                            let t = (0..16u8)
                                .find(|v| !used.contains(v))
                                .expect("a free X register");
                            self.save(Loc::X(t));
                            t
                        }
                    };
                    used.push(t);
                    let b = self.kbits_of(r);
                    self.ldf_const(t, b);
                    regs[k] = t;
                }
                l => panic!("operand {l:?}"),
            }
        }
        let have_temp = !self.saved.is_empty();
        if expect {
            // `a cc b` must hold: on false leave. (Never a negated cc, TR11: the mutant does negate it.)
            if mutants::active("fcmp_negated") {
                self.push(Op::FBrX {
                    cc: neg_cc(cc),
                    a: regs[0],
                    b: regs[1],
                    to: x,
                });
                self.restore_all();
            } else if !have_temp && matches!(cc, Cc::Lt | Cc::Le | Cc::Gt | Cc::Ge) {
                self.push(Op::FBrNotX {
                    cc,
                    a: regs[0],
                    b: regs[1],
                    to: x,
                });
            } else {
                let ok = self.label();
                self.push(Op::FBrX {
                    cc,
                    a: regs[0],
                    b: regs[1],
                    to: ok,
                });
                self.restore_all();
                self.push(Op::Jmp(x));
                self.bind(ok);
                self.restore_all();
            }
        } else if have_temp {
            let (fail, done) = (self.label(), self.label());
            self.push(Op::FBrX {
                cc,
                a: regs[0],
                b: regs[1],
                to: fail,
            });
            self.restore_all();
            self.push(Op::Jmp(done));
            self.bind(fail);
            self.restore_all();
            self.push(Op::Jmp(x));
            self.bind(done);
        } else {
            self.push(Op::FBrX {
                cc,
                a: regs[0],
                b: regs[1],
                to: x,
            });
        }
        self.saved.clear();
        Ok(())
    }

    // ---- identity ------------------------------------------------------------------------------------------------------

    fn eqref(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let x = self.guard_label(i)?;
        let x_l = x;
        let proto = match self.ir.kval_opt(ins.b) {
            Some(KVal::Ptr(addr, PtrKind::Proto)) => Some(addr),
            _ => None,
        };
        if let (Some(addr), Loc::G(c)) = (proto, ops[0]) {
            if c != 7 && self.env.hk_key64 {
                // J1-1: one 64-bit compare against a register (`movabs v7, proto; cmp [closure + P], v7; jne exit`)
                let k = if mutants::active("eqref_proto64_hi") {
                    addr ^ (1 << 40)
                } else {
                    addr
                };
                self.push(Op::Mov(7, k));
                self.push(Op::BrMR {
                    cc: Cc::Ne,
                    m: rm(c, lclosure::PROTO as i32),
                    src: 7,
                    to: x,
                });
                return Ok(());
            }
            // the callee closure's proto: compare `closure.p` with the constant, 32 bits at a time (no register)
            for (half, off) in [(addr as u32, 0), ((addr >> 32) as u32, 4)] {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B4,
                    m: rm(c, lclosure::PROTO as i32 + off),
                    imm: half as i32,
                    to: x,
                });
            }
            return Ok(());
        }
        if proto.is_some() {
            return unsup("proto identity of a non-register closure");
        }
        // payload identity (builtin address, table, ...)
        let (a, b) = match (ops[0], ops[1]) {
            (Loc::G(a), Loc::G(b)) => (a, Src::V(b)),
            (Loc::G(a), Loc::Const(r)) => {
                let v = self.kbits_of(r);
                self.push(Op::Mov(7, v));
                (a, Src::V(7))
            }
            (Loc::Const(r), Loc::G(b)) => {
                let v = self.kbits_of(r);
                self.push(Op::Mov(7, v));
                (b, Src::V(7))
            }
            (Loc::Const(x), Loc::Const(y)) => {
                // decided at assembly time: a failing guard is an unconditional exit
                if self.kbits_of(x) != self.kbits_of(y) {
                    self.push(Op::Jmp(x_l));
                }
                return Ok(());
            }
            _ => return unsup("EQREF of unsupported operands"),
        };
        self.br(Cc::Ne, a, b, x);
        Ok(())
    }

    // ---- memory ----------------------------------------------------------------------------------------------------------

    /// `V7 = array base - 8 * index` for a register index (payload of element `u` is at `[V7 - 8]`).
    fn payload_base(&mut self, base: V, idx: V) {
        self.push(Op::MovR(7, idx));
        self.push(Op::ShlI(7, 3));
        self.push(Op::Neg(7));
        self.push(Op::Add(7, Src::V(base)));
    }

    /// B2 (`b2arr`): the scaled address of the payload of element `u` of the array at `base`: `[base + 8 * ~u]` (`~u = -u - 1`, and
    /// the payload of element `u` is at `base - 8 * (u + 1)`): two instructions (`mov V7, u; not V7`) instead of four and the access
    /// itself indexed. The index sits in `V7`.
    /// N1a (`ixfuse`): the constant `c` of the index `ADD x, #c` that is fused into the `AREF` `ar` (0 when the index is a plain value): the
    /// accesses of the address address element `x + c` as `x` and a displacement.
    fn ix_c(&self, ar: &Ins) -> i64 {
        if ar.op == TOp::Aref
            && TraceIr::is_ins(ar.b)
            && self.al.fused[usize::from(ar.b - REF_BIAS)]
        {
            self.ir.as_int(self.ir.at(ar.b).b).unwrap_or(0)
        } else {
            0
        }
    }

    /// N1a: the displacement of the tag byte of element `x + c` (`mutants`: `ixfuse_tag_disp0` drops `c`, `ixfuse_tag_disp_neg` flips its sign).
    fn ix_tag_off(&self, c: i64) -> i32 {
        let c = if mutants::active("ixfuse_tag_disp0") {
            0
        } else if mutants::active("ixfuse_tag_disp_neg") {
            -c
        } else {
            c
        };
        table::ARRAY_TAG_BASE as i32 + c as i32
    }

    /// N1a: [`Self::payload_scaled`] of element `x + c`: `~(x + c) == ~x - c`, so the displacement is `-8 * c` (`ixfuse_pay_disp_pos`: `+8 * c`).
    /// For `c == -1` (the 1-based `t[i]` of Lua, the common case) `~(x - 1) == -x`: `mov V7, x; neg V7` and no displacement. A
    /// `[base + 8 * idx + disp]` load with a nonzero displacement next to the tag compares (`cmp byte [..+disp], imm`) and the poll
    /// (`cmp byte [r15 + disp32], 0`) made the x86-64 front end the bottleneck of lib/str_eq: +31 % cycles at -8 % instructions
    /// (docs/JIT_TRACE.md section 56).
    fn payload_scaled_c(&mut self, base: V, idx: V, c: i64) -> Mi {
        if c == -1
            && !mutants::active("ixfuse_pay_disp_pos")
            && !mutants::active("b2arr_no_not")
            && !mutants::active("b2arr_off8")
        {
            self.push(Op::MovR(7, idx));
            self.push(Op::Neg(7));
            return Mi {
                base,
                idx: 7,
                scale: 8,
                off: 0,
            };
        }
        let mut m = self.payload_scaled(base, idx);
        m.off -= 8 * if mutants::active("ixfuse_pay_disp_pos") {
            -c as i32
        } else {
            c as i32
        };
        m
    }

    fn payload_scaled(&mut self, base: V, idx: V) -> Mi {
        self.push(Op::MovR(7, idx));
        if !mutants::active("b2arr_no_not") {
            self.push(Op::Not(7));
        }
        Mi {
            base,
            idx: 7,
            scale: 8,
            off: if mutants::active("b2arr_off8") { 8 } else { 0 },
        }
    }

    /// `st` of a value to an indexed payload address (the `store_value` of the scaled form; `Mi` has no scratch left, so a
    /// 64-bit constant is stored in two halves).
    fn store_value_mi(&mut self, m: Mi, r: Ref, loc: Loc) {
        let t = self.ir.ty_of(r);
        if matches!(t, Ty::Nil | Ty::False | Ty::True) {
            if !self.env.nopay {
                self.push(Op::StI {
                    w: W::B8,
                    m,
                    src: Src::Imm(0),
                });
            }
            return;
        }
        if self.env.nopay && mutants::active("nopay_all_types") {
            return;
        }
        match loc {
            Loc::G(n) => self.push(Op::StI {
                w: W::B8,
                m,
                src: Src::V(n),
            }),
            Loc::X(n) => self.push(Op::StFi { m, src: n }),
            Loc::Const(c) => {
                let b = self.kbits_of(c);
                match fits(b as i64) {
                    Some(i) => self.push(Op::StI {
                        w: W::B8,
                        m,
                        src: Src::Imm(i),
                    }),
                    None => {
                        self.push(Op::StI {
                            w: W::B4,
                            m,
                            src: Src::Imm(b as u32 as i32),
                        });
                        let m2 = Mi {
                            off: m.off + 4,
                            ..m
                        };
                        self.push(Op::StI {
                            w: W::B4,
                            m: m2,
                            src: Src::Imm((b >> 32) as u32 as i32),
                        });
                    }
                }
            }
            l => panic!("operand {l:?}"),
        }
    }

    fn aload(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let ar = self.ir.at(ins.a);
        if ar.op != TOp::Aref || !self.al.fused[usize::from(ins.a - REF_BIAS)] {
            return unsup("ALOAD of an unfused address");
        }
        let base = match ops[0] {
            Loc::G(b) => b,
            _ => return unsup("constant array base"),
        };
        let ixc = self.ix_c(ar);
        let check =
            aux_bits(ins.aux) & 1 != 0 && !(ins.t == Ty::Nil && mutants::active("aload_nil_skip"));
        // section 111A-L (`farr`): a float from a float array (the table's guard precedes): no tag check up front; the loaded value is tested
        // for NaN below and only a NaN (an empty slot, or a real NaN) compares the tag
        // section 154G (`ivreduce`): an address flagged `F_NOIDX` has no index operand: the payload is addressed through the negated index
        let noidx = ar.flags & super::ir::F_NOIDX != 0;
        let farr = check
            && aux_bits(ins.aux) & super::ir::ALOAD_FARR != 0
            && ins.t == Ty::Num
            && matches!(self.dst(i), Loc::X(_))
            && (matches!(ops[1], Loc::G(_) | Loc::Const(_))
                || (noidx && matches!(ops[2], Loc::G(_)) && self.env.b2_arr));
        if noidx && !farr {
            return incons("an `AREF` without an index operand is read by a load that is not a float-array load");
        }
        let check = check && !farr;
        if farr {
            let Loc::X(d) = self.dst(i) else {
                unreachable!()
            };
            let x = self.guard_label(i)?;
            let (cold, ok) = (self.label(), self.label());
            let mut neg_src: Option<V> = None;
            let (valm, tagm) = match ops[1] {
                Loc::None if noidx => {
                    let Loc::G(n) = ops[2] else {
                        return incons("a negated index operand that is not in a register");
                    };
                    let dd = if mutants::active("aidx_disp_ignored") {
                        0
                    } else {
                        aref_disp(ar.aux)
                    };
                    let valm = Mi {
                        base,
                        idx: n,
                        scale: 8,
                        off: 8 * dd,
                    };
                    self.push(Op::LdFi { dst: d, m: valm });
                    // (the index `u` of the cold path's tag byte is `-n`: `~(u + c) == n + d` with `c = -d - 1`)
                    neg_src = Some(n);
                    let c = if mutants::active("ivr_cold_c0") {
                        0
                    } else {
                        -i64::from(dd) - 1
                    };
                    (
                        valm,
                        Mi {
                            base,
                            idx: 7,
                            scale: 1,
                            off: self.ix_tag_off(c),
                        },
                    )
                }
                Loc::Const(r) => {
                    let (toff, poff) = const_index_offsets(self.kbits_of(r))?;
                    self.push(Op::LdF {
                        dst: d,
                        m: rm(base, poff),
                    });
                    // (a constant index: the check stays in line)
                    if !mutants::active("farr_nan_skip") {
                        if let Some(hi_off) = poff.checked_add(4) {
                            self.push(Op::BrM {
                                cc: Cc::Ne,
                                w: W::B4,
                                m: rm(base, hi_off),
                                imm: -1,
                                to: ok,
                            });
                        } else {
                            self.push(Op::FBrX {
                                cc: Cc::Ge,
                                a: d,
                                b: d,
                                to: ok,
                            });
                        }
                        self.push(Op::BrM {
                            cc: Cc::Ne,
                            w: W::B1,
                            m: rm(base, toff),
                            imm: i32::from(LUA_VNUMFLT as i8),
                            to: x,
                        });
                    }
                    self.bind(ok);
                    return Ok(());
                }
                Loc::G(u) => {
                    let pre = match (ops[2], ar.third()) {
                        (Loc::G(n), Some(_)) if self.env.b2_arr => Some(Mi {
                            base,
                            idx: n,
                            scale: 8,
                            off: 8 * aref_disp(ar.aux),
                        }),
                        _ => None,
                    };
                    let m = match pre {
                        Some(m) => m,
                        None => self.payload_scaled_c(base, u, ixc),
                    };
                    self.push(Op::LdFi { dst: d, m });
                    (
                        m,
                        Mi {
                            base,
                            idx: u,
                            scale: 1,
                            off: self.ix_tag_off(ixc),
                        },
                    )
                }
                l => panic!("operand {l:?}"),
            };
            // (MUTANT `farr_nan_skip`: a NaN payload is taken for a float: an empty slot reads as a number)
            if !mutants::active("farr_nan_skip") {
                // Wave 11A: nil/empty slots in a float array carry `FARR_NAN` (`u64::MAX`), so check the
                // high 32 bits with integer `cmp dword [m + 4], -1; je cold` instead of `ucomisd; jp`.
                // Real floats with high32 == 0xFFFF_FFFF take `cold`, pass the tag check, and return to
                // `ok` with the exact loaded bits already in `d`.
                if let Some(hi_off) = valm.off.checked_add(4) {
                    self.push(Op::BrMi {
                        cc: Cc::Eq,
                        w: W::B4,
                        m: Mi {
                            off: hi_off,
                            ..valm
                        },
                        imm: -1,
                        to: cold,
                    });
                } else {
                    self.push(Op::FNanX { a: d, to: cold });
                }
                self.farr_cold.push((cold, ok, x, tagm, neg_src));
            }
            self.bind(ok);
            return Ok(());
        }
        if check {
            let x = self.guard_label(i)?;
            // M1: a nil element (any nil variant: `tag & 0x0F == 0`, as the nil `HLOAD`)
            let nil = ins.t == Ty::Nil;
            let tag = match tag_of(ins.t) {
                Some(t) => t,
                None if nil => 0,
                None => return unsup(format!("ALOAD of type {:?}", ins.t)),
            };
            let anystr = ins.flags & F_ANYSTR != 0 || nil;
            let (tmask, twant) = if nil {
                (0x0F, 0)
            } else {
                (ANYSTR_MASK, i32::from(tag & ANYSTR_MASK as u8))
            };
            if anystr {
                // N5: any string variant: the tag byte with the variant bit masked
                match ops[1] {
                    Loc::Const(r) => {
                        let (toff, _) = const_index_offsets(self.kbits_of(r))?;
                        self.ld(7, W::B1, rm(base, toff));
                    }
                    Loc::G(u) if self.env.b2_arr => self.push(Op::LdI {
                        dst: 7,
                        w: W::B1,
                        m: Mi {
                            base,
                            idx: u,
                            scale: 1,
                            off: self.ix_tag_off(ixc),
                        },
                    }),
                    Loc::G(u) => {
                        self.push(Op::MovR(7, u));
                        self.push(Op::Add(7, Src::V(base)));
                        self.ld(7, W::B1, rm(7, self.ix_tag_off(ixc)));
                    }
                    l => panic!("operand {l:?}"),
                }
                self.push(Op::And(7, Src::Imm(tmask)));
                self.br(Cc::Ne, 7, Src::Imm(twant), x);
            } else {
                match ops[1] {
                    Loc::Const(r) => {
                        let (toff, _) = const_index_offsets(self.kbits_of(r))?;
                        self.push(Op::BrM {
                            cc: Cc::Ne,
                            w: W::B1,
                            m: rm(base, toff),
                            imm: i32::from(tag as i8),
                            to: x,
                        });
                    }
                    Loc::G(u) => self.push(Op::BrMi {
                        cc: Cc::Ne,
                        w: W::B1,
                        m: Mi {
                            base,
                            idx: u,
                            scale: 1,
                            off: self.ix_tag_off(ixc),
                        },
                        imm: i32::from(tag as i8),
                        to: x,
                    }),
                    l => panic!("operand {l:?}"),
                }
            }
        }
        if let (true, Loc::G(u)) = (self.env.b2_arr, ops[1]) {
            // B2: scaled form
            // BUNDLE-L A (`aidx`): the address carries the complemented index as a value: `[base + 8 * n + 8 * d]`, no `mov; not`
            let pre = match (ops[2], ar.third()) {
                (Loc::G(n), Some(_)) => {
                    let d = if mutants::active("aidx_disp_ignored") {
                        0
                    } else {
                        aref_disp(ar.aux)
                    };
                    Some(Mi {
                        base,
                        idx: n,
                        scale: 8,
                        off: 8 * d + if mutants::active("aidx_off8") { 8 } else { 0 },
                    })
                }
                _ => None,
            };
            match self.dst(i) {
                Loc::G(d) => {
                    if matches!(ins.t, Ty::Nil | Ty::False | Ty::True) {
                        self.push(Op::Mov(d, 0));
                    } else {
                        let m = pre.unwrap_or_else(|| self.payload_scaled_c(base, u, ixc));
                        self.push(Op::LdI {
                            dst: d,
                            w: W::B8,
                            m,
                        });
                    }
                }
                Loc::X(d) => {
                    let m = pre.unwrap_or_else(|| self.payload_scaled_c(base, u, ixc));
                    self.push(Op::LdFi { dst: d, m });
                }
                _ => {}
            }
            return Ok(());
        }
        let m = match ops[1] {
            Loc::Const(r) => rm(base, const_index_offsets(self.kbits_of(r))?.1),
            Loc::G(u) => {
                self.payload_base(base, u);
                rm(7, -8 - 8 * ixc as i32)
            }
            l => panic!("operand {l:?}"),
        };
        match self.dst(i) {
            Loc::G(d) => {
                if matches!(ins.t, Ty::Nil | Ty::False | Ty::True) {
                    self.push(Op::Mov(d, 0));
                } else {
                    self.ld(d, W::B8, m);
                }
            }
            Loc::X(d) => self.push(Op::LdF { dst: d, m }),
            _ => {}
        }
        Ok(())
    }

    fn astore(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let ar = self.ir.at(ins.a);
        if ar.op != TOp::Aref || !self.al.fused[usize::from(ins.a - REF_BIAS)] {
            return unsup("ASTORE to an unfused address");
        }
        let base = match ops[0] {
            Loc::G(b) => b,
            _ => return unsup("constant array base"),
        };
        let t = self.ir.ty_of(ins.b);
        let tag = match tag_of(t) {
            Some(g) => g,
            None => return unsup(format!("ASTORE of type {t:?}")),
        };
        let ixc = self.ix_c(ar);
        // section 111A-L (`farr`): a nil keeps the float-array invariant of its table: the payload is a NaN (all ones)
        if t == Ty::Nil && rn_core::table::farr_on() && !mutants::active("farr_nil_payload_skip") {
            match ops[1] {
                Loc::Const(r) => {
                    let (toff, poff) = const_index_offsets(self.kbits_of(r))?;
                    self.st(W::B1, rm(base, toff), Src::Imm(i32::from(tag)));
                    self.st(W::B8, rm(base, poff), Src::Imm(-1));
                }
                Loc::G(u) => {
                    self.push(Op::StI {
                        w: W::B1,
                        m: Mi {
                            base,
                            idx: u,
                            scale: 1,
                            off: self.ix_tag_off(ixc),
                        },
                        src: Src::Imm(i32::from(tag)),
                    });
                    let m = self.payload_scaled_c(base, u, ixc);
                    self.push(Op::StI {
                        w: W::B8,
                        m,
                        src: Src::Imm(-1),
                    });
                }
                l => panic!("operand {l:?}"),
            }
            return Ok(());
        }
        let known = self.env.b2_tag
            && self
                .ktag
                .iter()
                .any(|&(r, k)| k == tag && aref_same(self.ir, r, ins.a));
        if !known {
            match ops[1] {
                Loc::Const(r) => {
                    let (toff, _) = const_index_offsets(self.kbits_of(r))?;
                    self.st(W::B1, rm(base, toff), Src::Imm(i32::from(tag)));
                }
                Loc::G(u) => self.push(Op::StI {
                    w: W::B1,
                    m: Mi {
                        base,
                        idx: u,
                        scale: 1,
                        off: self.ix_tag_off(ixc),
                    },
                    src: Src::Imm(i32::from(tag)),
                }),
                l => panic!("operand {l:?}"),
            }
        }
        if let (true, Loc::G(u)) = (self.env.b2_arr, ops[1]) {
            // nil / false / true under `nopay` write the tag byte only: no payload address is needed (the `mov V7; not V7`
            // pair of `payload_scaled` would be dead).
            if self.env.nopay && matches!(t, Ty::Nil | Ty::False | Ty::True) {
                return Ok(());
            }
            let m = match ar.third().and_then(|nr| self.live_neg_gpr(i, nr)) {
                Some(n) => {
                    let d = if mutants::active("aidx_disp_ignored") {
                        0
                    } else {
                        aref_disp(ar.aux)
                    };
                    Mi {
                        base,
                        idx: n,
                        scale: 8,
                        off: 8 * d + if mutants::active("aidx_off8") { 8 } else { 0 },
                    }
                }
                None => self.payload_scaled_c(base, u, ixc),
            };
            self.store_value_mi(m, ins.b, ops[2]);
            return Ok(());
        }
        let m = match ops[1] {
            Loc::Const(r) => rm(base, const_index_offsets(self.kbits_of(r))?.1),
            Loc::G(u) => {
                self.payload_base(base, u);
                rm(7, -8 - 8 * ixc as i32)
            }
            l => panic!("operand {l:?}"),
        };
        self.store_value(m, ins.b, ops[2]);
        Ok(())
    }

    /// Returns `Some(n)` if the complemented-index ref `nr` is guaranteed to still reside in GPR `n`
    /// at instruction `at` (same block as its definition, never overwritten by a dst, reload, op clobber,
    /// unsaved helper call, or back-edge move).
    fn live_neg_gpr(&self, at: usize, nr: Ref) -> Option<V> {
        if !TraceIr::is_ins(nr) {
            return None;
        }
        let def = usize::from(nr - REF_BIAS);
        if def >= at || def >= self.al.ins.len() || at >= self.al.ins.len() {
            return None;
        }
        let Loc::G(n) = self.al.ins[def].dst else {
            return None;
        };
        if let Some(lp) = self.ir.ins.iter().position(|x| x.op == TOp::Loop) {
            let def_in = def >= lp;
            let at_in = at > lp;
            if def_in != at_in {
                return None;
            }
            if at_in && at >= self.al.backedge_after {
                return None;
            }
        }
        let target = Loc::G(n);
        if self.al.post(def).iter().any(|r| r.reg == target) {
            return None;
        }
        for k in (def + 1)..=at {
            if self.al.pre(k).iter().any(|r| r.reg == target) {
                return None;
            }
            if k < at {
                if self.al.ins[k].dst == target {
                    return None;
                }
                if self.al.post(k).iter().any(|r| r.reg == target) {
                    return None;
                }
                if super::ra::op_clobbers(&self.ir.ins[k], self.ir).gpr & (1 << n) != 0 {
                    return None;
                }
                if let Some(cs) = self.al.calls.iter().find(|c| c.at == k) {
                    if cs.live.gpr & (1 << n) == 0 {
                        return None;
                    }
                }
            }
        }
        Some(n)
    }

    // ---- hash part (F1) -----------------------------------------------------------------------------------------------

    /// B4-3: the exact value tag of the `HLOAD` directly behind the `HREFK` at `i` when its type guard can be folded into the key-tag
    /// compare: the `HLOAD` reads that node's value (not the pseudo key node of `TNEXT`) and checks an exact tag (not nil / any-string).
    /// The second result is true when the two guards leave through different snapshots (J1-1: since `typesides` the type guard has its
    /// own snapshot): the pair is fused only when both snapshots describe the same state at the `HREFK` (same pc / frames / budget
    /// refund / landing / top / map and the same restore locations, nothing between the two instructions moves a value), and a failed
    /// compare then goes through a cold disambiguator that picks the exit of the failing guard.
    fn hk_fuse_tag(&self, i: usize) -> Option<(u8, bool)> {
        if !self.env.hk_fuse || i + 1 >= self.ir.ins.len() {
            return None;
        }
        let (h, l) = (&self.ir.ins[i], &self.ir.ins[i + 1]);
        if l.op != TOp::Hload
            || l.a != REF_BIAS + i as Ref
            || aux_bits(l.aux) != 1
            || l.flags & F_ANYSTR != 0
        {
            return None;
        }
        // S4: a covered `HREFK` has no key compare to fuse the value tag with: the `HLOAD` checks its own tag
        if self.hk_covered(i) {
            return None;
        }
        if matches!(l.t, Ty::Nil) {
            return None;
        }
        let (sh, sl) = (aux_snap(h.aux), aux_snap(l.aux));
        let split = sh != sl;
        if split {
            if mutants::active("hkfuse_split_never")
                || (!mutants::active("hkfuse_state_skip")
                    && !self.hk_same_state(i, sh as usize, sl as usize))
            {
                return None;
            }
        }
        tag_of(l.t).map(|t| (t, split))
    }

    /// S4: is the `HREFK` at `i` covered by a shape guard, and is this assembly one that honours it (the B2 form: the non-B2 form compares the key)?
    fn hk_covered(&self, i: usize) -> bool {
        self.env.b2_hk
            && self.ir.ins[i].op == TOp::Hrefk
            && aux_bits(self.ir.ins[i].aux) & HREFK_COVERED != 0
            && (!self.shape_dropped.contains(&self.ir.ins[i].a)
                || mutants::active("shape_drop_keeps_cover"))
    }

    /// `HSHAPE node, #id` (S4): the layout-id slot of the node vector (the word at `node - 16`) equals `id`: `cmp qword [node - 16], id; jne cold`. The cold path (out
    /// of line, registers as at the compare) leaves through the handler (`exit::EXIT_SHAPE`: it fills a zero id, counts the miss towards the demotion of the
    /// family, does not count the exit towards hotness). The recorder guarded `lsizenode >= 3` (the slot exists) before the node vector was loaded.
    fn hshape(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        if self.shape_dropped.contains(&ins.a) {
            // (`shapemin`: the guard covers too few keys to pay for itself and for the exits of a polymorphic site; its `HREFK`s compare their keys)
            return Ok(());
        }
        let ops = self.ops(i);
        let Loc::Const(kr) = ops[1] else {
            return unsup("HSHAPE with an id that is not a constant");
        };
        let id = match fits(self.kbits_of(kr) as i64) {
            Some(v) if v > 0 => v,
            _ => return unsup("HSHAPE id outside 1..2^31"),
        };
        if !matches!(ops[0], Loc::G(_)) {
            return unsup("HSHAPE of a node vector that is not in a register");
        }
        let ls = aux_bits(ins.aux) as u8;
        // (the ordinary exit label: the `+exitstorm` check of the guard is emitted here, and the stub exists for the storm's jump)
        let x = self.guard_label(i)?;
        let n = self.reg(ops[0], 7);
        let stub = self.shape_stub_label(aux_snap(ins.aux))?;
        let cold = self.label();
        let back = self.label();
        // the keys of the covered `HREFK`s (those of the same node vector reference): what the cold path re-checks when the layout is not the recorded one
        let mut keys = Vec::new();
        for j in 0..self.ir.ins.len() {
            let h = self.ir.ins[j];
            if h.op == TOp::Hrefk && h.a == ins.a && self.hk_covered(j) {
                let hops = self.ops(j);
                let Loc::Const(kr) = hops[1] else {
                    return unsup("HREFK with a key that is not a constant");
                };
                let idx = i64::from(hrefk_idx(aux_bits(h.aux)));
                let Some(off) = fits(idx * node::SIZE as i64) else {
                    return unsup("HREFK slot index");
                };
                let k = (off, self.kbits_of(kr));
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
        self.shape_cold.push(ShapeCold {
            label: cold,
            node: n,
            stub,
            lsizenode: ls,
            exit: x,
            back,
            keys,
        });
        self.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B8,
            m: rm(n, -(node::LAYOUT_ID_BYTES as i32)),
            imm: id,
            to: cold,
        });
        self.bind(back);
        Ok(())
    }

    /// J1-1: the exit of the `HLOAD` guard at `i + 1` may be taken at the `HREFK` at `i` (see [`Cx::hk_fuse_tag`]).
    fn hk_same_state(&self, i: usize, sh: usize, sl: usize) -> bool {
        if sh >= self.ir.snaps.len()
            || sl >= self.ir.snaps.len()
            || self.snap_locs_of(sh).is_none()
            || self.snap_locs_of(sl).is_none()
        {
            return false;
        }
        // the guards must be of the same kind of entry (`stub_label` / `disp_label`), and nothing may run between them
        if self.entry_kind(i) != self.entry_kind(i + 1) {
            return false;
        }
        if self.ia(i).has_post() || self.ia(i + 1).has_pre() {
            return false;
        }
        let (a, b) = (&self.ir.snaps[sh], &self.ir.snaps[sl]);
        if !(a.pc == b.pc
            && a.frame == b.frame
            && a.nframes == b.nframes
            && a.refund == b.refund
            && a.land == b.land
            && a.top == b.top)
        {
            return false;
        }
        let win = |s: &super::ir::Snap| {
            &self.ir.snapmap[s.map.0 as usize..s.map.0 as usize + usize::from(s.map.1)]
        };
        win(a) == win(b) && self.snap_locs_of(sh) == self.snap_locs_of(sl)
    }

    /// H1: the base register and the displacement of the node an `HLOAD` / `HSTORE` at `i` accesses: `(node, idx * 24)` when its address is a
    /// fused `HREFK` (`ra::RaOpts::hkaddr`), else the address register and 0. `ops[0]` is the node register in both layouts.
    fn hk_base(&self, i: usize, ops: &[Loc; 3]) -> Result<(V, i32, bool), AsmError> {
        let Loc::G(base) = ops[0] else {
            return unsup("HLOAD / HSTORE of a constant address");
        };
        let a = self.ir.ins[i].a;
        if !TraceIr::is_ins(a) || !self.al.fused[usize::from(a - REF_BIAS)] {
            return Ok((base, 0, false));
        }
        let h = self.ir.at(a);
        if h.op != TOp::Hrefk {
            return incons("a fused address of an HLOAD / HSTORE is not an HREFK");
        }
        let idx = i64::from(hrefk_idx(aux_bits(h.aux)));
        let Some(mut off) = fits(idx * node::SIZE as i64) else {
            return unsup("HREFK slot index");
        };
        if mutants::active("hrefk_fold_wrong_disp") {
            off += 8;
        }
        Ok((base, off, true))
    }

    /// `HREFK node, key, idx`: `dst = node + idx * 24` after checking that this node holds the short-string key (tag
    /// and address). Everything goes through `V7`: the destination register may hold a value the exit restores, and
    /// it is written only after the guard has passed.
    fn hrefk(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let idx = i64::from(hrefk_idx(aux_bits(ins.aux)));
        let off = match fits(idx * node::SIZE as i64) {
            Some(o) => o,
            None => return unsup("HREFK slot index"),
        };
        let Loc::Const(kr) = ops[1] else {
            return unsup("HREFK with a key that is not a constant");
        };
        let key = self.kbits_of(kr);
        let x = self.guard_label(i)?;
        let n = self.reg(ops[0], 7);
        if self.env.b2_hk {
            // B2: the three checks read the node through displacements; the result is one `lea` (nothing when it is the node
            // itself)
            let at = |o: usize| rm(n, off + o as i32);
            // S4: a dominating `HSHAPE` proved the key at this node: no key tag, no key compare
            let covered = self.hk_covered(i);
            // the failure block of a fused pair with two exits: its `HLOAD` exit is asked for after the key compare
            let mut split_cold = None;
            if let Some((tag, split)) = self.hk_fuse_tag(i) {
                // B4-3: key tag (byte +9) and the value tag of the `HLOAD` that follows (byte +8) in one 16-bit compare
                let want = if mutants::active("hkfuse_tag_skip") {
                    0
                } else {
                    u16::from(tag)
                };
                let to = if split {
                    // J1-1: the two guards have their own exits: a failed compare picks the exit of the guard that failed
                    let cold = self.label();
                    split_cold = Some(cold);
                    cold
                } else {
                    x
                };
                self.push(Op::BrM16 {
                    cc: Cc::Ne,
                    m: at(node::VAL_TT),
                    imm: want | (u16::from(ctb(LUA_VSHRSTR)) << 8),
                    to,
                });
                self.hk_fused = Some(i + 1);
                self.hk_fused_n += 1;
            } else if !covered {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: at(node::KEY_TT),
                    imm: i32::from(ctb(LUA_VSHRSTR) as i8),
                    to: x,
                });
            }
            if !covered && !mutants::active("hrefk_key_skip") {
                if n != 7 && self.env.hk_key64 {
                    // H3-F: the 64-bit key address in one compare against a register (`movabs v7, key; cmp [node + KEY], v7; jne`:
                    // two micro-ops, the two 32-bit memory-immediate compares were four)
                    let k = if mutants::active("hrefk_key64_hi") {
                        key ^ (1 << 40)
                    } else {
                        key
                    };
                    self.push(Op::Mov(7, k));
                    self.push(Op::BrMR {
                        cc: Cc::Ne,
                        m: at(node::KEY),
                        src: 7,
                        to: x,
                    });
                } else {
                    for (half, o) in [(key as u32, 0), ((key >> 32) as u32, 4)] {
                        self.push(Op::BrM {
                            cc: Cc::Ne,
                            w: W::B4,
                            m: at(node::KEY + o as usize),
                            imm: half as i32,
                            to: x,
                        });
                    }
                }
            }
            // H1: fused into its `HLOAD` / `HSTORE` users: they address the slot through the node register
            if !self.al.fused[i] {
                let d = self.g(self.dst(i));
                if off != 0 {
                    self.push(Op::Lea(
                        d,
                        rm(
                            n,
                            if mutants::active("b2hk_lea_off") {
                                0
                            } else {
                                off
                            },
                        ),
                    ));
                } else if d != n {
                    self.push(Op::MovR(d, n));
                }
            }
            if let Some(cold) = split_cold {
                // `guard_label` puts the `+exitstorm` check of the `HLOAD` here: in front of the key compare it would leave through the `HLOAD`'s
                // exit with the key unchecked, and a side trace of that exit takes the check as done. Last, because the check uses `V7` (`n`).
                let hload_exit = self.guard_label(i + 1)?;
                self.hk_cold.push(HkCold {
                    label: cold,
                    m: at(node::KEY_TT),
                    hrefk_exit: x,
                    hload_exit,
                });
                self.hk_split_n += 1;
            }
            return Ok(());
        }
        if n != 7 {
            self.push(Op::MovR(7, n));
        }
        if off != 0 {
            self.push(Op::Add(7, Src::Imm(off)));
        }
        self.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: rm(7, node::KEY_TT as i32),
            imm: i32::from(ctb(LUA_VSHRSTR) as i8),
            to: x,
        });
        if !mutants::active("hrefk_key_skip") {
            for (half, o) in [(key as u32, 0), ((key >> 32) as u32, 4)] {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B4,
                    m: rm(7, node::KEY as i32 + o),
                    imm: half as i32,
                    to: x,
                });
            }
        }
        let d = self.g(self.dst(i));
        self.push(Op::MovR(d, 7));
        Ok(())
    }

    /// `HREFV node, key` (N6): `dst` = the node that holds the dynamic short-string key `key` (the address of a live short string)
    /// in the node vector `node`, or an exit when the chain does not hold it. `bits` = the node count's log (the recorder's
    /// `lsizenode` guard precedes this op, so the mask is an immediate). The walk is `luaH_getshortstr`: main position `hash &
    /// mask` (`hash` = the 32-bit header field of the string), then `next` links (signed, in nodes) until the key tag is `SHRSTR`
    /// and the key address equals `key`, or the link is 0 (exit). `V7` is the node cursor; one more scratch register (two when
    /// the key is a constant) is saved in an extension slot and restored on both paths. The destination is written last.
    fn hrefv(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let ibits = aux_bits(ins.aux);
        // H1: bit 8 = integer key (`HREFI` form: main position `key % ((size - 1) | 1)`, key tag `LUA_VNUMINT`)
        let int_key = ibits & super::ir::HREF_INT != 0;
        // T5: bit 12 = object key (pointer hash: `(address as u32) % ((size - 1) | 1)`, key tag = the tag of the key operand's type)
        let obj_key = ibits & super::ir::HREF_OBJ != 0;
        let obj_tag = if obj_key {
            match tag_of(self.ir.ty_of(ins.b)) {
                Some(t) if t != 0 && !int_key => t,
                _ => return unsup("HREFV object key of this type"),
            }
        } else {
            0
        };
        let int_key = int_key || obj_key;
        // DYNMASK: `HREF_DYN` = operand `a` is the table; node count and node vector are read when the instruction runs. `HREF_NIL` = no exit: a
        // walk that finds nothing yields the static nil node (loads only)
        let dynm = ibits & super::ir::HREF_DYN != 0;
        let nilm = dynm && ibits & super::ir::HREF_NIL != 0;
        if dynm && int_key {
            return unsup("HREFV dynamic-mask integer key");
        }
        let lsize = if dynm { 0 } else { ibits & 0xFF };
        if lsize > 30 {
            return unsup("HREFV node count");
        }
        let mask = (1i64 << lsize) - 1;
        let Loc::G(n) = ops[0] else {
            return unsup("HREFV of a constant node vector");
        };
        let x = if nilm {
            None
        } else {
            Some(self.guard_label(i)?)
        };
        // BUNDLE-L D1b: `HREF_ABS` = the absence proof of a dynamic key: the walk exits when it FINDS the key and falls through (no result)
        // when the chain ends without it
        let abs = ibits & super::ir::HREF_ABS != 0;
        let d_opt = match self.dst(i) {
            Loc::G(d) => Some(d),
            _ if abs => None,
            l => panic!("destination {l:?} is not a general register"),
        };
        // Wave 32: 1-node hash table (`!dynm && lsize == 0`): `node::NEXT` is always 0.
        // Test the single node directly with no scratch spill, no `saved`/`restore_all`, and no chain loop.
        if !dynm && lsize == 0 && !nilm && !mutants::any_active() {
            if let Loc::G(k) = ops[1] {
                let key_tt = if obj_key {
                    i32::from(obj_tag as i8)
                } else if int_key {
                    i32::from(LUA_VNUMINT as i8)
                } else {
                    i32::from(ctb(LUA_VSHRSTR) as i8)
                };
                let miss = x.expect("an exit label");
                if abs {
                    let ldone = self.label();
                    self.push(Op::BrM {
                        cc: Cc::Ne,
                        w: W::B1,
                        m: rm(n, node::KEY_TT as i32),
                        imm: key_tt,
                        to: ldone,
                    });
                    self.ld(7, W::B8, rm(n, node::KEY as i32));
                    self.br(Cc::Eq, 7, Src::V(k), miss);
                    self.bind(ldone);
                } else {
                    let d = d_opt.expect("a destination register");
                    self.push(Op::BrM {
                        cc: Cc::Ne,
                        w: W::B1,
                        m: rm(n, node::KEY_TT as i32),
                        imm: key_tt,
                        to: miss,
                    });
                    self.ld(7, W::B8, rm(n, node::KEY as i32));
                    self.br(Cc::Ne, 7, Src::V(k), miss);
                    if d != n {
                        self.push(Op::MovR(d, n));
                    }
                }
                return Ok(());
            }
        }
        let mut used: Vec<V> = vec![n];
        used.extend(d_opt);
        if let Loc::G(k) = ops[1] {
            used.push(k);
        }
        let mut pick = |cx: &mut Self| -> V {
            let v = (0..=6u8)
                .find(|v| !used.contains(v) && Some(*v) != cx.env.budget_reg)
                .expect("a free scratch register");
            used.push(v);
            v
        };
        let t1 = pick(self);
        let t2 = if let Loc::Const(_) = ops[1] {
            Some(pick(self))
        } else {
            None
        };
        let t3 = if int_key && lsize >= 2 {
            Some(pick(self))
        } else {
            None
        };
        // (T5: the 32-bit key of the pointer hash)
        let t4 = if obj_key && lsize >= 2 {
            Some(pick(self))
        } else {
            None
        };
        self.saved.clear();
        self.save(Loc::G(t1));
        if let Some(t) = t2 {
            self.save(Loc::G(t));
        }
        if let Some(t) = t3 {
            self.save(Loc::G(t));
        }
        if let Some(t) = t4 {
            self.save(Loc::G(t));
        }
        let k = match (ops[1], t2) {
            (Loc::G(k), _) => k,
            (Loc::Const(r), Some(t)) => {
                let b = self.kbits_of(r);
                self.push(Op::Mov(t, b));
                t
            }
            _ => unreachable!(),
        };
        let (lloop, lnext, lmiss, lfound) =
            (self.label(), self.label(), self.label(), self.label());
        if int_key {
            // `hashint`: node `key % ((sizenode - 1) | 1)` (unsigned); 1 node or 2 nodes: index 0
            let c = ((1u64 << lsize) - 1) | 1;
            let c = if mutants::active("hrefi_mod_size") {
                1u64 << lsize
            } else {
                c
            };
            if let Some(td) = t3 {
                // T5: the object hash takes the low 32 bits of the address (`hashmod(t, addr as u32)`)
                let kk = if let Some(tk) = t4 {
                    self.push(Op::MovR(tk, k));
                    if !mutants::active("hrefo_hash_64") {
                        self.push(Op::Shl(tk, 32));
                        self.push(Op::ShrI(tk, 32));
                    }
                    tk
                } else {
                    k
                };
                self.push(Op::Mov(td, c));
                // (the emulator poisons `rax` / `rdx` after a division: the remainder is `key - quotient * modulus`)
                self.push(Op::UDiv {
                    dst: t1,
                    a: kk,
                    b: td,
                });
                self.push(Op::Mul(t1, Src::V(td)));
                self.push(Op::MovR(7, kk));
                self.push(Op::Sub(7, Src::V(t1)));
                self.push(Op::Mul(7, Src::Imm(node::SIZE as i32)));
                self.push(Op::Add(7, Src::V(n)));
            } else {
                self.push(Op::MovR(7, n));
            }
        } else if dynm {
            // hash-D: a key whose PUC hash was never computed is not in any table
            // n = the table: V7 = (hash & DYN_MASKS[lsizenode]) * sizeof(Node) + [n + NODE]
            self.ld(t1, W::B1, rm(n, table::LSIZENODE as i32));
            self.push(Op::Mov(7, super::ir::DYN_MASKS.as_ptr() as u64));
            self.push(Op::LdI {
                dst: 7,
                w: W::B4,
                m: crate::ir::Mi {
                    base: 7,
                    idx: t1,
                    scale: 4,
                    off: 0,
                },
            });
            self.ld(
                t1,
                W::B4,
                rm(k, rn_core::jit_layout::string::SHORT_HASH as i32),
            );
            if mutants::active("dynmask_mask_off_by_one") {
                self.push(Op::And(7, Src::Imm(-2))); // MUTANT: bit 0 of the mask dropped
            }
            self.push(Op::And(7, Src::V(t1)));
            self.push(Op::Mul(7, Src::Imm(node::SIZE as i32)));
            self.ld(t1, W::B8, rm(n, table::NODE as i32));
            self.push(Op::Add(7, Src::V(t1)));
        } else {
            self.ld(
                7,
                W::B4,
                rm(k, rn_core::jit_layout::string::SHORT_HASH as i32),
            );
            let m = if mutants::active("hrefv_mask_off_by_one") {
                mask >> 1
            } else {
                mask
            };
            self.push(Op::And(7, Src::Imm(m as i32)));
            self.push(Op::Mul(7, Src::Imm(node::SIZE as i32)));
            self.push(Op::Add(7, Src::V(n)));
        }
        self.bind(lloop);
        self.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: rm(7, node::KEY_TT as i32),
            imm: if obj_key {
                i32::from(obj_tag as i8)
            } else if int_key {
                i32::from(LUA_VNUMINT as i8)
            } else {
                i32::from(ctb(LUA_VSHRSTR) as i8)
            },
            to: lnext,
        });
        self.ld(t1, W::B8, rm(7, node::KEY as i32));
        self.br(Cc::Eq, t1, Src::V(k), lfound);
        self.bind(lnext);
        self.ld(t1, W::B4, rm(7, node::NEXT as i32));
        self.br(Cc::Eq, t1, Src::Imm(0), lmiss);
        if mutants::active("hrefv_chain_stops_early") {
            // MUTANT: the walk gives up after the main position
            self.push(Op::Jmp(lmiss));
        }
        self.push(Op::Shl(t1, 32));
        self.push(Op::SarI(t1, 32));
        self.push(Op::Mul(t1, Src::Imm(node::SIZE as i32)));
        self.push(Op::Add(7, Src::V(t1)));
        self.push(Op::Jmp(lloop));
        if abs {
            let ldone = self.label();
            self.bind(lfound);
            if !mutants::active("habs_found_ignored") {
                self.restore_all();
                self.push(Op::Jmp(x.expect("an exit label")));
            } else {
                self.restore_all();
                self.push(Op::Jmp(ldone));
            }
            self.bind(lmiss);
            self.restore_all();
            self.bind(ldone);
            self.saved.clear();
            return Ok(());
        }
        let d = d_opt.expect("a destination register");
        if nilm {
            // DYNMASK: a miss yields the static nil node
            let lend = self.label();
            self.bind(lmiss);
            self.restore_all();
            self.push(Op::Mov(d, super::ir::NIL_NODE.as_ptr() as u64));
            self.push(Op::Jmp(lend));
            self.bind(lfound);
            self.push(Op::MovR(d, 7));
            self.restore_all();
            self.bind(lend);
            self.saved.clear();
            return Ok(());
        }
        self.bind(lmiss);
        self.restore_all();
        self.push(Op::Jmp(x.expect("an exit label")));
        self.bind(lfound);
        self.push(Op::MovR(d, 7));
        self.restore_all();
        self.saved.clear();
        Ok(())
    }

    /// `HMISS node, key, idx|delta<<8` (P-A): node `idx` does not hold the key (an exit when its key tag is `SHRSTR` and its
    /// address the constant) and its chain offset equals `delta` (else exit). Addresses the node vector register directly; no
    /// scratch register but `V7`-free, no result.
    fn hmiss(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let (idx, delta) = hmiss_unpack(aux_bits(ins.aux));
        let off = match fits(idx as i64 * node::SIZE as i64) {
            Some(o) => o,
            None => return unsup("HMISS slot index"),
        };
        let Loc::G(n) = ops[0] else {
            return unsup("HMISS of a constant node vector");
        };
        let Loc::Const(kr) = ops[1] else {
            return unsup("HMISS with a key that is not a constant");
        };
        let key = self.kbits_of(kr);
        let x = self.guard_label(i)?;
        if !mutants::active("hmiss_next_skip") {
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B4,
                m: rm(n, off + node::NEXT as i32),
                imm: delta,
                to: x,
            });
        }
        let ok = self.label();
        // Section 93.1 (`peep` bit 3): with the 64-bit key compare, no key-tag test: a node whose key has the same bits under another tag fails the
        // guard (an exit, never a wrong answer); a short string's bits are its address, which no other key value can have while the string lives
        let notag = self.env.peep & 8 != 0 && n != 7 && self.env.hk_key64;
        if !notag {
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: rm(n, off + node::KEY_TT as i32),
                imm: i32::from(ctb(LUA_VSHRSTR) as i8),
                to: ok,
            });
        }
        if !mutants::active("hmiss_key_skip") && n != 7 && self.env.hk_key64 {
            // J1-1: the 64-bit key address in one compare against a register (`movabs v7, key; cmp [node + KEY], v7; je exit`)
            let k = if mutants::active("hmiss_key64_hi") {
                key ^ (1 << 40)
            } else {
                key
            };
            self.push(Op::Mov(7, k));
            self.push(Op::BrMR {
                cc: Cc::Eq,
                m: rm(n, off + node::KEY as i32),
                src: 7,
                to: x,
            });
        } else if !mutants::active("hmiss_key_skip") {
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B4,
                m: rm(n, off + node::KEY as i32),
                imm: key as u32 as i32,
                to: ok,
            });
            self.push(Op::BrM {
                cc: Cc::Eq,
                w: W::B4,
                m: rm(n, off + node::KEY as i32 + 4),
                imm: (key >> 32) as u32 as i32,
                to: x,
            });
        }
        self.bind(ok);
        Ok(())
    }

    /// `HLOAD hrefk`: type check of the value tag (bit 0 of the op bits), then the payload.
    fn hload(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let (addr, hk_off, _) = self.hk_base(i, &ops)?;
        // F3b: bit 1 selects the key fields of the node (the pseudo node of `TNEXT`)
        let (tt_off, val_off) = if aux_bits(ins.aux) & 2 != 0 {
            (node::KEY_TT, node::KEY)
        } else {
            (node::VAL_TT, node::VAL)
        };
        let fused = self.hk_fused.take() == Some(i);
        let bits = aux_bits(ins.aux);
        if bits & HLOAD_KIND != 0 {
            // section 108.1: kind = (tag == integer): `(tag ^ VNUMINT) - 1` is negative exactly for the integer tag
            if let Loc::G(d) = self.dst(i) {
                self.ld(d, W::B1, rm(addr, hk_off + tt_off as i32));
                self.push(Op::Xor(d, Src::Imm(i32::from(rn_core::value::LUA_VNUMINT))));
                self.push(Op::Sub(d, Src::Imm(1)));
                self.push(Op::ShrI(d, 63));
            } else if self.dst(i) != Loc::None {
                return unsup("kind load without a register");
            }
            return Ok(());
        }
        if bits & HLOAD_WIDEN != 0 {
            // section 108.1: a float, or an integer `|i| < 2^24` converted (the range is checked before the destination is written)
            let x = self.guard_label(i)?;
            let lf = self.label();
            let done = self.label();
            let tm = rm(addr, hk_off + tt_off as i32);
            let m = rm(addr, hk_off + val_off as i32);
            self.ld(7, W::B1, tm);
            self.br(
                Cc::Eq,
                7,
                Src::Imm(i32::from(rn_core::value::LUA_VNUMFLT)),
                lf,
            );
            if !mutants::active("numw_load_tag_any") {
                self.br(
                    Cc::Ne,
                    7,
                    Src::Imm(i32::from(rn_core::value::LUA_VNUMINT)),
                    x,
                );
            }
            self.ld(7, W::B8, m);
            let lim = 1i32 << super::record::NUMW_SEED_LOG;
            if !mutants::active("numw_load_range_skip") {
                self.push(Op::Add(7, Src::Imm(lim)));
                self.br(Cc::Uge, 7, Src::Imm(2 * lim), x);
                self.push(Op::Sub(7, Src::Imm(lim)));
            }
            match self.dst(i) {
                Loc::X(d) => {
                    self.push(Op::I2Fx(d, 7));
                    self.push(Op::Jmp(done));
                    self.bind(lf);
                    self.push(Op::LdF { dst: d, m });
                }
                Loc::None => {
                    self.bind(lf);
                }
                _ => return unsup("widened load without a float register"),
            }
            self.bind(done);
            return Ok(());
        }
        if aux_bits(ins.aux) & 1 != 0 && !fused && !mutants::active("hload_typecheck_skip") {
            let x = self.guard_label(i)?;
            match ins.t {
                Ty::Nil => {
                    // any nil variant (nil, empty): `tag & 0x0F == 0`
                    self.ld(7, W::B1, rm(addr, hk_off + tt_off as i32));
                    self.push(Op::And(7, Src::Imm(0x0F)));
                    self.br(Cc::Ne, 7, Src::Imm(0), x);
                }
                t if ins.flags & F_ANYSTR != 0 => {
                    // N5: any string variant (the variant bit masked)
                    let Some(tag) = tag_of(t) else {
                        return unsup(format!("HLOAD of type {t:?}"));
                    };
                    self.ld(7, W::B1, rm(addr, hk_off + tt_off as i32));
                    self.push(Op::And(7, Src::Imm(ANYSTR_MASK)));
                    self.br(Cc::Ne, 7, Src::Imm(i32::from(tag & ANYSTR_MASK as u8)), x);
                }
                t => {
                    let Some(tag) = tag_of(t) else {
                        return unsup(format!("HLOAD of type {t:?}"));
                    };
                    self.push(Op::BrM {
                        cc: Cc::Ne,
                        w: W::B1,
                        m: rm(addr, hk_off + tt_off as i32),
                        imm: i32::from(tag as i8),
                        to: x,
                    });
                }
            }
        }
        let m = rm(addr, hk_off + val_off as i32);
        match self.dst(i) {
            Loc::G(d) => {
                if matches!(ins.t, Ty::Nil | Ty::False | Ty::True) {
                    self.push(Op::Mov(d, 0));
                } else {
                    self.ld(d, W::B8, m);
                }
            }
            Loc::X(d) => self.push(Op::LdF { dst: d, m }),
            _ => {}
        }
        Ok(())
    }

    /// `HSTORE hrefk, v`: with the old-value check (guard, bit 0) the store exits when the node's value is nil (that
    /// is an insertion or a `__newindex` for the interpreter); then tag and payload.
    fn hstore(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let (addr, hk_off, fused) = self.hk_base(i, &ops)?;
        let vloc = if fused { ops[2] } else { ops[1] };
        let skip_nil = aux_bits(ins.aux) & super::ir::HSTORE_SKIP_NIL != 0;
        let skip_nil_lbl = if skip_nil {
            debug_assert!(!fused);
            let l = self.label();
            self.push(Op::Mov(7, super::ir::NIL_NODE.as_ptr() as u64));
            self.br(Cc::Eq, addr, Src::V(7), l);
            Some(l)
        } else {
            None
        };
        if ins.flags & F_GUARD != 0
            && aux_bits(ins.aux) & 1 != 0
            && !mutants::active("hstore_oldcheck_skip")
        {
            let x = self.guard_label(i)?;
            self.ld(7, W::B1, rm(addr, hk_off + node::VAL_TT as i32));
            self.push(Op::And(7, Src::Imm(0x0F)));
            self.br(Cc::Eq, 7, Src::Imm(0), x);
        }
        if ins.flags & F_DYN != 0 {
            // section 108.1: the tag of the kind; an integer is the exact conversion of the float
            if fused {
                return incons("a dynamic-number store with a fused address");
            }
            let kloc = ops[2];
            let int_l = self.label();
            let done = self.label();
            let tm = rm(addr, hk_off + node::VAL_TT as i32);
            let vm_ = rm(addr, hk_off + node::VAL as i32);
            match kloc {
                Loc::G(k) => self.br(Cc::Ne, k, Src::Imm(0), int_l),
                Loc::Const(c) => {
                    if self.kbits_of(c) != 0 {
                        self.push(Op::Jmp(int_l));
                    }
                }
                l => panic!("kind operand {l:?}"),
            }
            self.st(W::B1, tm, Src::Imm(i32::from(rn_core::value::LUA_VNUMFLT)));
            self.store_value(vm_, ins.b, vloc);
            self.push(Op::Jmp(done));
            self.bind(int_l);
            match vloc {
                Loc::X(x) => {
                    // (`cvttsd2si`: the float of an integer kind is exact, so the jump target is never needed; it is the next op)
                    let z = self.label();
                    self.push(Op::F2IFloor {
                        dst: 7,
                        src: x,
                        to: z,
                    });
                    self.bind(z);
                }
                Loc::Const(c) => {
                    let v = f64::from_bits(self.kbits_of(c)) as i64;
                    self.push(Op::Mov(7, v as u64));
                }
                l => panic!("operand {l:?}"),
            }
            self.st(W::B1, tm, Src::Imm(i32::from(rn_core::value::LUA_VNUMINT)));
            self.st(W::B8, vm_, Src::V(7));
            self.bind(done);
            return Ok(());
        }
        let t = self.ir.ty_of(ins.b);
        let Some(tag) = tag_of(t) else {
            return unsup(format!("HSTORE of type {t:?}"));
        };
        let known = !skip_nil
            && self.env.b2_tag
            && self
                .ktag
                .iter()
                .any(|&(r, k)| k == tag && aref_same(self.ir, r, ins.a));
        if !known {
            self.st(
                W::B1,
                rm(addr, hk_off + node::VAL_TT as i32),
                Src::Imm(i32::from(tag)),
            );
        }
        self.store_value(rm(addr, hk_off + node::VAL as i32), ins.b, vloc);
        if let Some(l) = skip_nil_lbl {
            self.bind(l);
        }
        Ok(())
    }

    /// Payload store of value `r` at `loc` (nil / booleans store 0).
    fn store_value(&mut self, m: M, r: Ref, loc: Loc) {
        let t = self.ir.ty_of(r);
        if matches!(t, Ty::Nil | Ty::False | Ty::True) {
            // B4-1 (`nopay`): the payload of these tags is never read; a mutant stores nothing for every type
            if !self.env.nopay {
                self.st(W::B8, m, Src::Imm(0));
            }
            return;
        }
        if self.env.nopay && mutants::active("nopay_all_types") {
            return;
        }
        match loc {
            Loc::G(n) => self.st(W::B8, m, Src::V(n)),
            Loc::X(n) => self.push(Op::StF { m, src: n }),
            Loc::Const(c) => {
                let b = self.kbits_of(c);
                self.store_const(m, b);
            }
            l => panic!("operand {l:?}"),
        }
    }

    /// `d = UpVal*` of upvalue `idx` of closure `cl` (registers or constants).
    fn upval_ptr(&mut self, cl: Loc, idx: Loc, d: V) -> Result<(), AsmError> {
        let c = match cl {
            Loc::G(c) => c,
            Loc::Const(_) => {
                self.reg(cl, d);
                d
            }
            l => panic!("operand {l:?}"),
        };
        match idx {
            Loc::Const(r) => {
                let j = self.kbits_of(r) as i64;
                self.ld(d, W::B8, rm(c, lclosure::UPVALS as i32 + 8 * j as i32));
            }
            Loc::G(j) => self.push(Op::LdI {
                dst: d,
                w: W::B8,
                m: Mi {
                    base: c,
                    idx: j,
                    scale: 8,
                    off: lclosure::UPVALS as i32,
                },
            }),
            l => panic!("operand {l:?}"),
        }
        Ok(())
    }

    /// `ULOAD`, `USTORE`, `UVREL`: `V7` = the address of the upvalue's value.
    fn uop(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let ar = self.ir.at(ins.a);
        let fused = ar.op == TOp::Uref && self.al.fused[usize::from(ins.a - REF_BIAS)];
        // the `+exitstorm` check of the typecheck uses V7: emit it before V7 holds the value address
        let check_l = if (ins.op == TOp::Uload && aux_bits(ins.aux) & 1 != 0) || ins.op == TOp::Uvge
        {
            Some(self.guard_label(i)?)
        } else {
            None
        };
        let (vals, vslot) = if fused {
            self.upval_ptr(ops[0], ops[1], 7)?;
            (ops[2], 2)
        } else {
            match ops[0] {
                Loc::G(u) => self.push(Op::MovR(7, u)),
                l => panic!("operand {l:?}"),
            }
            (ops[1], 1)
        };
        let _ = vslot;
        if !matches!(ins.op, TOp::Uvrel | TOp::Uvge) {
            self.ld(7, W::B8, rm(7, upval::V as i32));
        }
        match ins.op {
            TOp::Uvge => {
                // section 120A: `UVREL` into the destination, then the range guard (exit when the value lies inside the root frame)
                // (the label was taken before `V7` held the upvalue: the `+exitstorm` check of `guard_label` uses `V7`)
                let x = check_l.expect("UVGE guard label");
                let d = self.g(self.dst(i));
                self.ld(d, W::B8, rm(7, upval::V as i32));
                self.push(Op::Lea(
                    7,
                    M {
                        base: Base::Frame,
                        off: 0,
                    },
                ));
                self.push(Op::Sub(d, Src::V(7)));
                let lim = self.kbits_of(ins.b) as i64;
                // (MUTANT `uvge_never_exits`: the guard compares with 0 and never exits)
                let lim = if mutants::active("uvge_never_exits") {
                    0
                } else {
                    lim
                };
                self.br(Cc::Ult, d, Src::Imm(lim as i32), x);
            }
            TOp::Uvrel => {
                // H7b: d = uv.v - frame without the extra move (`d` is never V7)
                let d = self.g(self.dst(i));
                self.ld(d, W::B8, rm(7, upval::V as i32));
                self.push(Op::Lea(
                    7,
                    M {
                        base: Base::Frame,
                        off: 0,
                    },
                ));
                self.push(Op::Sub(d, Src::V(7)));
            }
            TOp::Uload => {
                if let Some(x) = check_l {
                    let tag = match tag_of(ins.t) {
                        Some(t) => t,
                        None => return unsup(format!("ULOAD of type {:?}", ins.t)),
                    };
                    self.push(Op::BrM {
                        cc: Cc::Ne,
                        w: W::B1,
                        m: rm(7, 0),
                        imm: i32::from(tag as i8),
                        to: x,
                    });
                }
                match self.dst(i) {
                    Loc::G(d) => {
                        if matches!(ins.t, Ty::Nil | Ty::False | Ty::True) {
                            self.push(Op::Mov(d, 0));
                        } else {
                            self.ld(d, W::B8, rm(7, 8));
                        }
                    }
                    Loc::X(d) => self.push(Op::LdF {
                        dst: d,
                        m: rm(7, 8),
                    }),
                    _ => {}
                }
            }
            _ => {
                let t = self.ir.ty_of(ins.b);
                let tag = match tag_of(t) {
                    Some(g) => g,
                    None => return unsup(format!("USTORE of type {t:?}")),
                };
                if ins.aux & super::ir::USTORE_SAME_TAG == 0 {
                    self.st(W::B8, rm(7, 0), Src::Imm(i32::from(tag)));
                }
                self.store_value(rm(7, 8), ins.b, vals);
            }
        }
        Ok(())
    }

    // ---- helper calls (7.5) ----------------------------------------------------------------------------------------

    fn call_site(&self, i: usize) -> Result<CallSite, AsmError> {
        if let Some(c) = self.fcall.filter(|c| c.at == i) {
            return Ok(c);
        }
        match self.al.calls.iter().find(|c| c.at == i) {
            Some(c) => Ok(*c),
            None => incons(format!("no call site for instruction {i}")),
        }
    }

    /// Section 68 (`regcall`): moves the operands (general registers or constants) of a register call into `V1`, `V0`, `V8` (`rdi`, `rsi`, `rdx`)
    /// as one parallel move (a cycle is broken through `V7`, which the call destroys anyway); constants are materialised last. Runs behind
    /// `save_live`: every register it writes is caller-saved and either saved or dead.
    fn regcall_args(&mut self, ops: &[Loc]) {
        const DST: [u8; 3] = [1, 0, 8];
        // MUTANT `regcall_arg2_skip`: the third operand is not moved (`rdx` keeps what it held)
        let ops = if mutants::active("regcall_arg2_skip") && ops.len() > 2 {
            &ops[..2]
        } else {
            ops
        };
        let mut mv: Vec<(u8, u8)> = ops
            .iter()
            .zip(DST)
            .filter_map(|(l, d)| match *l {
                Loc::G(s) if s != d => Some((d, s)),
                _ => None,
            })
            .collect();
        while !mv.is_empty() {
            // a move whose destination no pending move still reads
            if let Some(k) = (0..mv.len()).find(|&k| mv.iter().all(|&(_, s)| s != mv[k].0)) {
                let (d, s) = mv.remove(k);
                self.push(Op::MovR(d, s));
            } else {
                // a cycle: park one source in `V7`
                let s = mv[0].1;
                self.push(Op::MovR(7, s));
                for m in &mut mv {
                    if m.1 == s {
                        m.1 = 7;
                    }
                }
            }
        }
        for (l, d) in ops.iter().zip(DST) {
            if let Loc::Const(r) = *l {
                let b = self.kbits_of(r);
                self.push(Op::Mov(d, b));
            }
        }
    }

    /// Stores the live registers to the exit area.
    fn save_live(&mut self, c: &CallSite) {
        self.save_vb();
        for g in 0..super::ra::NGPR as u8 {
            if c.live.gpr >> g & 1 != 0 && g != 7 {
                self.st(
                    W::B8,
                    area_m(exit_area::GPR + 8 * usize::from(g)),
                    Src::V(g),
                );
            }
        }
        for x in 0..16u8 {
            if c.live.xmm >> x & 1 != 0 {
                self.push(Op::StF {
                    m: area_m(exit_area::XMM + 8 * usize::from(x)),
                    src: x,
                });
            }
        }
    }

    /// The budget register around a `CallH` (which destroys every register).
    fn save_vb(&mut self) {
        if let Some(r) = self.env.budget_reg {
            self.st(
                W::B8,
                area_m(exit_area::GPR + 8 * usize::from(r)),
                Src::V(r),
            );
        }
    }

    fn reload_vb(&mut self) {
        if let Some(r) = self.env.budget_reg {
            self.ld(r, W::B8, area_m(exit_area::GPR + 8 * usize::from(r)));
        }
    }

    fn reload_live(&mut self, c: &CallSite) {
        self.reload_vb();
        for g in 0..super::ra::NGPR as u8 {
            if c.live.gpr >> g & 1 != 0 && g != 7 {
                self.ld(g, W::B8, area_m(exit_area::GPR + 8 * usize::from(g)));
            }
        }
        for x in 0..16u8 {
            if c.live.xmm >> x & 1 != 0 {
                self.push(Op::LdF {
                    dst: x,
                    m: area_m(exit_area::XMM + 8 * usize::from(x)),
                });
            }
        }
    }

    fn calln(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let site = self.call_site(i)?;
        let d = Self::xreg(self.dst(i));
        if self.env.calln == jit_tr_calln as *const () as usize as u64
            && !mutants::active("f1_sin_cos_swap")
        {
            if let Some((f, two_args)) = calln_direct(ins.aux) {
                self.save_live(&site);
                if two_args {
                    if ops[0] == Loc::X(1) && ops[1] == Loc::X(0) {
                        self.push(Op::MovF(2, 0));
                        self.push(Op::MovF(0, 1));
                        self.push(Op::MovF(1, 2));
                    } else if ops[1] == Loc::X(0) {
                        self.load_x(1, ops[1]);
                        self.load_x(0, ops[0]);
                    } else {
                        self.load_x(0, ops[0]);
                        self.load_x(1, ops[1]);
                    }
                } else if ins.aux != CALLN_CLOCK {
                    self.load_x(0, ops[0]);
                }
                self.push(Op::CallF { f, two_args });
                if d != 0 {
                    self.push(Op::MovF(d, 0));
                }
                self.reload_live(&site);
                return Ok(());
            }
        }
        // arguments first (operands that die here are not in `live`), then the live registers
        for (k, a) in [ops[0], ops[1]].into_iter().enumerate() {
            let m = area_m(exit_area::ARGS + 8 * k);
            match a {
                Loc::X(n) => self.push(Op::StF { m, src: n }),
                Loc::Const(r) => {
                    let b = self.kbits_of(r);
                    self.push(Op::Mov(7, b));
                    self.st(W::B8, m, Src::V(7));
                }
                Loc::None => {}
                l => panic!("operand {l:?}"),
            }
        }
        self.save_live(&site);
        self.push(Op::CallH {
            f: self.env.calln,
            a: ins.aux,
            b: 0,
        });
        self.reload_live(&site);
        self.push(Op::LdF {
            dst: d,
            m: area_m(exit_area::ARGS),
        });
        Ok(())
    }

    /// Is `ins` the guard `NE %n, 0` on an inline `NEWREF` (A1)?
    fn after_inline_newref(&self, ins: Ins) -> bool {
        !TraceIr::is_ins(ins.b)
            && self.ir.kval(ins.b) == KVal::Int(0)
            && TraceIr::is_ins(ins.a)
            && self.ir.at(ins.a).op == TOp::Newref
            && self.ir.at(ins.a).aux & nrplan::INLINE != 0
    }

    /// A1: the inline `NEWREF` of a constant short-string key into a table that this trace allocated and whose node vector is in
    /// the state the recorder tracked: what `insertkey` does there, as stores at the node positions of the recorded plan (the key
    /// tag and address, the chain links, the `lastfree` pointer, the table's `flags` after `invalidateTMcache`). The value stays
    /// empty until the `HSTORE` that follows; the table is white (just allocated), so there is no key barrier. `dst` = the new
    /// node's address, written last (it may share a register with the table).
    #[cold]
    #[inline(never)]
    fn newref_inline(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let plan = nrplan::decode(ins.aux);
        let Loc::G(t) = ops[0] else {
            return unsup("inline NEWREF of a constant table");
        };
        let Loc::Const(kr) = ops[1] else {
            return unsup("inline NEWREF of a key that is not a constant");
        };
        let key = self.kbits_of(kr);
        let d = self.g(self.dst(i));
        let at = |idx: u8| i32::from(idx) * node::SIZE as i32;
        self.ld(7, W::B8, rm(t, table::NODE as i32));
        let nb = at(plan.node);
        if !mutants::active("nr_key_skip") {
            self.st(
                W::B1,
                rm(7, nb + node::KEY_TT as i32),
                Src::Imm(i32::from(ctb(LUA_VSHRSTR) as i8)),
            );
            self.store_const(rm(7, nb + node::KEY as i32), key);
        }
        if plan.layout && !mutants::active("shape_nr_id_skip") {
            // S4: the key set of the node vector changes: invalidate its layout id (slot at `node - 16`, 8-node parts only)
            self.st(
                W::B8,
                rm(7, -(rn_core::jit_layout::node::LAYOUT_ID_BYTES as i32)),
                Src::Imm(0),
            );
        }
        if plan.node != plan.main && !mutants::active("nr_next_skip") {
            self.st(
                W::B4,
                rm(7, nb + node::NEXT as i32),
                Src::Imm(plan.node_next),
            );
            self.st(
                W::B4,
                rm(7, at(plan.main) + node::NEXT as i32),
                Src::Imm(plan.main_next),
            );
        }
        if !mutants::active("nr_flags_skip") {
            self.st(
                W::B1,
                rm(t, table::FLAGS as i32),
                Src::Imm(i32::from(plan.flags as i8)),
            );
        }
        if let Some(l) = plan.lastfree {
            self.push(Op::Lea(d, rm(7, at(l))));
            self.st(
                W::B8,
                rm(7, -(rn_core::jit_layout::node::LASTFREE_BYTES as i32)),
                Src::V(d),
            );
        }
        self.push(Op::Lea(d, rm(7, nb)));
        Ok(())
    }

    /// The class-A helpers (TR1, F3): `TNEW`, `NEWREF`, `TLEN` through `jit_tr_alloc`. Operands go to
    /// `ExitArea.args`, the live registers are bracketed like a `CALLN`, the result comes back in `args[0]` (0 = "did
    /// nothing", the guard that follows exits).
    fn class_a(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        // (section 163V: the unbiased form needs the one-load assembly of the pure byte)
        if ins.op == TOp::Lib
            && ins.aux & 0xFF == lib::BYTE
            && self.byte_unbiased(i)
            && !self.pure_byte_inline(i)
        {
            return unsup("unbiased byte without the one-load form");
        }
        let site = self.call_site(i)?;
        let d = self.g(self.dst(i));
        // 5.4: `tlen_fast` inlines only the answers of `luaH_getn` that leave `alimit` alone (and the pop with `BITRAS` set); the helper call
        // is exact for every other state
        // A1: `setmetatable` of a table without a metatable to a metatable without `__gc`: a store (the helper call below is the slow path)
        let fast_done = if ins.op == TOp::Tlen
            && self.ir.ty_of(ins.a) == Ty::Tab
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
        {
            self.tlen_fast(&ops, d)
        } else if ins.op == TOp::Tset
            && self.ir.ty_of(ins.b) == Ty::Tab
            && matches!(
                self.ir.ty_of(ins.aux as Ref),
                Ty::True | Ty::False | Ty::Int | Ty::Num
            )
            && !mutants::active("tset_key_tag_int")
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
        {
            self.tset_tab_fast(&ops, d, ins.aux as Ref)
        } else if ins.op == TOp::Tnext
            && self.env.tnext_inline
            && self.env.next_hint_cell != 0
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
        {
            self.tnext_fast(&ops, d, &site, self.ir.ty_of(ins.b))
        } else if ins.op == TOp::Tnew
            && self.env.tnew_fast & 2 != 0
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
        {
            self.tnew_fast(u32::from(ins.a), ins.aux, d)
        } else if ins.op == TOp::Lib && ins.aux & 0xFF == lib::SETMT && self.env.setmt_inline {
            self.setmt_fast(&ops, d)
        } else if ins.op == TOp::Lib && ins.aux & 0xFF == lib::CCALLS && self.env.ccalls_inline {
            self.ccalls_fast(&ops, d)
        } else if ins.op == TOp::Lib
            && ins.aux & 0xFF == lib::TYPE
            && self.env.libcall & 4 != 0
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
        {
            self.type_fast(&ops, d)
        } else if ins.op == TOp::Lib
            && matches!(ins.aux & 0xFF, lib::RANDOM | lib::RANDF)
            && self.env.rand_inline
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
        {
            self.random_fast(&ops, d, ins.aux & 0xFF == lib::RANDOM)
        } else if ins.op == TOp::Lib
            && ins.aux & 0xFF == lib::TYPENAME
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
        {
            self.typename_fast(&ops, d)
        } else if ins.op == TOp::Lib && ins.aux & 0xFF == lib::BYTE && self.pure_byte_inline(i) {
            // section 110.3 (`purebx`): the recorder's range guards (`i >= 1`, `j == i + n - 1`, `j <= #s`) dominate this op and prove
            // the position; a short string keeps its bytes inline: the load is the whole operation (the result is the byte + 1, as the
            // helper answers; no slow path, no call)
            let Loc::G(s) = ops[0] else { unreachable!() };
            let data = rn_core::jit_layout::string::CONTENTS as i32;
            // (MUTANT `purebx_off_by_one`: the byte behind the position)
            let off = if mutants::active("purebx_off_by_one") {
                data
            } else {
                data - 1
            };
            match ops[1] {
                // section 163V: `movzx d, byte [s + k + off]` for a constant position
                Loc::Const(r) => {
                    let k = self.kbits_of(r) as i64;
                    let disp =
                        fits(k.wrapping_add(i64::from(off))).expect("checked by pure_byte_inline");
                    self.ld(d, W::B1, rm(s, disp));
                }
                // section 163V: `movzx d, byte [s + ix + off]`
                Loc::G(ix) if self.env.byte_pure_x & 1 != 0 => {
                    self.push(Op::LdI {
                        dst: d,
                        w: W::B1,
                        m: Mi {
                            base: s,
                            idx: ix,
                            scale: 1,
                            off,
                        },
                    });
                }
                Loc::G(ix) => {
                    self.push(Op::MovR(7, s));
                    self.push(Op::Add(7, Src::V(ix)));
                    self.ld(d, W::B1, rm(7, off));
                }
                _ => unreachable!(),
            }
            if !self.byte_unbiased(i) {
                self.push(Op::Add(d, Src::Imm(1)));
            }
            return Ok(());
        } else if ins.op == TOp::Lib
            && matches!(ins.aux & 0xFF, lib::IOWRITE | lib::IOWRITE_BYTE)
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
            && (ins.aux & 0xFF == lib::IOWRITE_BYTE || self.ir.ty_of(ins.a) == Ty::ShrStr)
        {
            self.iowrite_fast(&ops, d, ins.aux & 0xFF == lib::IOWRITE_BYTE)
        } else if ins.op == TOp::Lib
            && ins.aux & 0xFF == lib::SUB
            && ins.t == Ty::ShrStr
            && ins.b == (ins.aux >> 8) as Ref
        {
            // Wave 36: when the immediately following guard is `NE %d, #0`, GC-due can jump straight
            // to that exit stub instead of saving 7 GPRs, calling `jit_tr_libd_sub`, and returning 0.
            let gc_exit = if self.env.exitstorm.is_none()
                && i + 1 < self.ir.ins.len()
                && self.ir.ins[i + 1].op == TOp::Ne
                && self.ir.ins[i + 1].flags & F_GUARD != 0
                && self.ir.ins[i + 1].a == REF_BIAS + i as Ref
                && self.ir.as_int(self.ir.ins[i + 1].b) == Some(0)
                && self.env.onebyte != 0
                && self.env.gc_cells.total != 0
                && self.env.alloc == jit_tr_alloc as *const () as usize as u64
            {
                Some(self.guard_label(i + 1)?)
            } else {
                None
            };
            self.sub_1byte_fast(i, &ops, d, gc_exit)
        } else if ins.op == TOp::Lib && ins.aux & 0xFF == lib::BYTE && self.env.f2_byte {
            self.byte_fast(&ops, d, self.ir.ty_of(ins.a) == Ty::LngStr)
        } else if ins.op == TOp::Strto
            && ins.aux == 2
            && self.env.strto_inline
            && self.ir.ty_of(ins.a) == Ty::ShrStr
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
        {
            self.strto_fast(&ops, d)
        } else if ins.op == TOp::Lib
            && ins.aux & 0xFF == lib::STREQ
            && self.env.f2_byte
            && self.ir.ty_of(ins.a) == Ty::LngStr
            && self.ir.ty_of(ins.b) == Ty::LngStr
        {
            match self.streq_fusable(i).filter(|_| self.streq_alloc_ok(i)) {
                Some(want) => self.streq_fused(i, &ops, d, want)?,
                None => self.streq_fast(&ops, d),
            }
        } else {
            None
        };
        let (a, y, nops) = match ins.op {
            TOp::Tnew => (ALLOC_TNEW | u32::from(ins.a) << 8, ins.aux, 0),
            // P1: the presizing form passes the node-count exponent (the helper replays the growth and inserts into the final part)
            TOp::Newref => match nrplan::presize_of(ins.aux) {
                Some(l) => {
                    if self.env.alloc != jit_tr_alloc as *const () as usize as u64 {
                        return unsup("presizing NEWREF with a test double of the helper");
                    }
                    (ALLOC_NEWREF | u32::from(l) << 8, 0, 2)
                }
                None => (ALLOC_NEWREF, 0, 2),
            },
            TOp::Strto => {
                let st = self.ir.ty_of(ins.a);
                if !matches!(st, Ty::ShrStr | Ty::LngStr) {
                    return unsup(format!("STRTO of type {st:?}"));
                }
                (
                    ALLOC_STRTO | u32::from(st == Ty::LngStr) << 8 | ins.aux << 9,
                    0,
                    1,
                )
            }
            TOp::Snew => {
                let nt = self.ir.ty_of(ins.a);
                if !matches!(nt, Ty::Int | Ty::Num) {
                    return unsup(format!("SNEW of type {nt:?}"));
                }
                (ALLOC_SNEW | u32::from(nt == Ty::Num) << 8, 0, 1)
            }
            TOp::Concat => {
                let n = if ins.aux != 0 { 3 } else { 2 };
                let refs = [ins.a, ins.b, ins.aux as Ref];
                let mut bits = 0u32;
                for (k, &r) in refs.iter().enumerate().take(n) {
                    match self.ir.ty_of(r) {
                        Ty::ShrStr => {}
                        Ty::LngStr => bits |= 1 << k,
                        // B3-4 (`cnum`): a number operand (the recorder emits no `SNEW` for it)
                        Ty::Int => bits |= 1 << (5 + k),
                        Ty::Num => bits |= 1 << (8 + k),
                        t => return unsup(format!("CONCAT of an operand of type {t:?}")),
                    }
                }
                if n == 3 {
                    bits |= 8;
                }
                if ins.t == Ty::LngStr {
                    bits |= 16;
                }
                (
                    if bits & 0x7E0 != 0 {
                        ALLOC_CONCATN
                    } else {
                        ALLOC_CONCAT
                    } | bits << 8,
                    0,
                    n,
                )
            }
            TOp::Lib => {
                let kind = ins.aux & 0xFF;
                let mut fl = 0u32;
                if self.ir.ty_of(ins.a) == Ty::LngStr {
                    fl |= 1;
                }
                if ins.t == Ty::LngStr {
                    fl |= 2;
                }
                if self.ir.ty_of(ins.a) == Ty::Num {
                    fl |= 4;
                }
                if matches!(
                    kind,
                    lib::STREQ
                        | lib::STRLT
                        | lib::STRLE
                        | lib::FIND
                        | lib::FINDS
                        | lib::FINDP
                        | lib::FINDM
                        | lib::GSUB
                        | lib::MATCHN
                        | lib::FINDN
                        | lib::GMATCH_NEW
                        | lib::CONCAT
                ) && self.ir.ty_of(ins.b) == Ty::LngStr
                {
                    fl |= 8;
                }
                // BUNDLE-H: the separator of `REPS` is a long string (bit 4)
                if matches!(kind, lib::REPS | lib::GSUB)
                    && self.ir.ty_of((ins.aux >> 8) as Ref) == Ty::LngStr
                {
                    fl |= 16;
                }
                // section 127B.2: `CLOSURE`'s flags are the types of its captured values (4 bits each)
                if kind == lib::CLOSURE {
                    fl = 0;
                    let up = match self.ir.kval(ins.a) {
                        super::ir::KVal::Ptr(p, _) => super::cache::closure_upvals(p),
                        _ => return unsup("CLOSURE without a prototype constant".to_string()),
                    };
                    for (j, r) in [ins.b, (ins.aux >> 8) as Ref]
                        .into_iter()
                        .enumerate()
                        .take(up)
                    {
                        let c = match self.ir.ty_of(r) {
                            Ty::Int => 1,
                            Ty::Num => 2,
                            Ty::ShrStr => 3,
                            Ty::LngStr => 4,
                            Ty::Tab => 5,
                            Ty::Lcf => 6,
                            // (section 129B.1: an upvalue inherited from the enclosing closure: its `UpVal`)
                            Ty::P64 => 7,
                            t => return unsup(format!("CLOSURE upvalue of type {t:?}")),
                        };
                        fl |= c << (4 * j);
                    }
                }
                // section 129B.1: `CLUPV`'s flags: the value's type code, the upvalue index from bit 8
                if kind == lib::CLUPV {
                    let j = match self.ir.kval((ins.aux >> 8) as Ref) {
                        super::ir::KVal::Int(j) if (0..=255).contains(&j) => j as u32,
                        _ => return unsup("CLUPV without a constant index".to_string()),
                    };
                    let c = match self.ir.ty_of(ins.b) {
                        _ if j == 255 => 0,
                        Ty::Int => 1,
                        Ty::Num => 2,
                        Ty::ShrStr => 3,
                        Ty::LngStr => 4,
                        Ty::Tab => 5,
                        Ty::Lcf => 6,
                        Ty::P64 => 7,
                        t => return unsup(format!("CLUPV upvalue of type {t:?}")),
                    };
                    fl = c | j << 8;
                }
                // BUNDLE-C (`tfmt`): the flags are the argument types (2 bits each from bit 4) and the result kind
                if lib::is_fmt(kind) || kind == lib::FMTX {
                    fl = u32::from(ins.t == Ty::LngStr) << 1;
                    for (j, r) in [ins.a, ins.b, (ins.aux >> 8) as Ref]
                        .into_iter()
                        .enumerate()
                    {
                        let c = match self.ir.ty_of(r) {
                            Ty::Int => 0,
                            Ty::Num => {
                                fl |= 1 << (10 + j);
                                0
                            }
                            Ty::ShrStr => 1,
                            Ty::LngStr => 2,
                            _ => 3,
                        };
                        fl |= c << (4 + 2 * j);
                    }
                }
                let n = match kind {
                    k if lib::is_fmt(k) || k == lib::FMTX => 3,
                    lib::SUB
                    | lib::RANDOM
                    | lib::FIND
                    | lib::FINDS
                    | lib::FINDP
                    | lib::FINDM
                    | lib::CHAR3
                    | lib::GSUB
                    | lib::MATCHN
                    | lib::FINDN
                    | lib::REPS => 3,
                    // (section 127B.2: the prototype and one operand per captured value)
                    lib::CLUPV => 3,
                    lib::CLOSURE => match self.ir.kval(ins.a) {
                        super::ir::KVal::Ptr(p, _) => 1 + super::cache::closure_upvals(p).min(2),
                        _ => return unsup("CLOSURE without a prototype constant".to_string()),
                    },
                    lib::BYTE
                    | lib::TYPE
                    | lib::GMATCH_NEW
                    | lib::ASIZE
                    | lib::IPAIRS_END
                    | lib::SETMT
                    | lib::STREQ
                    | lib::STRLT
                    | lib::STRLE
                    | lib::CHAR2
                    | lib::REP
                    | lib::TOSTR
                    | lib::CONCAT
                    | lib::MATCHCAP
                    | lib::TONUM_BASE => 2,
                    lib::CHAR
                    | lib::STRMETH
                    | lib::TYPENAME
                    | lib::CCALLS
                    | lib::GMATCH
                    | lib::GMATCH_END
                    | lib::RANDF
                    | lib::LOWER
                    | lib::UPPER
                    | lib::REVERSE
                    | lib::IOWRITE
                    | lib::IOWRITE_BYTE
                    | lib::CORO_STATUS => 1,
                    k => return unsup(format!("LIB kind {k}")),
                };
                (ALLOC_LIB | (kind | fl << 8) << 8, 0, n)
            }
            TOp::Tnext => {
                let ct = self.ir.ty_of(ins.b);
                let Some(tag) = tag_of(ct) else {
                    return unsup(format!("TNEXT of a control value of type {ct:?}"));
                };
                (ALLOC_TNEXT | u32::from(tag) << 8, 0, 2)
            }
            TOp::Tset => {
                let vt = self.ir.ty_of(ins.aux as Ref);
                let Some(tag) = tag_of(vt) else {
                    return unsup(format!("TSET of type {vt:?}"));
                };
                // T5: the key is an integer (tag byte 0) or an object whose tag byte is `a >> 16`
                let ktag = match self.ir.ty_of(ins.b) {
                    Ty::Int => 0,
                    kt => match tag_of(kt) {
                        Some(t) if t != 0 => t,
                        _ => return unsup(format!("TSET with a key of type {kt:?}")),
                    },
                };
                let ktag = if mutants::active("tset_key_tag_int") {
                    0
                } else {
                    ktag
                };
                (
                    ALLOC_TSET | u32::from(tag) << 8 | u32::from(ktag) << 16,
                    0,
                    3,
                )
            }
            _ => {
                let y = match self.ir.ty_of(ins.a) {
                    Ty::Tab => 0,
                    Ty::ShrStr => 1,
                    Ty::LngStr => 2,
                    t => return unsup(format!("TLEN of {t:?}")),
                };
                (ALLOC_TLEN, y, 1)
            }
        };
        // Direct register entries (`Op::CallD`) for `TOp::Newref` and short string/integer `TOp::Concat`.
        if self.env.regcall & 1 != 0
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
            && ops
                .iter()
                .take(nops)
                .all(|l| matches!(l, Loc::G(_) | Loc::Const(_)))
        {
            let direct_f = if ins.op == TOp::Newref {
                Some(jit_tr_newrefd as *const () as usize as u64)
            } else if ins.op == TOp::Concat
                && (a & 0xFF) == ALLOC_CONCATN
                && (a >> 8) & (7 << 8) == 0
                && (a >> 8) & 16 == 0
                && concat_fast_on()
            {
                Some(jit_tr_concatd_short as *const () as usize as u64)
            } else {
                None
            };
            if let Some(f) = direct_f {
                self.save_live(&site);
                self.regcall_args(&ops[..nops]);
                self.push(Op::Mov(6, u64::from(a >> 8)));
                self.push(Op::CallD { f });
                self.reload_live(&site);
                self.push(Op::MovR(d, 7));
                if let Some(l) = fast_done {
                    self.push(Op::Bind(l));
                }
                return Ok(());
            }
        }
        // Section 68 (`regcall`): a `LIB` call with its operands in general registers / constants passes them in the C argument registers
        // (`V1`, `V0`, `V8` = `rdi`, `rsi`, `rdx`; `x` in `V6` = `rcx`) to the register entry of its kind; the result comes back in `V7`
        if ins.op == TOp::Lib
            && self.env.regcall & 1 != 0
            && self.env.alloc == jit_tr_alloc as *const () as usize as u64
            && ops
                .iter()
                .take(nops)
                .all(|l| matches!(l, Loc::G(_) | Loc::Const(_)))
        {
            self.save_live(&site);
            self.regcall_args(&ops[..nops]);
            self.push(Op::Mov(6, u64::from(a >> 8)));
            self.push(Op::CallD {
                f: if self.env.regcall & 2 != 0
                    && (a >> 16) & 9 == 0
                    && super::cache::strcmpfast_on()
                    && (ins.aux & 0xFF == lib::STRLT || ins.aux & 0xFF == lib::STRLE)
                {
                    // section 174AI: the dedicated `<` / `<=` entry of two short strings
                    if ins.aux & 0xFF == lib::STRLT {
                        jit_tr_libd_strlt as *const () as usize as u64
                    } else {
                        jit_tr_libd_strle as *const () as usize as u64
                    }
                } else {
                    libd_entry(ins.aux & 0xFF)
                },
            });
            self.reload_live(&site);
            self.push(Op::MovR(d, 7));
            if let Some(l) = fast_done {
                self.push(Op::Bind(l));
            }
            return Ok(());
        }
        for (k, loc) in ops.iter().take(nops).enumerate() {
            let m = area_m(exit_area::ARGS + 8 * k);
            match *loc {
                Loc::G(n) => self.st(W::B8, m, Src::V(n)),
                Loc::X(n) => self.push(Op::StF { m, src: n }),
                Loc::Const(r) => {
                    let b = self.kbits_of(r);
                    self.push(Op::Mov(7, b));
                    self.st(W::B8, m, Src::V(7));
                }
                l => panic!("operand {l:?}"),
            }
        }
        self.save_live(&site);
        // F1: `TNEXT` has its own lean entry (test doubles of `alloc` keep their own)
        let real = self.env.alloc == jit_tr_alloc as *const () as usize as u64;
        let f = if real && ins.op == TOp::Tnext {
            jit_tr_tnext as *const () as usize as u64
        } else if real && ins.op == TOp::Tnew && self.env.tnew_fast & 1 != 0 {
            jit_tr_tnew as *const () as usize as u64
        } else if real && ins.op == TOp::Newref {
            jit_tr_newref as *const () as usize as u64
        } else if real && ins.op == TOp::Tset {
            jit_tr_tset as *const () as usize as u64
        } else if real && ins.op == TOp::Tlen && y == 0 {
            jit_tr_tlen as *const () as usize as u64
        } else if real && ins.op == TOp::Lib && ins.aux & 0xFF == lib::SUB && self.env.lean_sub {
            jit_tr_lib_sub as *const () as usize as u64
        } else if let Some(lean) = (real && ins.op == TOp::Lib && self.env.libcall & 2 != 0)
            .then(|| lean_lib_entry(ins.aux & 0xFF, self.env.libcall))
            .flatten()
        {
            lean
        } else {
            self.env.alloc
        };
        self.push(Op::CallH { f, a, b: y });
        self.reload_live(&site);
        self.ld(d, W::B8, area_m(exit_area::ARGS));
        if let Some(l) = fast_done {
            self.push(Op::Bind(l));
        }
        Ok(())
    }

    /// Inline fast-path for `TOp::Tset` with a `Table` key and a non-collectable value
    /// (`true`/`false`/`int`/`num`): computes Lemire `fastmod(k as u32, lsizenode)` directly,
    /// handles both existing-key updates (no barrier needed) and pristine empty-slot inserts
    /// (guarded on `!BITDUMMY` and `!BLACKBIT`, clearing `layout_id` when `lsizenode >= 3`).
    #[cold]
    #[inline(never)]
    fn tset_tab_fast(&mut self, ops: &[Loc], d: V, val_ref: Ref) -> Option<L> {
        let (Loc::G(t), Loc::G(k), vloc) = (ops[0], ops[1], ops[2]) else {
            return None;
        };
        let vt = self.ir.ty_of(val_ref);
        let vtag = tag_of(vt)?;
        let v_gpr = match vloc {
            Loc::G(v) => Some(v),
            Loc::X(_) | Loc::Const(_) => None,
            _ => return None,
        };
        let const_payload = match vloc {
            Loc::Const(c) => match vt {
                Ty::True | Ty::False => Some(0u64),
                Ty::Int => match self.ir.kval(c) {
                    KVal::Int(i) => Some(i as u64),
                    _ => return None,
                },
                Ty::Num => match self.ir.kval(c) {
                    KVal::Num(bits) => Some(bits),
                    _ => return None,
                },
                _ => return None,
            },
            _ => None,
        };
        let r_cl: V = 6; // RCX for variable shift `shl r1, cl`
        let r_dx: V = 8; // RDX is clobbered by `Op::MulHiUR`
        if matches!(t, 6..=8) || matches!(k, 6..=8) || matches!(v_gpr, Some(6..=8)) {
            return None;
        }
        let r1 = if d < 6 && d != t && d != k && v_gpr != Some(d) {
            d
        } else {
            (0..6u8).find(|&r| r != t && r != k && v_gpr != Some(r))?
        };
        let mut nsave = self.saved.len();
        let save_cl = (r_cl != d).then(|| {
            let m = spill_m(self.save_slot(nsave));
            nsave += 1;
            m
        });
        let save_dx = (r_dx != d).then(|| {
            let m = spill_m(self.save_slot(nsave));
            nsave += 1;
            m
        });
        let save_r1 = (r1 != d).then(|| spill_m(self.save_slot(nsave)));
        if let Some(m) = save_cl {
            self.st(W::B8, m, Src::V(r_cl));
        }
        if let Some(m) = save_dx {
            self.st(W::B8, m, Src::V(r_dx));
        }
        if let Some(m) = save_r1 {
            self.st(W::B8, m, Src::V(r1));
        }
        let (try_empty, skip_clear_id, store_val, slow, done) = (
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
        );
        let tab_ktag = i32::from(rn_core::value::ctb(rn_core::value::LUA_VTABLE));
        let vempty = i32::from(rn_core::value::LUA_VEMPTY);
        let blackbit = i32::from(rn_core::gc::BLACKBIT);
        let bitdummy = i32::from(table::BITDUMMY);
        // 1. l = t.lsizenode & 31 -> r_cl
        self.ld(r_cl, W::B1, rm(t, table::LSIZENODE as i32));
        self.push(Op::And(r_cl, Src::Imm(31)));
        // 2. low = FM[l] * (k as u32) -> V7
        self.push(Op::Mov(r1, rn_core::table::fastmod_table_addr() as u64));
        self.push(Op::LdI {
            dst: r1,
            w: W::B8,
            m: Mi {
                base: r1,
                idx: r_cl,
                scale: 8,
                off: 0,
            },
        });
        self.push(Op::MovR(7, k));
        self.push(Op::ShlI(7, 32));
        self.push(Op::ShrI(7, 32));
        self.push(Op::Mul(7, Src::V(r1)));
        // 3. d = ((1u64 << l) - 1) | 1 -> r1
        self.push(Op::Mov(r1, 1));
        self.push(Op::ShlV(r1));
        self.push(Op::Sub(r1, Src::Imm(1)));
        self.push(Op::Or(r1, Src::Imm(1)));
        // 4. mp = ((low * d) >> 64) -> V8 (rdx)
        self.push(Op::MulHiUR {
            dst: 8,
            a: 7,
            b: r1,
        });
        // 5. node_ptr = t.node + mp * 24 -> r1
        self.push(Op::MovR(7, 8));
        self.push(Op::ShlI(8, 4));
        self.push(Op::ShlI(7, 3));
        self.push(Op::Add(8, Src::V(7)));
        self.ld(r1, W::B8, rm(t, table::NODE as i32));
        self.push(Op::Add(r1, Src::V(8)));
        // 6. Fast hit check: key_tt == ctb(LUA_VTABLE) && key == k
        self.ld(7, W::B1, rm(r1, node::KEY_TT as i32));
        self.br(Cc::Ne, 7, Src::Imm(tab_ktag), try_empty);
        self.ld(7, W::B8, rm(r1, node::KEY as i32));
        self.br(Cc::Ne, 7, Src::V(k), slow);
        self.push(Op::Jmp(store_val));
        // 7. Fast empty-slot insert (matches table.rs::insertkey_node)
        self.push(Op::Bind(try_empty));
        self.ld(7, W::B1, rm(r1, node::VAL_TT as i32));
        self.br(Cc::Ne, 7, Src::Imm(vempty), slow);
        self.ld(7, W::B1, rm(t, table::FLAGS as i32));
        self.push(Op::And(7, Src::Imm(bitdummy)));
        self.br(Cc::Ne, 7, Src::Imm(0), slow);
        self.ld(7, W::B1, rm(t, table::MARKED as i32));
        self.push(Op::And(7, Src::Imm(blackbit)));
        self.br(Cc::Ne, 7, Src::Imm(0), slow);
        // clear_layout_id when lsizenode >= LIMFORLAST (3)
        self.br(Cc::Ult, r_cl, Src::Imm(3), skip_clear_id);
        self.ld(7, W::B8, rm(t, table::NODE as i32));
        self.st(W::B8, rm(7, -(node::LAYOUT_ID_BYTES as i32)), Src::Imm(0));
        self.push(Op::Bind(skip_clear_id));
        self.st(W::B1, rm(r1, node::KEY_TT as i32), Src::Imm(tab_ktag));
        self.st(W::B8, rm(r1, node::KEY as i32), Src::V(k));
        // 8. Store value payload + tag, restore scratches, return true (1)
        self.push(Op::Bind(store_val));
        match vloc {
            Loc::G(v) => self.st(W::B8, rm(r1, node::VAL as i32), Src::V(v)),
            Loc::X(x) => self.push(Op::StF {
                m: rm(r1, node::VAL as i32),
                src: x,
            }),
            Loc::Const(_) => {
                let p = const_payload.expect("checked above");
                self.push(Op::Mov(7, p));
                self.st(W::B8, rm(r1, node::VAL as i32), Src::V(7));
            }
            _ => unreachable!(),
        }
        self.st(
            W::B1,
            rm(r1, node::VAL_TT as i32),
            Src::Imm(i32::from(vtag)),
        );
        if let Some(m) = save_r1 {
            self.ld(r1, W::B8, m);
        }
        if let Some(m) = save_dx {
            self.ld(r_dx, W::B8, m);
        }
        if let Some(m) = save_cl {
            self.ld(r_cl, W::B8, m);
        }
        self.push(Op::Mov(d, 1));
        self.push(Op::Jmp(done));
        // 9. Slow path: restore scratches and fall through to jit_tr_tset
        self.push(Op::Bind(slow));
        if let Some(m) = save_r1 {
            self.ld(r1, W::B8, m);
        }
        if let Some(m) = save_dx {
            self.ld(r_dx, W::B8, m);
        }
        if let Some(m) = save_cl {
            self.ld(r_cl, W::B8, m);
        }
        Some(done)
    }

    /// The inline form of `#t` for a table (`TableRef::len`): the length hint `h` (the `u32` at `array + 0`) is the answer when `h >= 1`,
    /// `arr[h-1]` is non-nil and either `h < asize` and `arr[h]` is nil, or `h == asize` and the hash part is the dummy node; an empty
    /// table (`asize == 0` with a dummy hash part) answers 0. The two one-step moves of the hint that the helper makes for a push or a
    /// pop (`t[#t + 1] = v`, `t[#t] = nil`) are replicated, store included: `arr[h]` non-nil with `h + 1 < asize` and `arr[h+1]` nil:
    /// hint and answer `h + 1`; `arr[h-1]` nil with `h >= 2` and `arr[h-2]` non-nil: hint and answer `h - 1`. Every other state (hint 0,
    /// any further search, a populated hash part) takes the helper call, the slow path, so the other hint side effects are the
    /// helper's. Only `V7`, the destination and (spilled when it is not the destination) one more register are written; the
    /// destination is written last.
    #[cold]
    #[inline(never)]
    fn tlen_fast(&mut self, ops: &[Loc], d: V) -> Option<L> {
        let Loc::G(t) = ops[0] else {
            return None;
        };
        let (r, spilled) = if d != t {
            (d, None)
        } else {
            let r = (0..7u8).find(|&r| r != t && r != d)?;
            let m = spill_m(self.save_slot(self.saved.len()));
            self.st(W::B8, m, Src::V(r));
            (r, Some(m))
        };
        let l54 = cfg!(rustynail_lua54);
        let (slow, slow_r, done, got, full, empty) = (
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
        );
        let (pop, push, zero, pscan, pend, pnil) = (
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
        );
        self.ld(7, W::B4, rm(t, table::ASIZE as i32));
        self.br(Cc::Eq, 7, Src::Imm(0), empty);
        self.ld(r, W::B8, rm(t, table::ARRAY as i32));
        self.ld(r, W::B4, rm(r, table::LENHINT as i32));
        // 5.4 (`l54`): only the answers that leave `alimit` alone are inline (see `tlen_fast`); every other state is the helper's
        self.br(Cc::Eq, r, Src::Imm(0), if l54 { slow_r } else { zero });
        self.br(Cc::Gt, r, Src::V(7), slow_r);
        // arr[h-1] nil: the hint is above the border (a pop)
        if !mutants::active("tlen_inline_prev_skip") {
            self.tlen_tag(t, r, -1);
            self.br(Cc::Eq, 7, Src::Imm(0), pop);
        }
        self.ld(7, W::B4, rm(t, table::ASIZE as i32));
        self.br(Cc::Eq, 7, Src::V(r), full);
        // h < asize: arr[h] nil -> h; non-nil (a push) -> `push`
        if !mutants::active("tlen_inline_next_skip") {
            self.tlen_tag(t, r, 0);
            self.br(Cc::Ne, 7, Src::Imm(0), if l54 { slow_r } else { push });
        }
        self.push(Op::Jmp(got));
        // h == asize, or no array part at all: the dummy hash part
        for (l, zero) in [(full, false), (empty, true)] {
            self.push(Op::Bind(l));
            if !mutants::active("tlen_inline_dummy_skip") {
                self.ld(7, W::B1, rm(t, table::FLAGS as i32));
                self.push(Op::And(7, Src::Imm(i32::from(table::BITDUMMY))));
                self.br(Cc::Eq, 7, Src::Imm(0), slow_r);
            }
            if zero {
                self.push(Op::Mov(r, 0));
            } else {
                self.push(Op::Jmp(got));
            }
        }
        self.push(Op::Jmp(got));
        #[cfg(rustynail_lua54)]
        {
            // 5.4 pop (`arr[h-1]` nil): `h >= 2` and `arr[h-2]` non-nil make `h - 1` the border (`luaH_getn`'s "limit - 1 is a boundary"). The
            // helper then moves the limit to `h - 1` when `ispow2realasize` and `h - 1` is not a power of two; inline only with `BITRAS`
            // already set (`ispow2realasize` true, the flag stays), anything else is the helper's. A power of two answers `h - 1` and
            // leaves the limit alone.
            self.push(Op::Bind(pop));
            let search = self.label();
            self.br(Cc::Lt, r, Src::Imm(2), search);
            self.tlen_tag(t, r, -2);
            self.br(Cc::Eq, 7, Src::Imm(0), search);
            self.ld(7, W::B1, rm(t, table::FLAGS as i32));
            self.push(Op::And(7, Src::Imm(i32::from(table::BITRAS))));
            self.br(Cc::Eq, 7, Src::Imm(0), slow_r);
            self.push(Op::Sub(r, Src::Imm(1)));
            self.push(Op::MovR(7, r));
            self.push(Op::Sub(7, Src::Imm(1)));
            self.push(Op::And(7, Src::V(r)));
            self.br(Cc::Eq, 7, Src::Imm(0), got);
            self.tlen_set_hint(t, r);
            self.push(Op::Jmp(got));
            self.push(Op::Bind(search));
            self.tlen_search54(t, r, d, got, slow_r);
        }
        if !l54 {
            // hint 0 (constructor tables: `asize / 2` is the initial hint, 0 for one slot): the helper starts at limit 1, so slot 0 nil is a
            // binary search (helper); otherwise it takes the upward scan below, which finishes inside the four steps it allows when
            // `asize <= 5`
            self.push(Op::Bind(zero));
            if !mutants::active("tlen_inline_zero_bound_skip") {
                self.br(Cc::Gt, 7, Src::Imm(5), slow_r);
            }
            self.push(Op::Mov(r, 1));
            self.tlen_tag(t, r, -1);
            self.br(Cc::Eq, 7, Src::Imm(0), slow_r);
            self.push(Op::Jmp(pscan));
            // pop (arr[h-1] nil): the helper's first step down: arr[h-2] non-nil -> hint and answer h-1
            self.push(Op::Bind(pop));
            self.br(Cc::Lt, r, Src::Imm(2), slow_r);
            self.tlen_tag(t, r, -2);
            self.br(Cc::Eq, 7, Src::Imm(0), slow_r);
            self.push(Op::Sub(r, Src::Imm(1)));
            self.tlen_set_hint(t, r);
            self.push(Op::Jmp(got));
            // push (h < asize, arr[h] non-nil): the helper's upward scan, one slot per step, at most four steps. Its second step (slot h+1)
            // is the common case (`t[#t + 1] = v` leaves the hint one behind): a nil there, or the array's end, is answered at once; a
            // longer scan is exact when `asize - h <= 4` (it then ends at the array's end, not at the step limit)
            self.push(Op::Bind(push));
            self.push(Op::Add(r, Src::Imm(1)));
            self.ld(7, W::B4, rm(t, table::ASIZE as i32));
            self.br(Cc::Eq, r, Src::V(7), pend);
            self.tlen_tag(t, r, 0);
            self.br(Cc::Eq, 7, Src::Imm(0), pnil);
            if !mutants::active("tlen_inline_zero_bound_skip") {
                self.ld(7, W::B4, rm(t, table::ASIZE as i32));
                self.push(Op::Sub(7, Src::V(r)));
                self.br(Cc::Gt, 7, Src::Imm(3), slow_r);
            }
            self.push(Op::Add(r, Src::Imm(1)));
            // invariant: slots 0..r-1 up to the hint are set and `arr[r-1]` is set, r <= asize
            self.push(Op::Bind(pscan));
            self.ld(7, W::B4, rm(t, table::ASIZE as i32));
            self.br(Cc::Eq, r, Src::V(7), pend);
            self.tlen_tag(t, r, 0);
            self.br(Cc::Eq, 7, Src::Imm(0), pnil);
            self.push(Op::Add(r, Src::Imm(1)));
            self.push(Op::Jmp(pscan));
            self.push(Op::Bind(pnil));
            self.tlen_set_hint(t, r);
            self.push(Op::Jmp(got));
            // the scan reached the array's end (`arr[asize-1]` set): hint = asize, the answer if the hash part is the dummy node
            self.push(Op::Bind(pend));
            self.ld(7, W::B1, rm(t, table::FLAGS as i32));
            self.push(Op::And(7, Src::Imm(i32::from(table::BITDUMMY))));
            self.br(Cc::Eq, 7, Src::Imm(0), slow_r);
            self.tlen_set_hint(t, r);
        }
        self.push(Op::Bind(got));
        if let Some(m) = spilled {
            // the answer is in `r` (a scratch that is not the destination): move it, then give `r` its value back
            self.push(Op::MovR(7, r));
            self.ld(r, W::B8, m);
            self.push(Op::MovR(d, 7));
        }
        self.push(Op::Jmp(done));
        self.push(Op::Bind(slow_r));
        if let Some(m) = spilled {
            self.ld(r, W::B8, m);
        }
        self.push(Op::Bind(slow));
        Some(done)
    }

    /// 5.4: `luaH_getn`'s `binsearch(t, 0, limit)` for `arr[limit-1]` nil and no border at `limit - 1` (`r` = `limit`, the answer is left in
    /// `r`, then `got`). The helper moves the limit to the border when that is above half the array: only a `limit` whose border cannot be
    /// (`limit - 1 <= asize / 2`, then the search is a pure read) is searched here, every other one goes to `slow` before anything is done.
    /// Two more registers are borrowed (saved in their slot of the exit area).
    #[cfg(rustynail_lua54)]
    fn tlen_search54(&mut self, t: V, r: V, d: V, got: L, slow: L) {
        let mut free = (0..7u8).filter(|&x| x != t && x != r && x != d);
        let (Some(lo), Some(mid)) = (free.next(), free.next()) else {
            self.push(Op::Jmp(slow));
            return;
        };
        let gm = |x: V| area_m(exit_area::GPR + 8 * usize::from(x));
        let (top, end, left) = (self.label(), self.label(), self.label());
        self.ld(7, W::B4, rm(t, table::ASIZE as i32));
        self.push(Op::SarI(7, 1));
        self.push(Op::Add(7, Src::Imm(1)));
        if !mutants::active("tlen_search54_bound_skip") {
            self.br(Cc::Gt, r, Src::V(7), slow);
        }
        self.st(W::B8, gm(lo), Src::V(lo));
        self.st(W::B8, gm(mid), Src::V(mid));
        self.push(Op::Mov(lo, 0));
        self.push(Op::Bind(top));
        self.push(Op::MovR(7, r));
        self.push(Op::Sub(7, Src::V(lo)));
        self.br(Cc::Lt, 7, Src::Imm(2), end);
        self.push(Op::MovR(mid, lo));
        self.push(Op::Add(mid, Src::V(r)));
        self.push(Op::SarI(mid, 1));
        self.tlen_tag(t, mid, -1);
        self.br(Cc::Eq, 7, Src::Imm(0), left);
        self.push(Op::MovR(lo, mid));
        self.push(Op::Jmp(top));
        self.push(Op::Bind(left));
        self.push(Op::MovR(r, mid));
        self.push(Op::Jmp(top));
        self.push(Op::Bind(end));
        self.push(Op::MovR(r, lo));
        self.ld(lo, W::B8, gm(lo));
        self.ld(mid, W::B8, gm(mid));
        self.push(Op::Jmp(got));
    }

    /// BUNDLE-M (`tnextinl` bit 1): the inline form of the traversal step `TNEXT` (`TableRef::next_hinted`, the helper `tnext_entry` does the same). The pseudo node
    /// the following `HLOAD`s read is the helper's: value payload at `args[1]`, value tag byte and key tag byte at `args[2]`, key payload at `args[3]`; the result
    /// is its address. A control key `nil` starts at array slot 0; an integer in `1..=asize` continues the array scan after its own slot; every other
    /// control key must be the key of the node the heap's traversal hint names (tag byte and payload equal, hint above the array part, node inside the
    /// node vector) and continues with the next node. The array scan that runs out continues with node 0, the node scan that runs out answers
    /// `nil` (the key tag 0 fails the key guard that follows). Everything else (an integer key in the hash part without the hint, a stale or
    /// wrong hint, a key that is not in the table: the interpreter raises) takes the helper call, the slow path. The hint is moved exactly where the helper
    /// moves it (a hash entry is returned). Three scratch registers besides `V7` are taken from those that are neither operand nor destination; the live ones
    /// are stored to (and reloaded from) their slot of the exit area, which the helper's own `save_live` uses only after this sequence.
    #[cold]
    #[inline(never)]
    fn tnext_fast(&mut self, ops: &[Loc], d: V, site: &CallSite, ct: Ty) -> Option<L> {
        let Loc::G(t) = ops[0] else {
            return None;
        };
        let cp = match (ct, ops[1]) {
            (Ty::Nil, _) => None,
            (_, Loc::G(c)) => Some(c),
            _ => return None,
        };
        let tag = tag_of(ct)?;
        let free = |r: &V| *r != t && Some(*r) != cp && *r != d;
        let live = |r: V| site.live.gpr >> r & 1 != 0 || self.env.budget_reg == Some(r);
        let mut cands: Vec<V> = (0..7u8).filter(free).collect();
        cands.sort_by_key(|&r| live(r));
        let (e0, e1, e2) = match cands[..] {
            [a, b, c, ..] => (a, b, c),
            _ => return None,
        };
        let spills: Vec<V> = [e0, e1, e2].into_iter().filter(|&r| live(r)).collect();
        let (slow, slow_r, done, arr, aloop, afound, hash, hstart, hloop, hfound, hend, fin) = (
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
        );
        let gm = |r: V| area_m(exit_area::GPR + 8 * usize::from(r));
        for &r in &spills {
            self.st(W::B8, gm(r), Src::V(r));
        }
        let masks = super::ir::DYN_MASKS.as_ptr() as u64;
        let hint = self.env.next_hint_cell;
        let ap = table::ARRAY_TAG_BASE as i32;
        let ak = i32::from(LUA_VNUMINT) << 8;
        let mask_of_node_count = |s: &mut Self, dst: V| {
            s.ld(7, W::B1, rm(t, table::LSIZENODE as i32));
            s.push(Op::Mov(dst, masks));
            s.push(Op::LdI {
                dst,
                w: W::B4,
                m: Mi {
                    base: dst,
                    idx: 7,
                    scale: 4,
                    off: 0,
                },
            });
        };
        // ---- entry
        match cp {
            None => {
                self.ld(e2, W::B4, rm(t, table::ASIZE as i32));
                self.push(Op::Mov(e0, 0));
            }
            Some(c) if ct == Ty::Int => {
                self.ld(e2, W::B4, rm(t, table::ASIZE as i32));
                self.push(Op::MovR(e0, c));
                if !mutants::active("tnext_inl_nonpos_skip") {
                    self.br(Cc::Le, e0, Src::Imm(0), hash);
                }
                if !mutants::active("tnext_inl_arr_bound_skip") {
                    self.br(Cc::Gt, e0, Src::V(e2), hash);
                }
            }
            Some(_) => self.push(Op::Jmp(hash)),
        }
        // ---- array scan: e0 = the next slot (0-based), e1 = the array, e2 = asize
        self.push(Op::Bind(arr));
        self.ld(e1, W::B8, rm(t, table::ARRAY as i32));
        self.push(Op::Bind(aloop));
        let aend = if mutants::active("tnext_inl_array_end_skip") {
            hend
        } else {
            hstart
        };
        self.br(Cc::Uge, e0, Src::V(e2), aend);
        let tagm = Mi {
            base: e1,
            idx: e0,
            scale: 1,
            off: ap,
        };
        self.push(Op::LdI {
            dst: 7,
            w: W::B1,
            m: tagm,
        });
        self.push(Op::And(7, Src::Imm(0x0F)));
        self.br(Cc::Ne, 7, Src::Imm(0), afound);
        self.push(Op::Add(e0, Src::Imm(1)));
        self.push(Op::Jmp(aloop));
        // ---- found in the array: key = slot + 1, the value's tag byte and payload
        self.push(Op::Bind(afound));
        self.push(Op::LdI {
            dst: 7,
            w: W::B1,
            m: tagm,
        });
        self.push(Op::Or(7, Src::Imm(ak)));
        self.st(W::B8, area_m(exit_area::ARGS + 16), Src::V(7));
        self.push(Op::Add(e0, Src::Imm(1)));
        self.st(W::B8, area_m(exit_area::ARGS + 24), Src::V(e0));
        self.push(Op::Neg(e0));
        self.push(Op::LdI {
            dst: 7,
            w: W::B8,
            m: Mi {
                base: e1,
                idx: e0,
                scale: 8,
                off: 0,
            },
        });
        self.st(W::B8, area_m(exit_area::ARGS + 8), Src::V(7));
        self.push(Op::Jmp(fin));
        // ---- a hash-part control key: it must be the node of the hint
        self.push(Op::Bind(hash));
        if let Some(c) = cp {
            self.ld(e2, W::B4, rm(t, table::ASIZE as i32));
            self.push(Op::Mov(7, hint));
            self.ld(e0, W::B4, rm(7, 0));
            self.br(Cc::Le, e0, Src::V(e2), slow_r);
            self.push(Op::Sub(e0, Src::V(e2))); // e0 = j + 1
            mask_of_node_count(self, e2);
            self.push(Op::MovR(7, e0));
            self.push(Op::Sub(7, Src::Imm(1)));
            self.br(Cc::Gt, 7, Src::V(e2), slow_r);
            self.ld(e1, W::B8, rm(t, table::NODE as i32));
            self.push(Op::Mul(7, Src::Imm(node::SIZE as i32)));
            self.push(Op::Add(7, Src::V(e1)));
            if !mutants::active("tnext_inl_key_tag_skip") {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: rm(7, node::KEY_TT as i32),
                    imm: i32::from(tag as i8),
                    to: slow_r,
                });
            }
            if !mutants::active("tnext_inl_key_payload_skip") {
                self.push(Op::BrMR {
                    cc: Cc::Ne,
                    m: rm(7, node::KEY as i32),
                    src: c,
                    to: slow_r,
                });
            }
            self.push(Op::MovR(e1, 7));
            self.push(Op::Add(e1, Src::Imm(node::SIZE as i32)));
            self.push(Op::Jmp(hloop));
        }
        // ---- node scan from node 0 (the array scan ran out): e0 = 0, e2 = the last index
        self.push(Op::Bind(hstart));
        self.push(Op::Mov(e0, 0));
        mask_of_node_count(self, e2);
        self.ld(e1, W::B8, rm(t, table::NODE as i32));
        // e0 = node index, e1 = its address, e2 = the last index
        self.push(Op::Bind(hloop));
        self.br(Cc::Gt, e0, Src::V(e2), hend);
        self.ld(7, W::B1, rm(e1, node::VAL_TT as i32));
        self.push(Op::And(7, Src::Imm(0x0F)));
        if mutants::active("tnext_inl_node_empty_skip") {
            self.push(Op::Jmp(hfound));
        }
        self.br(Cc::Ne, 7, Src::Imm(0), hfound);
        self.push(Op::Add(e0, Src::Imm(1)));
        self.push(Op::Add(e1, Src::Imm(node::SIZE as i32)));
        self.push(Op::Jmp(hloop));
        self.push(Op::Bind(hfound));
        self.ld(e2, W::B1, rm(e1, node::VAL_TT as i32));
        self.ld(7, W::B1, rm(e1, node::KEY_TT as i32));
        self.push(Op::ShlI(7, 8));
        self.push(Op::Or(7, Src::V(e2)));
        self.st(W::B8, area_m(exit_area::ARGS + 16), Src::V(7));
        self.ld(7, W::B8, rm(e1, node::KEY as i32));
        self.st(W::B8, area_m(exit_area::ARGS + 24), Src::V(7));
        self.ld(7, W::B8, rm(e1, node::VAL as i32));
        self.st(W::B8, area_m(exit_area::ARGS + 8), Src::V(7));
        // the hint: asize + j + 1
        self.ld(e2, W::B4, rm(t, table::ASIZE as i32));
        self.push(Op::Add(e2, Src::V(e0)));
        self.push(Op::Add(e2, Src::Imm(1)));
        self.push(Op::Mov(7, hint));
        self.st(W::B4, rm(7, 0), Src::V(e2));
        self.push(Op::Jmp(fin));
        // ---- the end of the traversal: nil
        self.push(Op::Bind(hend));
        for k in 1..4 {
            self.st(W::B8, area_m(exit_area::ARGS + 8 * k), Src::Imm(0));
        }
        self.push(Op::Bind(fin));
        self.push(Op::Lea(d, area_m(exit_area::ARGS + 8)));
        if !mutants::active("tnext_inl_spill_skip") {
            for &r in &spills {
                self.ld(r, W::B8, gm(r));
            }
        }
        self.push(Op::Jmp(done));
        self.push(Op::Bind(slow_r));
        for &r in &spills {
            self.ld(r, W::B8, gm(r));
        }
        self.push(Op::Bind(slow));
        Some(done)
    }

    /// `V7` = the type nibble (0 = nil) of the array slot `r + k` (0-based) of table `t` (`r` = the hint, so slot `r - 1` is the last one it
    /// covers); the slot must be inside the array.
    fn tlen_tag(&mut self, t: V, r: V, k: i32) {
        self.ld(7, W::B8, rm(t, table::ARRAY as i32));
        self.push(Op::Add(7, Src::V(r)));
        self.ld(7, W::B1, rm(7, table::ARRAY_TAG_BASE as i32 + k));
        self.push(Op::And(7, Src::Imm(0x0F)));
    }

    /// `array[0..4] = r`: the length hint of table `t` (`V7` clobbered).
    fn tlen_set_hint(&mut self, t: V, r: V) {
        if mutants::active("tlen_inline_hint_skip") {
            return;
        }
        self.ld(7, W::B8, rm(t, table::ARRAY as i32));
        self.st(W::B4, rm(7, table::LENHINT as i32), Src::V(r));
    }

    /// Section 111A-T (`tnewfast` bit 1): the inline form of `TNEW B 0` for a co-allocated size (`Heap::new_table_co`: a hash part of
    /// `2^(B-1)` <= 4 nodes, no array part), what [`tnew_core`] does when it allocates: the collector must stay idle after the allocation and
    /// the memory limit must hold (`Heap::jit_alloc_ok(bytes)`, read off the heap's cells: `stp == 0`, no stress mode, `total + virt + bytes <
    /// threshold`, `total + ext + bytes <= limit`), the block is popped off the pool's free list of its size class, `Mem::total` grows by
    /// the accounted bytes, the header (`next` = the old head of `allgc`, the current white, the "no metamethod" flags, `lsizenode`, the node
    /// pointer inside the block) and the empty nodes are stored and the table becomes the head of `allgc`. An empty free list, a stopped
    /// collector, a stress mode, a due collection or a limit failure fall through to the helper call (label `slow`), which decides as
    /// before. Writes `V7`, the destination and one more register that is saved and restored.
    #[cold]
    #[inline(never)]
    fn tnew_fast(&mut self, b: u32, c: u32, d: V) -> Option<L> {
        use rn_core::value::LUA_VTABLE;
        let cells = self.env.tnew_cells;
        let g = self.env.gc_cells;
        // 182AQ (`tnewfast` bit 2): `{a, b}` / `{a, b, c, d}` (an array part of 1..=4 slots, no hash part): the header and the array block
        // are two pops of the pool's free lists (`Heap::new_table_arr`)
        let arr = c != 0;
        if cells.free == 0
            || g.total == 0
            || b > 3
            || (arr && (self.env.tnew_fast & 4 == 0 || b != 0 || c > 4))
        {
            return None;
        }
        if mutants::active("tnewinl_never") {
            return None;
        }
        // `{}` (no hash part: the header alone, the shared dummy node) or a co-allocated hash part of `n` nodes
        let (ls, n, block) = if b == 0 {
            (0u8, 0usize, table::SIZE)
        } else {
            let ls = (b - 1) as u8;
            if ls >= cells.maxl {
                return None;
            }
            (ls, 1usize << ls, rn_core::table::co_block_bytes(ls))
        };
        let counted = rn_core::table::new_table_bytes(c, n as u32)? as i32;
        // the array block: capacity 4 for 1 and 2 slots (`arrcap`; 5.4 has no spare capacity), `9 * cap + 4` bytes, the pool class of its size
        // (MUTANT `tnewinl_arr_cap_exact`: the spare capacity of 1 and 2 slots is forgotten: the array pointer sits at the end of `c` slots)
        let acap = if c <= 2 && !cfg!(rustynail_lua54) && !mutants::active("tnewinl_arr_cap_exact")
        {
            4usize
        } else {
            c as usize
        };
        let head2 = (cells.free + 8 * (9 * acap + 4).div_ceil(16)) as u64;
        TNEW_INLINE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let head = (cells.free + 8 * (block / 16)) as u64;
        let rel = |a: usize| i32::try_from(a as i64 - g.stp as i64).ok();
        let (total, virt, ext, limit, thr, s1, s2) = (
            rel(g.total)?,
            rel(g.virt)?,
            rel(g.ext)?,
            rel(g.limit)?,
            rel(g.threshold)?,
            rel(g.stress)?,
            rel(g.stress_steps)?,
        );
        let r = (0..7u8).find(|&r| r != d)?;
        let m = spill_m(self.save_slot(self.saved.len()));
        let (slow, slow_r, done) = (self.label(), self.label(), self.label());
        self.st(W::B8, m, Src::V(r));
        // an empty free list: the helper (it carves a new block)
        self.push(Op::Mov(d, head));
        self.push(Op::BrM {
            cc: Cc::Eq,
            w: W::B8,
            m: rm(d, 0),
            imm: 0,
            to: slow_r,
        });
        if arr {
            // (a second block: in the same class the list needs two entries, behind the first)
            if head2 == head {
                self.ld(d, W::B8, rm(d, 0));
            } else {
                self.push(Op::Mov(d, head2));
            }
            self.push(Op::BrM {
                cc: Cc::Eq,
                w: W::B8,
                m: rm(d, 0),
                imm: 0,
                to: slow_r,
            });
        }
        self.push(Op::Mov(7, g.stp as u64));
        for off in [0, s1, s2] {
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: rm(7, off),
                imm: 0,
                to: slow_r,
            });
        }
        self.ld(r, W::B8, rm(7, total));
        // total + virt + bytes < threshold  (leave when threshold < total + virt + bytes + 1)
        // (MUTANT `tnewinl_no_gc_check`: the collector's threshold is not looked at)
        if !mutants::active("tnewinl_no_gc_check") {
            self.ld(d, W::B8, rm(7, virt));
            self.push(Op::Add(d, Src::V(r)));
            self.push(Op::Add(d, Src::Imm(counted + 1)));
            self.push(Op::BrMR {
                cc: Cc::Ult,
                m: rm(7, thr),
                src: d,
                to: slow_r,
            });
        }
        // total + ext + bytes <= limit  (leave when limit < total + ext + bytes)
        self.ld(d, W::B8, rm(7, ext));
        self.push(Op::Add(d, Src::V(r)));
        self.push(Op::Add(d, Src::Imm(counted)));
        self.push(Op::BrMR {
            cc: Cc::Ult,
            m: rm(7, limit),
            src: d,
            to: slow_r,
        });
        // nothing can fail from here on: account, pop, link, initialise
        // (MUTANT `tnewinl_count_skip`: the bytes are not accounted)
        if !mutants::active("tnewinl_count_skip") {
            self.push(Op::AddM {
                w: W::B8,
                m: rm(7, total),
                imm: counted,
            });
        }
        self.push(Op::Mov(7, head));
        self.ld(d, W::B8, rm(7, 0));
        self.ld(r, W::B8, rm(d, 0));
        self.st(W::B8, rm(7, 0), Src::V(r));
        self.push(Op::Mov(7, cells.allgc as u64));
        self.ld(r, W::B8, rm(7, 0));
        self.st(W::B8, rm(d, 0), Src::V(r));
        self.st(W::B8, rm(7, 0), Src::V(d));
        if arr {
            // the array block: popped off its list (parked in the new table's `array` word, it is placed below)
            self.push(Op::Mov(7, head2));
            self.ld(r, W::B8, rm(7, 0));
            self.st(W::B8, rm(d, table::ARRAY as i32), Src::V(r));
            self.ld(r, W::B8, rm(r, 0));
            self.st(W::B8, rm(7, 0), Src::V(r));
        }
        // the word behind `next`: tag, `marked` (the current white), `flags`, `lsizenode`, `asize` = 0
        const _: () = assert!(
            table::MARKED == 9
                && table::FLAGS == 10
                && table::LSIZENODE == 11
                && table::ASIZE == 12
        );
        self.push(Op::Mov(7, cells.white as u64));
        self.ld(r, W::B1, rm(7, 0));
        self.push(Op::ShlI(r, 8));
        self.push(Op::Or(
            r,
            Src::Imm(
                i32::from(LUA_VTABLE)
                    | i32::from(
                        rn_core::meta::MASKFLAGS | if n == 0 { table::BITDUMMY } else { 0 },
                    ) << 16
                    | i32::from(ls) << 24,
            ),
        ));
        self.st(W::B8, rm(d, 8), Src::V(r));
        let lf = rn_core::table::CO_HASH_OFF as i32;
        let noff = lf + rn_core::table::CO_SMALL_PREFIX as i32;
        if n == 0 {
            // (MUTANT `tnewinl_empty_node`: the empty table's node pointer is null instead of the dummy node)
            self.push(Op::Mov(
                r,
                if mutants::active("tnewinl_empty_node") {
                    0
                } else {
                    cells.dummy as u64
                },
            ));
        } else {
            self.push(Op::Lea(r, rm(d, noff)));
        }
        self.st(W::B8, rm(d, table::NODE as i32), Src::V(r));
        // 5.4: every hash part has a `lastfree` word in front of its nodes, born one past the last node
        if cfg!(rustynail_lua54) && n != 0 {
            self.push(Op::Lea(r, rm(d, noff + (n * node::SIZE) as i32)));
            self.st(W::B8, rm(d, lf), Src::V(r));
        }
        if arr {
            self.st(W::B4, rm(d, table::ASIZE as i32), Src::Imm(c as i32));
            // `array` = the end of the value slots; the length hint (`c / 2`), then the empty tags of the `c` slots
            self.ld(r, W::B8, rm(d, table::ARRAY as i32));
            self.push(Op::Lea(r, rm(r, (acap * 8) as i32)));
            self.st(W::B8, rm(d, table::ARRAY as i32), Src::V(r));
            // (MUTANT `tnewinl_arr_hint_skip`: the length hint keeps what the block held)
            if !mutants::active("tnewinl_arr_hint_skip") {
                self.st(
                    W::B4,
                    rm(r, table::LENHINT as i32),
                    Src::Imm(if cfg!(rustynail_lua54) { c } else { c / 2 } as i32),
                );
            }
            let ntag = c as usize;
            for k in 0..ntag {
                self.st(
                    W::B1,
                    rm(r, (table::ARRAY_TAG_BASE + k) as i32),
                    Src::Imm(i32::from(rn_core::value::LUA_VEMPTY)),
                );
            }
        } else {
            self.st(W::B8, rm(d, table::ARRAY as i32), Src::Imm(0));
        }
        self.st(W::B8, rm(d, table::METATABLE as i32), Src::Imm(0));
        self.st(W::B8, rm(d, table::METATABLE as i32 + 8), Src::Imm(0));
        // (MUTANT `tnewinl_node_stale`: the last node keeps what the block held)
        let ninit = n.saturating_sub(usize::from(mutants::active("tnewinl_node_stale")));
        for i in 0..ninit {
            let o = noff + (i * node::SIZE) as i32;
            self.st(W::B8, rm(d, o), Src::Imm(0));
            self.st(
                W::B8,
                rm(d, o + 8),
                Src::Imm(rn_core::table::NODE_EMPTY_W1 as i32),
            );
            self.st(W::B8, rm(d, o + 16), Src::Imm(0));
        }
        self.ld(r, W::B8, m);
        self.push(Op::Jmp(done));
        self.push(Op::Bind(slow_r));
        self.ld(r, W::B8, m);
        self.push(Op::Bind(slow));
        Some(done)
    }

    /// A1: the inline form of `setmetatable(t, mt)` (`lib_core`'s `SETMT` does the same in the helper): when the table `t` is white (the
    /// collector's barrier would do nothing), has no metatable (so no `__metatable` field to protect), and `mt` is a table whose cached
    /// "no `__gc`" bit is set (`luaC_checkfinalizer` would return at once) or the constant 0 (no metatable), the pointer is stored
    /// and `d` = 1; every other case falls through to the helper call that follows (label `slow` is bound at the end of this
    /// sequence). Returns the label the helper path must bind after it (`None`: no fast path for these operands). Only `V7` and `d`
    /// are used, `d` is written last.
    #[cold]
    #[inline(never)]
    fn setmt_fast(&mut self, ops: &[Loc], d: V) -> Option<L> {
        let Loc::G(t) = ops[0] else {
            return None;
        };
        let mt_bits = match ops[1] {
            Loc::G(_) => None,
            Loc::Const(r) => Some(self.kbits_of(r)),
            _ => return None,
        };
        let slow = self.label();
        let done = self.label();
        if mt_bits != Some(0) && !mutants::active("smi_gcbit_skip") {
            // `fast_tm(mt, Gc)` is `None` without a lookup only when the "absent" bit is cached
            match ops[1] {
                Loc::G(m) => self.ld(7, W::B1, rm(m, table::FLAGS as i32)),
                _ => {
                    self.push(Op::Mov(7, mt_bits.unwrap_or(0)));
                    self.ld(7, W::B1, rm(7, table::FLAGS as i32));
                }
            }
            self.push(Op::And(7, Src::Imm(1 << rn_core::meta::Tm::Gc as u8)));
            self.br(Cc::Eq, 7, Src::Imm(0), slow);
        }
        if !mutants::active("smi_black_skip") {
            self.ld(7, W::B1, rm(t, table::MARKED as i32));
            self.push(Op::And(7, Src::Imm(i32::from(BLACKBIT))));
            self.br(Cc::Ne, 7, Src::Imm(0), slow);
        }
        if !mutants::active("smi_old_skip") {
            self.ld(7, W::B8, rm(t, table::METATABLE as i32));
            self.br(Cc::Ne, 7, Src::Imm(0), slow);
        }
        match (ops[1], mt_bits) {
            (_, Some(0)) => {}
            (Loc::G(m), _) => self.st(W::B8, rm(t, table::METATABLE as i32), Src::V(m)),
            (_, Some(b)) => {
                self.push(Op::Mov(7, b));
                self.st(W::B8, rm(t, table::METATABLE as i32), Src::V(7));
            }
            _ => return None,
        }
        self.push(Op::Mov(d, 1));
        self.push(Op::Jmp(done));
        self.push(Op::Bind(slow));
        Some(done)
    }

    /// BUNDLE-D (`ccalls`): the inline form of the C-stack check `LIB CCALLS k` (`lib_core` answers `ccalls + k + CCALLS_MARGIN < LUAI_MAXCCALLS`): the thread's
    /// `nCcalls & 0xFFFF` is compared with `LUAI_MAXCCALLS - k - CCALLS_MARGIN`; below it the answer is 1 (a register move), otherwise the helper
    /// call (the slow path) answers, which also makes the guard behind it exit so the interpreter raises "C stack overflow" itself. Writes `V7` and the destination.
    /// Inline 1-byte fast path for `LIB IOWRITE` (1-byte short string) and `LIB IOWRITE_BYTE`
    /// (fused `io.write(string.char(b))`): appends 1 byte directly into `GlobalState::io_buf` when
    /// `io_buf_mode == 0` and `1 <= io_buf_len < IO_BUF_CAP` (zero C call, zero XMM/GPR spills).
    /// Falls through to `jit_tr_libd_iowrite*` when empty (validates `_IO_output` & arms the buffer),
    /// full (flushes), line/unbuffered, multi-byte string, or out-of-range byte.
    fn iowrite_fast(&mut self, ops: &[Loc], d: V, is_byte: bool) -> Option<L> {
        use rn_core::jit_hooks::global as glb;
        enum Payload {
            /// Register holding byte value (needs `<= 255` range check).
            ByteReg(V),
            /// Known compile-time byte (`0..=255`).
            ByteImm(u8),
            /// Register holding `LuaString*` short string (needs `shrlen == 1` check).
            ShrStrReg(V),
        }
        let payload = if is_byte {
            match ops[0] {
                Loc::G(b) => Payload::ByteReg(b),
                Loc::Const(kr) => {
                    let v = self.kbits_of(kr);
                    if v > 255 {
                        return None;
                    }
                    Payload::ByteImm(v as u8)
                }
                _ => return None,
            }
        } else {
            match ops[0] {
                Loc::G(s) => Payload::ShrStrReg(s),
                Loc::Const(kr) => {
                    let p = self.kbits_of(kr) as *const rn_core::string::LuaString;
                    if p.is_null() {
                        return None;
                    }
                    // SAFETY: `kr` is a live short-string constant rooted in this trace.
                    let bs = unsafe { rn_core::string::LuaString::short_bytes_raw(p) };
                    if bs.len() != 1 {
                        return None;
                    }
                    Payload::ByteImm(bs[0])
                }
                _ => return None,
            }
        };
        let arg_reg = match payload {
            Payload::ByteReg(r) | Payload::ShrStrReg(r) => Some(r),
            Payload::ByteImm(_) => None,
        };
        let (g_reg, spilled) = if arg_reg != Some(d) {
            (d, None)
        } else {
            let r = (0..7u8).find(|&r| Some(r) != arg_reg && r != d)?;
            let m = spill_m(self.save_slot(self.saved.len()));
            self.st(W::B8, m, Src::V(r));
            (r, Some(m))
        };
        let (slow_r, done) = (self.label(), self.label());
        match payload {
            Payload::ByteReg(b) => {
                self.br(Cc::Uge, b, Src::Imm(256), slow_r);
            }
            Payload::ShrStrReg(s) => {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: rm(s, rn_core::jit_layout::string::SHRLEN as i32),
                    imm: 1,
                    to: slow_r,
                });
            }
            Payload::ByteImm(_) => {}
        }
        self.ld(
            g_reg,
            W::B8,
            M {
                base: Base::Thread,
                off: thr::G as i32,
            },
        );
        self.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: rm(g_reg, glb::IO_BUF_MODE as i32),
            imm: 0,
            to: slow_r,
        });
        self.ld(7, W::B8, rm(g_reg, glb::IO_BUF_LEN as i32));
        self.br(Cc::Eq, 7, Src::Imm(0), slow_r);
        self.br(Cc::Uge, 7, Src::Imm(glb::IO_BUF_CAP as i32), slow_r);
        // --- Commit point (no branches below) ---
        match payload {
            Payload::ByteReg(b) => {
                self.push(Op::StI {
                    w: W::B1,
                    m: Mi {
                        base: g_reg,
                        idx: 7,
                        scale: 1,
                        off: glb::IO_BUF as i32,
                    },
                    src: Src::V(b),
                });
                self.push(Op::Add(7, Src::Imm(1)));
                self.st(W::B8, rm(g_reg, glb::IO_BUF_LEN as i32), Src::V(7));
            }
            Payload::ByteImm(b) => {
                self.push(Op::StI {
                    w: W::B1,
                    m: Mi {
                        base: g_reg,
                        idx: 7,
                        scale: 1,
                        off: glb::IO_BUF as i32,
                    },
                    src: Src::Imm(i32::from(b)),
                });
                self.push(Op::Add(7, Src::Imm(1)));
                self.st(W::B8, rm(g_reg, glb::IO_BUF_LEN as i32), Src::V(7));
            }
            Payload::ShrStrReg(s) => {
                self.push(Op::Add(7, Src::Imm(1)));
                self.st(W::B8, rm(g_reg, glb::IO_BUF_LEN as i32), Src::V(7));
                self.push(Op::Add(g_reg, Src::V(7)));
                self.ld(
                    7,
                    W::B1,
                    rm(s, rn_core::jit_layout::string::CONTENTS as i32),
                );
                self.st(W::B1, rm(g_reg, glb::IO_BUF as i32 - 1), Src::V(7));
            }
        }
        if let Some(m) = spilled {
            self.ld(g_reg, W::B8, m);
        }
        self.push(Op::Mov(d, 1));
        self.push(Op::Jmp(done));
        self.push(Op::Bind(slow_r));
        if let Some(m) = spilled {
            self.ld(g_reg, W::B8, m);
        }
        Some(done)
    }

    fn ccalls_fast(&mut self, ops: &[Loc], d: V) -> Option<L> {
        let Loc::Const(r) = ops[0] else {
            return None;
        };
        let k = self.kbits_of(r) as i64;
        let bound = i64::from(rn_core::state::LUAI_MAXCCALLS) - k - CCALLS_MARGIN as i64
            + i64::from(mutants::active("ccalls_inline_off_by_one"));
        if !(1..=i64::from(i32::MAX)).contains(&bound) {
            return None;
        }
        let (slow, done) = (self.label(), self.label());
        self.ld(
            7,
            W::B4,
            M {
                base: Base::Thread,
                off: thr::NCALLS as i32,
            },
        );
        self.push(Op::And(7, Src::Imm(0xffff)));
        self.br(Cc::Ge, 7, Src::Imm(bound as i32), slow);
        self.push(Op::Mov(d, 1));
        self.push(Op::Jmp(done));
        self.push(Op::Bind(slow));
        Some(done)
    }

    /// The inline form of `math.type(x)` for a number (`LIB TYPENAME` with the index 8 or 9): the result is one of the heap's two fixed
    /// strings, an embedded constant, behind the collector check every string push makes (`Heap::jit_alloc_ok(0)`, what the helper does):
    /// no collector step due at the interpreter's `check_gc` after the push, no memory limit failure. The check is read off the heap's
    /// cells inline (`stp == 0`, no stress mode, `total + virt < threshold`, `total + ext <= limit`); a stopped collector, or any
    /// state the inline check refuses, takes the helper call (the slow path), which answers 0 ("exit to the interpreter") exactly when
    /// the check fails. Writes `V7` and the destination (a scratch until the answer).
    fn typename_fast(&mut self, ops: &[Loc], d: V) -> Option<L> {
        let Loc::Const(kr) = ops[0] else {
            return None;
        };
        let k = self.kbits_of(kr);
        if k != 8 && k != 9 {
            return None;
        }
        let c = self.env.gc_cells;
        let name = self.env.num_names[(k == 9) as usize];
        if c.total == 0 || name == 0 {
            return None;
        }
        let rel = |a: usize| i32::try_from(a as i64 - c.stp as i64).ok();
        let (total, virt, ext, limit, thr, s1, s2) = (
            rel(c.total)?,
            rel(c.virt)?,
            rel(c.ext)?,
            rel(c.limit)?,
            rel(c.threshold)?,
            rel(c.stress)?,
            rel(c.stress_steps)?,
        );
        let (slow, done) = (self.label(), self.label());
        if !mutants::active("lib_no_gc_check") {
            self.push(Op::Mov(7, c.stp as u64));
            for off in [0, s1, s2] {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: rm(7, off),
                    imm: 0,
                    to: slow,
                });
            }
            // d = total + virt; the collector is idle when it is below the threshold
            self.ld(d, W::B8, rm(7, virt));
            self.push(Op::Ld {
                dst: 7,
                w: W::B8,
                m: rm(7, total),
            });
            self.push(Op::Add(d, Src::V(7)));
            self.push(Op::Mov(7, c.stp as u64));
            self.push(Op::Ld {
                dst: 7,
                w: W::B8,
                m: rm(7, thr),
            });
            self.br(Cc::Uge, d, Src::V(7), slow);
            // total + ext must not exceed the limit
            self.push(Op::Mov(7, c.stp as u64));
            self.ld(d, W::B8, rm(7, ext));
            self.push(Op::Ld {
                dst: 7,
                w: W::B8,
                m: rm(7, total),
            });
            self.push(Op::Add(d, Src::V(7)));
            self.push(Op::Mov(7, c.stp as u64));
            self.push(Op::Ld {
                dst: 7,
                w: W::B8,
                m: rm(7, limit),
            });
            self.br(Cc::Ult, 7, Src::V(d), slow);
        }
        self.push(Op::Mov(d, name));
        self.push(Op::Jmp(done));
        self.push(Op::Bind(slow));
        Some(done)
    }

    /// BUNDLE-H (`libcall` bit 2): the inline form of `type(v)` (`LIB TYPE`, `a` = the C closure, `b` = the constant type index `k`): when the closure's function
    /// is `type`'s the answer is the string in upvalue `k` (a load), anything else takes the helper call (the slow path). Writes `V7` and the destination
    /// (the second scratch until the answer; a register that is not the closure and is saved when the destination is the closure).
    fn type_fast(&mut self, ops: &[Loc], d: V) -> Option<L> {
        let (Loc::G(c), Loc::Const(kr)) = (ops[0], ops[1]) else {
            return None;
        };
        let k = self.kbits_of(kr) as i64;
        let tf = rn_core::jit_hooks::type_fn_addr();
        if !(0..9).contains(&k) || tf == 0 {
            return None;
        }
        let (r, spilled) = if d != c {
            (d, None)
        } else {
            let r = (0..7u8).find(|&r| r != c && r != d)?;
            let m = spill_m(self.save_slot(self.saved.len()));
            self.st(W::B8, m, Src::V(r));
            (r, Some(m))
        };
        let (slow, slow_r, done) = (self.label(), self.label(), self.label());
        self.ld(7, W::B8, rm(c, rn_core::jit_layout::cclosure::F as i32));
        self.push(Op::Mov(r, tf as u64));
        if !mutants::active("libk_type_fn_skip") {
            self.br(Cc::Ne, 7, Src::V(r), slow_r);
        }
        if let Some(m) = spilled {
            self.ld(r, W::B8, m);
        }
        // MUTANT `libk_type_index_off`: the neighbouring upvalue (the next type's name)
        let k = if mutants::active("libk_type_index_off") {
            k + 1
        } else {
            k
        };
        self.ld(
            d,
            W::B8,
            rm(
                c,
                (rn_core::jit_layout::cclosure::UPVALS as i64 + 16 * k + 8) as i32,
            ),
        );
        self.push(Op::Jmp(done));
        self.push(Op::Bind(slow_r));
        if let Some(m) = spilled {
            self.ld(r, W::B8, m);
        }
        self.push(Op::Bind(slow));
        Some(done)
    }

    /// BUNDLE-N (`randinl`): the inline form of `math.random()` (`RANDF`: the top 53 bits of the draw plus one) and `math.random(m [, n])` (`RANDOM`: `project(draw, up - low) + low` plus
    /// one), the same arithmetic as `jit_tr_lib_random` (`Rand::next_rand` / `Rand::project`: one xoshiro256** step on the four integer upvalues of the closure). The helper is the slow
    /// path and runs when nothing was changed: the closure's function is not `math.random`'s, an upvalue is not an integer (`debug.setupvalue`), the interval is empty, or it contains -1 (a
    /// draw of -1 cannot be carried by the result convention `value + 1 == 0`; this is checked on the bounds, before any state is written, so the generator changes exactly once per
    /// call, at the end of the draw). With constant bounds the checks and the mask of `project` are folded here and a failing check gives no inline form at all. The state words are
    /// read and written in the closure (`UPVALS + 16 k + 8`), the registers are four temporaries (`V7` and three that are neither operand nor destination, saved in the extension slots
    /// 2..4 and restored), the draw, the interval width and the mask go through the slots 5..7. The destination is written last.
    #[cold]
    #[inline(never)]
    fn random_fast(&mut self, ops: &[Loc], d: V, range: bool) -> Option<L> {
        use rn_core::jit_layout::cclosure;
        let Loc::G(c) = ops[0] else {
            return None;
        };
        let tf = rn_std::lib_math::jit_random_addr() as u64;
        // the bounds: a register, or a constant that folds the checks and the mask
        enum B {
            G(V),
            K(i64),
        }
        let bound = |l: Loc, cx: &Self| match l {
            Loc::G(r) => Some(B::G(r)),
            Loc::Const(k) => Some(B::K(cx.kbits_of(k) as i64)),
            _ => None,
        };
        let (lo, up) = if range {
            (bound(ops[1], self)?, bound(ops[2], self)?)
        } else {
            (B::K(0), B::K(0))
        };
        let stat = match (&lo, &up) {
            (B::K(l), B::K(u)) if range => {
                let empty = *l > *u && !mutants::active("randinl_empty_skip");
                let m1 = *l <= -1 && *u >= -1 && !mutants::active("randinl_m1_skip");
                if empty || m1 {
                    return None;
                }
                let n = (*u as u64).wrapping_sub(*l as u64);
                let mut lim = n;
                if !mutants::active("randinl_lim_off") {
                    for sh in [1u32, 2, 4, 8, 16, 32] {
                        lim |= lim >> sh;
                    }
                }
                Some((n, lim))
            }
            _ => None,
        };
        let mut used = vec![c, d];
        for b in [&lo, &up] {
            if let B::G(r) = b {
                used.push(*r);
            }
        }
        let mut tmp = (0..7u8).filter(|r| !used.contains(r));
        let (ra, rb, rc) = (tmp.next()?, tmp.next()?, tmp.next()?);
        let rd: V = 7;
        let slot = |cx: &Self, k: u16| spill_m(cx.ext_slot(k));
        let (s_res, s_n, s_lim) = (5u16, 6u16, 7u16);
        let up_m = |k: usize| rm(c, (cclosure::UPVALS + 16 * k + 8) as i32);
        let (slow_r, slow, done, top, fin) = (
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
        );
        for (k, r) in [ra, rb, rc].into_iter().enumerate() {
            self.st(W::B8, slot(self, 2 + k as u16), Src::V(r));
        }
        // the closure is `math.random` (its four upvalues are the generator)
        self.ld(rd, W::B8, rm(c, cclosure::F as i32));
        self.push(Op::Mov(ra, tf));
        // (no mutant for this one: from Lua every closure of another function has a non-integer upvalue, which the tag checks send to the helper too)
        self.br(Cc::Ne, rd, Src::V(ra), slow_r);
        // every state word is an integer (the helper reads anything else as 0 and would write integers back)
        if !mutants::active("randinl_tag_skip") {
            for k in 0..4 {
                self.ld(rd, W::B1, rm(c, (cclosure::UPVALS + 16 * k) as i32));
                self.br(Cc::Ne, rd, Src::Imm(i32::from(LUA_VNUMINT)), slow_r);
            }
        }
        if range && stat.is_none() {
            // run-time bounds: A = low, D = up; empty -> helper; low <= -1 <= up -> helper
            match lo {
                B::G(r) => self.push(Op::MovR(ra, r)),
                B::K(k) => self.push(Op::Mov(ra, k as u64)),
            }
            match up {
                B::G(r) => self.push(Op::MovR(rd, r)),
                B::K(k) => self.push(Op::Mov(rd, k as u64)),
            }
            if !mutants::active("randinl_empty_skip") {
                self.br(Cc::Gt, ra, Src::V(rd), slow_r);
            }
            if !mutants::active("randinl_m1_skip") {
                let ok = self.label();
                self.br(Cc::Gt, ra, Src::Imm(-1), ok);
                self.br(Cc::Lt, rd, Src::Imm(-1), ok);
                self.push(Op::Jmp(slow_r));
                self.push(Op::Bind(ok));
            }
            self.push(Op::Sub(rd, Src::V(ra)));
            self.st(W::B8, slot(self, s_n), Src::V(rd));
            self.push(Op::MovR(ra, rd));
            if !mutants::active("randinl_lim_off") {
                for sh in [1u8, 2, 4, 8, 16, 32] {
                    self.push(Op::MovR(rb, ra));
                    self.push(Op::ShrI(rb, sh));
                    self.push(Op::Or(ra, Src::V(rb)));
                }
            }
            self.st(W::B8, slot(self, s_lim), Src::V(ra));
        }
        self.push(Op::Bind(top));
        // res = rotl(s1 * 5, 7) * 9
        self.ld(ra, W::B8, up_m(1));
        self.push(Op::Mul(ra, Src::Imm(5)));
        self.push(Op::MovR(rb, ra));
        let rot = if mutants::active("randinl_rot_off") {
            8
        } else {
            7
        };
        self.push(Op::ShlI(rb, rot));
        self.push(Op::ShrI(ra, 64 - rot));
        self.push(Op::Or(ra, Src::V(rb)));
        self.push(Op::Mul(ra, Src::Imm(9)));
        self.st(W::B8, slot(self, s_res), Src::V(ra));
        // the state step: s0' = s0 ^ s3 ^ s1, s1' = s1 ^ s2 ^ s0, s2' = (s2 ^ s0) ^ (s1 << 17), s3' = rotl(s3 ^ s1, 45)
        self.ld(ra, W::B8, up_m(0));
        self.ld(rb, W::B8, up_m(1));
        self.ld(rc, W::B8, up_m(2));
        self.ld(rd, W::B8, up_m(3));
        self.push(Op::Xor(rc, Src::V(ra)));
        self.push(Op::Xor(rd, Src::V(rb)));
        self.push(Op::Xor(ra, Src::V(rd)));
        if !mutants::active("randinl_commit_skip") {
            self.st(W::B8, up_m(0), Src::V(ra));
        }
        self.push(Op::MovR(ra, rb));
        self.push(Op::ShlI(ra, 17));
        self.push(Op::Xor(ra, Src::V(rc)));
        self.st(W::B8, up_m(2), Src::V(ra));
        self.push(Op::Xor(rb, Src::V(rc)));
        self.st(W::B8, up_m(1), Src::V(rb));
        self.push(Op::MovR(ra, rd));
        let rot = if mutants::active("randinl_s3_rot_off") {
            44
        } else {
            45
        };
        self.push(Op::ShlI(rd, rot));
        self.push(Op::ShrI(ra, 64 - rot));
        self.push(Op::Or(rd, Src::V(ra)));
        self.st(W::B8, up_m(3), Src::V(rd));
        self.ld(ra, W::B8, slot(self, s_res));
        if range {
            // project: ran &= lim; accept when ran <= n (unsigned), else draw again
            match stat {
                Some((n, lim)) => {
                    self.push(Op::Mov(rb, lim));
                    self.push(Op::And(ra, Src::V(rb)));
                    self.push(Op::Mov(rb, n));
                }
                None => {
                    self.ld(rb, W::B8, slot(self, s_lim));
                    self.push(Op::And(ra, Src::V(rb)));
                    self.ld(rb, W::B8, slot(self, s_n));
                }
            }
            if !mutants::active("randinl_retry_skip") {
                self.br(Cc::Uge, rb, Src::V(ra), done);
                self.push(Op::Jmp(top));
            }
            self.push(Op::Bind(done));
            // + low + 1
            match lo {
                B::G(r) => {
                    self.push(Op::Add(ra, Src::V(r)));
                    self.push(Op::Add(ra, Src::Imm(1)));
                }
                B::K(k) => {
                    self.push(Op::Mov(rb, (k as u64).wrapping_add(1)));
                    self.push(Op::Add(ra, Src::V(rb)));
                }
            }
        } else {
            // the top 53 bits plus one
            let sh = if mutants::active("randinl_float_shift") {
                10
            } else {
                11
            };
            self.push(Op::ShrI(ra, sh));
            self.push(Op::Add(ra, Src::Imm(1)));
        }
        self.push(Op::MovR(d, ra));
        for (k, r) in [ra, rb, rc].into_iter().enumerate() {
            if k == 1 && mutants::active("randinl_restore_skip") {
                continue;
            }
            self.ld(r, W::B8, slot(self, 2 + k as u16));
        }
        self.push(Op::Jmp(fin));
        self.push(Op::Bind(slow_r));
        for (k, r) in [ra, rb, rc].into_iter().enumerate() {
            self.ld(r, W::B8, slot(self, 2 + k as u16));
        }
        self.push(Op::Bind(slow));
        Some(fin)
    }

    /// Wave 5B: inline fast path for 1-byte `string.sub(s, k, k)` when GC is quiet: checks GC debt,
    /// bounds `1 <= k <= #s`, loads the byte, and indexes the fixed `Heap::onebyte` table directly.
    fn sub_1byte_fast(&mut self, i: usize, ops: &[Loc], d: V, gc_exit: Option<L>) -> Option<L> {
        let g = self.env.gc_cells;
        if self.env.onebyte == 0
            || g.total == 0
            || self.env.alloc != jit_tr_alloc as *const () as usize as u64
            || mutants::active("sub_start_off")
            || mutants::active("lib_no_gc_check")
            || mutants::active("lib_kind_skip")
        {
            return None;
        }
        let Loc::G(s) = ops[0] else {
            return None;
        };
        let k_reg = match ops[1] {
            Loc::G(k) => Some(k),
            Loc::Const(c) => {
                if (self.kbits_of(c) as i64) < 1 {
                    return None;
                }
                None
            }
            _ => return None,
        };
        let rel = |a: usize| i32::try_from(a as i64 - g.stp as i64).ok();
        let (total, virt, ext, limit, thr, s1, s2) = (
            rel(g.total)?,
            rel(g.virt)?,
            rel(g.ext)?,
            rel(g.limit)?,
            rel(g.threshold)?,
            rel(g.stress)?,
            rel(g.stress_steps)?,
        );
        let budget = self.env.budget_reg.unwrap_or(255);
        let kv = k_reg.unwrap_or(255);
        let r = (0..7u8).find(|&x| x != d && x != s && x != kv && x != budget)?;
        let (r2, spill_r2) = if d != s && d != kv {
            (d, false)
        } else {
            let x = (0..7u8).find(|&x| x != d && x != s && x != kv && x != budget && x != r)?;
            (x, true)
        };
        let is_long = self.ir.ty_of(self.ir.ins[i].a) == Ty::LngStr;
        let m1 = spill_m(self.save_slot(self.saved.len()));
        let m2 = spill_m(self.save_slot(self.saved.len() + 1));
        let (slow_r, done) = (self.label(), self.label());
        let gc_fail = gc_exit.map(|_| self.label());
        let on_gc = gc_fail.unwrap_or(slow_r);
        self.st(W::B8, m1, Src::V(r));
        if spill_r2 {
            self.st(W::B8, m2, Src::V(r2));
        }
        // GC quiet & headroom check (0 extra bytes: onebyte strings are pre-allocated and fixed).
        // `stp != 0` keeps `slow_r` because `jit_alloc_ok(0)` still succeeds while GC is stopped.
        self.push(Op::Mov(7, g.stp as u64));
        self.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: rm(7, 0),
            imm: 0,
            to: slow_r,
        });
        for off in [s1, s2] {
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: rm(7, off),
                imm: 0,
                to: on_gc,
            });
        }
        self.ld(r, W::B8, rm(7, total));
        self.ld(r2, W::B8, rm(7, virt));
        self.push(Op::Add(r2, Src::V(r)));
        self.push(Op::Add(r2, Src::Imm(1)));
        self.push(Op::BrMR {
            cc: Cc::Ult,
            m: rm(7, thr),
            src: r2,
            to: on_gc,
        });
        self.ld(r2, W::B8, rm(7, ext));
        self.push(Op::Add(r2, Src::V(r)));
        self.push(Op::BrMR {
            cc: Cc::Ult,
            m: rm(7, limit),
            src: r2,
            to: on_gc,
        });
        // String length (inline long strings only; external long strings fall back to helper)
        if is_long {
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: rm(s, rn_core::jit_layout::string::SHRLEN as i32),
                imm: 0xFF,
                to: slow_r,
            });
            self.ld(r2, W::B8, rm(s, rn_core::jit_layout::string::LNGLEN as i32));
        } else {
            self.ld(r2, W::B1, rm(s, rn_core::jit_layout::string::SHRLEN as i32));
        }
        // idx0 = k - 1; unsigned compare catches k <= 0 and k > len
        match ops[1] {
            Loc::G(k) => {
                self.push(Op::MovR(r, k));
                self.push(Op::Sub(r, Src::Imm(1)));
            }
            Loc::Const(c) => {
                let iv = self.kbits_of(c) as i64;
                self.push(Op::Mov(r, (iv - 1) as u64));
            }
            _ => unreachable!(),
        }
        self.br(Cc::Uge, r, Src::V(r2), slow_r);
        self.push(Op::Add(r, Src::V(s)));
        self.ld(
            r,
            W::B1,
            rm(r, rn_core::jit_layout::string::CONTENTS as i32),
        );
        self.push(Op::ShlI(r, 3));
        self.push(Op::Mov(7, self.env.onebyte as u64));
        self.push(Op::Add(7, Src::V(r)));
        if spill_r2 {
            self.ld(r2, W::B8, m2);
        }
        self.ld(r, W::B8, m1);
        self.ld(d, W::B8, rm(7, 0));
        self.push(Op::Jmp(done));
        if let (Some(gf), Some(ge)) = (gc_fail, gc_exit) {
            self.push(Op::Bind(gf));
            if spill_r2 {
                self.ld(r2, W::B8, m2);
            }
            self.ld(r, W::B8, m1);
            // the guard's exit restores from the state behind this instruction: the reloads placed after it and in front of the
            // guard run on this path too
            let (after, before) = if self.fal.ins.is_empty() {
                (self.al.post(i).to_vec(), self.al.pre(i + 1).to_vec())
            } else {
                (
                    self.fal.reloads_of(i, true),
                    self.fal.reloads_of(i + 1, false),
                )
            };
            for x in after.iter().chain(&before) {
                self.reload(x);
            }
            self.push(Op::Jmp(ge));
        }
        self.push(Op::Bind(slow_r));
        if spill_r2 {
            self.ld(r2, W::B8, m2);
        }
        self.ld(r, W::B8, m1);
        Some(done)
    }

    /// F2: the inline form of `string.byte(s, i)` (`lib_core`'s `BYTE` does the same in the helper): for `1 <= i <= #s` (and a long string
    /// whose bytes are inline) the result is the byte plus one, a load; anything else takes the helper call (the slow path), which also
    /// answers 0 for "no result". Only `V7` and the destination are written, the destination last.
    fn byte_fast(&mut self, ops: &[Loc], d: V, long: bool) -> Option<L> {
        let Loc::G(s) = ops[0] else {
            return None;
        };
        let slow = self.label();
        let done = self.label();
        let data = rn_core::jit_layout::string::CONTENTS as i32;
        // the constant index form needs `1 <= k` and an offset that fits a displacement
        if let Loc::Const(r) = ops[1] {
            let k = self.kbits_of(r) as i64;
            if k < 1 || k > i64::from(i32::MAX) / 2 {
                return None;
            }
        }
        // `ext`: long strings with external bytes (`shrlen` -2 `LSTRFIX`, -3 `LSTRMEM`: a big `table.concat` / `string.rep` result
        // handed over without a copy) keep a pointer to their bytes at the contents offset; the regular (-1) and library-buffer (-4)
        // long strings keep the bytes there. Short strings are always inline.
        let ext = if long && self.env.f2_byte_ext {
            Some(self.label())
        } else {
            None
        };
        if long {
            self.ld(7, W::B1, rm(s, rn_core::jit_layout::string::SHRLEN as i32));
            if let Some(ext) = ext {
                let inl = self.label();
                self.br(Cc::Eq, 7, Src::Imm(0xFF), inl);
                self.br(Cc::Eq, 7, Src::Imm(0xFC), inl);
                self.br(Cc::Eq, 7, Src::Imm(0xFE), ext);
                self.br(Cc::Ne, 7, Src::Imm(0xFD), slow);
                self.push(Op::Jmp(ext));
                self.push(Op::Bind(inl));
            } else {
                // inline long strings only (`shrlen == -1`); an external buffer takes the helper
                self.br(Cc::Ne, 7, Src::Imm(0xFF), slow);
            }
            self.ld(7, W::B8, rm(s, rn_core::jit_layout::string::LNGLEN as i32));
        } else {
            self.ld(7, W::B1, rm(s, rn_core::jit_layout::string::SHRLEN as i32));
        }
        // the bound checks against the length in V7, then the load from `base + i - 1` (`base` = the object for inline bytes, the
        // pointer at the contents offset for external ones: then the displacement is relative to the bytes, not to the header)
        let emit = |me: &mut Self, external: bool| {
            match ops[1] {
                Loc::G(i) => {
                    me.br(Cc::Lt, i, Src::Imm(1), slow);
                    if !mutants::active("byte_inline_len_skip") {
                        me.br(Cc::Lt, 7, Src::V(i), slow);
                    }
                    let base = if external {
                        me.ld(7, W::B8, rm(s, data));
                        0
                    } else {
                        me.push(Op::MovR(7, s));
                        data
                    };
                    me.push(Op::Add(7, Src::V(i)));
                    let off = if mutants::active("byte_inline_off_by_one") {
                        base
                    } else {
                        base - 1
                    };
                    me.ld(d, W::B1, rm(7, off));
                }
                Loc::Const(r) => {
                    let k = me.kbits_of(r) as i32;
                    if !mutants::active("byte_inline_len_skip") {
                        me.br(Cc::Lt, 7, Src::Imm(k), slow);
                    }
                    let (reg, base) = if external {
                        me.ld(7, W::B8, rm(s, data));
                        (7, 0)
                    } else {
                        (s, data)
                    };
                    let off = if mutants::active("byte_inline_off_by_one") {
                        base + k
                    } else {
                        base + k - 1
                    };
                    me.ld(d, W::B1, rm(reg, off));
                }
                _ => unreachable!(),
            }
            me.push(Op::Add(d, Src::Imm(1)));
            me.push(Op::Jmp(done));
        };
        if !matches!(ops[1], Loc::G(_) | Loc::Const(_)) {
            return None;
        }
        emit(self, false);
        if let Some(ext) = ext {
            self.push(Op::Bind(ext));
            self.ld(7, W::B8, rm(s, rn_core::jit_layout::string::LNGLEN as i32));
            // MUTANT `bytext_inline_read`: the bytes of an external string are read behind the header (where its pointer is)
            emit(self, !mutants::active("bytext_inline_read"));
        }
        self.push(Op::Bind(slow));
        Some(done)
    }

    /// Section 110.2 (`strtoinl`): the inline form of `tonumber(s)` (`STRTO` in tonumber mode) for a short string of 1..9 decimal digits and
    /// nothing else: the integer goes to the pseudo node (`args[1]` value, `args[2]` the integer tag, `args[3]` 0, as the helper leaves
    /// them) and the destination is its address. An empty string, a longer one, or any byte that is not a digit (a sign, a blank, `x`, `.`,
    /// `e`, an embedded NUL) takes the helper call, the slow path, which is exact for every string. Nine digits cannot overflow.
    /// Writes `V7`, the destination and two more registers (saved in save slots when they are not the destination).
    fn strto_fast(&mut self, ops: &[Loc], d: V) -> Option<L> {
        const DIGITS: u64 = 9;
        let Loc::G(s) = ops[0] else {
            return None;
        };
        let acc = if d != s {
            d
        } else {
            (0..7u8).find(|&r| r != s)?
        };
        let len = (0..7u8).find(|&r| r != s && r != acc)?;
        let mut spills = Vec::new();
        for (k, r) in [acc, len].into_iter().filter(|&r| r != d).enumerate() {
            let m = spill_m(self.save_slot(self.saved.len() + k));
            self.st(W::B8, m, Src::V(r));
            spills.push((r, m));
        }
        let (slow, done, fin) = (self.label(), self.label(), self.label());
        let data = rn_core::jit_layout::string::CONTENTS as i32;
        self.ld(
            len,
            W::B1,
            rm(s, rn_core::jit_layout::string::SHRLEN as i32),
        );
        self.br(Cc::Eq, len, Src::Imm(0), slow);
        // (MUTANT `strtoinl_long_ok`: a tenth digit is ignored: the value of the first nine)
        if !mutants::active("strtoinl_long_ok") {
            self.br(Cc::Uge, len, Src::Imm(DIGITS as i32 + 1), slow);
        }
        self.push(Op::Mov(acc, 0));
        for k in 0..DIGITS {
            if k != 0 {
                self.br(Cc::Eq, len, Src::Imm(k as i32), fin);
            }
            self.ld(7, W::B1, rm(s, data + k as i32));
            self.push(Op::Sub(7, Src::Imm(i32::from(b'0'))));
            // (MUTANT `strtoinl_digit_any`: bytes up to `0` + 15 pass as digits)
            let bound = if mutants::active("strtoinl_digit_any") {
                16
            } else {
                10
            };
            self.br(Cc::Uge, 7, Src::Imm(bound), slow);
            if k != 0 {
                self.push(Op::Mul(acc, Src::Imm(10)));
            }
            self.push(Op::Add(acc, Src::V(7)));
        }
        self.push(Op::Bind(fin));
        self.st(W::B8, area_m(exit_area::ARGS + 8), Src::V(acc));
        self.push(Op::Mov(7, u64::from(rn_core::value::LUA_VNUMINT)));
        self.st(W::B8, area_m(exit_area::ARGS + 16), Src::V(7));
        self.push(Op::Mov(7, 0));
        self.st(W::B8, area_m(exit_area::ARGS + 24), Src::V(7));
        for &(r, m) in &spills {
            self.ld(r, W::B8, m);
        }
        self.push(Op::Lea(d, area_m(exit_area::ARGS + 8)));
        self.push(Op::Jmp(done));
        self.push(Op::Bind(slow));
        for &(r, m) in &spills {
            self.ld(r, W::B8, m);
        }
        Some(done)
    }

    /// Section 111A-L (`streqx`): is the `LIB STREQ` at `i` (two long strings) followed by exactly its two guards (`NE %i, 0`: the helper
    /// answered; `EQ %i, k`: the recorded outcome, `k` = 2 equal / 1 unequal) and used by nothing else (no later instruction, no snapshot)?
    /// Then the inline outcomes need no value: `Some(k)`. A pure function of the IR and the options (the guard's emission asks it too).
    /// Section 110.3 / 163V: is the `LIB BYTE` at `i` assembled as the one unchecked load (a pure range byte of a short string, the string in a register, the
    /// position in a register or, with `bytenopush` bit 1, a constant that fits the displacement)?
    fn pure_byte_inline(&self, i: usize) -> bool {
        let ins = self.ir.ins[i];
        if !(ins.op == TOp::Lib
            && ins.aux & 0xFF == lib::BYTE
            && self.env.byte_pure
            && ins.flags & super::ir::F_PUREB != 0
            && self.ir.ty_of(ins.a) == Ty::ShrStr)
        {
            return false;
        }
        let ops = self.ops(i);
        let data = rn_core::jit_layout::string::CONTENTS as i64;
        matches!(ops[0], Loc::G(_))
            && match ops[1] {
                Loc::G(_) => true,
                Loc::Const(r) => {
                    self.env.byte_pure_x & 1 != 0
                        && fits((self.kbits_of(r) as i64).wrapping_add(data)).is_some()
                        && fits((self.kbits_of(r) as i64).wrapping_add(data - 1)).is_some()
                }
                _ => false,
            }
    }

    /// Section 163V (`bytenopush` bit 2): is the `LIB BYTE` at `i` (a pure range byte of a short string in a register) answered without the `+ 1`? Its only
    /// user is an integer `ADD #-1` (the recorder's `byte - 1`) and no snapshot names the byte itself: the `ADD` then moves the register. A function of the
    /// IR alone (a fused body is assembled from its last instruction to its first: the allocation of the other end is not known yet); the `LIB` refuses to
    /// assemble (`Unsupported`) when its operands do not allow the one-load form ([`Cx::pure_byte_inline`]).
    fn byte_unbiased(&self, i: usize) -> bool {
        if self.env.byte_pure_x & 2 == 0 || !self.env.byte_pure {
            return false;
        }
        let ir = self.ir;
        let l = ir.ins[i];
        if l.op != TOp::Lib
            || l.aux & 0xFF != lib::BYTE
            || l.flags & super::ir::F_PUREB == 0
            || ir.ty_of(l.a) != Ty::ShrStr
            || l.a < REF_BIAS
        {
            return false;
        }
        let me = REF_BIAS + i as Ref;
        let mut users = 0;
        for x in &ir.ins[i + 1..] {
            let (ra, rb) = x.op.ref_operands();
            if (ra && x.a == me) || (rb && x.b == me) || x.third() == Some(me) {
                if !(x.op == TOp::Add
                    && x.t == Ty::Int
                    && x.a == me
                    && ir.as_int(x.b) == Some(-1)
                    && x.flags & (F_GUARD | super::ir::F_PHI) == 0)
                {
                    return false;
                }
                users += 1;
            }
        }
        users == 1 && !ir.snapmap.iter().any(|e| e.r == me)
    }

    /// Section 163V: is the `ADD` at `i` the `byte - 1` of an unbiased `LIB BYTE` (a move)?
    fn is_unbias_add(&self, i: usize) -> bool {
        let x = self.ir.ins[i];
        if x.op != TOp::Add
            || x.t != Ty::Int
            || self.ir.as_int(x.b) != Some(-1)
            || x.a < REF_BIAS
            || mutants::active("byteunb_lib_only")
        {
            return false;
        }
        let j = usize::from(x.a - REF_BIAS);
        j < i && self.byte_unbiased(j)
    }

    fn streq_fusable(&self, i: usize) -> Option<i64> {
        if self.env.libx & 1 == 0 || mutants::active("streqx_never") {
            return None;
        }
        let ir = self.ir;
        let n = ir.ins.len();
        if i + 3 >= n {
            return None;
        }
        let l = ir.ins[i];
        if l.op != TOp::Lib
            || l.aux & 0xFF != lib::STREQ
            || !self.env.f2_byte
            || ir.ty_of(l.a) != Ty::LngStr
            || ir.ty_of(l.b) != Ty::LngStr
        {
            return None;
        }
        let me = REF_BIAS + i as Ref;
        let (g0, g1) = (ir.ins[i + 1], ir.ins[i + 2]);
        if !(g0.op == TOp::Ne
            && g0.flags & F_GUARD != 0
            && g0.a == me
            && ir.as_int(g0.b) == Some(0))
        {
            return None;
        }
        let want = ir.as_int(g1.b).filter(|k| *k == 1 || *k == 2)?;
        if !(g1.op == TOp::Eq && g1.flags & F_GUARD != 0 && g1.a == me) {
            return None;
        }
        // no other user
        for x in &ir.ins[i + 3..] {
            let (ra, rb) = x.op.ref_operands();
            if (ra && x.a == me) || (rb && x.b == me) || x.third() == Some(me) {
                return None;
            }
        }
        if ir.snapmap.iter().any(|e| e.r == me) {
            return None;
        }
        Some(want)
    }

    /// Section 111A-L (`streqx`): does the allocator do nothing between the compare at `i` and the end of its outcome guard that the inline
    /// paths (which jump over the two guards) would miss? No spill store of the unused result, nothing around the first guard, no
    /// reload in front of the second. (The reloads behind the compare itself are replayed on the inline paths, see [`Cx::streq_fused`].)
    /// Only asked when the compare is assembled: the guard's own emission binds the label whenever the IR has the shape.
    fn streq_alloc_ok(&self, i: usize) -> bool {
        let (a0, a1, a2) = (self.ia(i), self.ia(i + 1), self.ia(i + 2));
        !a0.has_stores() && !a1.has_pre() && !a1.has_post() && !a1.has_stores() && !a2.has_pre()
    }

    /// Section 111A-L (`streqx`): the label behind the outcome guard of the fused compare at `i`.
    fn streq_cont_label(&mut self, i: usize) -> L {
        if let Some(&(_, l)) = self.streq_cont.iter().find(|x| x.0 == i) {
            return l;
        }
        let l = self.label();
        self.streq_cont.push((i, l));
        l
    }

    /// Section 111A-L (`streqx`): [`Cx::streq_fast`] fused with the outcome guard `EQ %i, want` two instructions later: an inline answer that
    /// is the recorded one jumps behind that guard, the other one to the guard's exit; nothing writes the destination on those paths. The
    /// two kind bytes (`shrlen == -1`: inline long strings) are tested with one compare (`a & b == 0xFF` only when both are), the length
    /// and the last eight bytes are compared without the address arithmetic. Everything else (equal tails, an external buffer) takes the
    /// helper call and the two guards as before. (MUTANT `streqx_len_diff_eq`: different lengths count as equal; `streqx_tail_ne_eq`:
    /// different tails count as equal; `streqx_ptr_eq_ne`: the same object counts as unequal.)
    fn streq_fused(
        &mut self,
        i: usize,
        ops: &[Loc],
        d: V,
        want: i64,
    ) -> Result<Option<L>, AsmError> {
        let (Loc::G(s), Loc::G(t)) = (ops[0], ops[1]) else {
            return Ok(None);
        };
        let (r, spilled) = if d != s && d != t {
            (d, None)
        } else {
            let Some(r) = (0..7u8).find(|&r| r != s && r != t && r != d) else {
                return Ok(None);
            };
            let m = spill_m(self.save_slot(self.saved.len()));
            self.st(W::B8, m, Src::V(r));
            (r, Some(m))
        };
        let cont = self.streq_cont_label(i);
        let x = self.guard_label(i + 2)?;
        super::ir::STREQ_FUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // where the two inline answers go (a spilled scratch register gets its value back on the way)
        let (eq_to, ne_to) = if want == 2 { (cont, x) } else { (x, cont) };
        let (eq_to, ne_to) = if mutants::active("streqx_ptr_eq_ne") {
            (ne_to, ne_to)
        } else {
            (eq_to, ne_to)
        };
        let (slow, slow_r, done, eql, ne) = (
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
        );
        // the reloads the allocator placed behind the compare (values that take a register an operand frees): the inline paths run them too
        let post: Vec<super::ra::Reload> = if self.fal.ins.is_empty() {
            self.al.post(i).to_vec()
        } else {
            self.fal.reloads_of(i, true)
        };
        let fix = spilled.is_some() || !post.is_empty();
        let (eq_l, ne_l) = if fix { (eql, ne) } else { (eq_to, ne_to) };
        let data = rn_core::jit_layout::string::CONTENTS as i32;
        self.br(Cc::Eq, s, Src::V(t), eq_l);
        // section 120D (S3, `lfp`): two fingerprinted long strings (`shrlen` 0xFF, `extra` 2) with different fingerprints are different:
        // decided from the headers (the tails stay unread). (MUTANT `lfp_inline_eq`: different fingerprints count as equal.)
        if rn_core::string::lfp_on() {
            use rn_core::jit_layout::string::{EXTRA, SHORT_HASH};
            let past = self.label();
            for x in [s, t] {
                self.push(Op::BrM16 {
                    cc: Cc::Ne,
                    m: rm(x, EXTRA as i32),
                    imm: 0xFF02,
                    to: past,
                });
            }
            self.ld(7, W::B4, rm(s, SHORT_HASH as i32));
            self.ld(r, W::B4, rm(t, SHORT_HASH as i32));
            self.br(
                Cc::Ne,
                7,
                Src::V(r),
                if mutants::active("lfp_inline_eq") {
                    eq_l
                } else {
                    ne_l
                },
            );
            self.push(Op::Bind(past));
        }
        // inline long strings only: both `shrlen` bytes are 0xFF
        self.ld(7, W::B1, rm(s, rn_core::jit_layout::string::SHRLEN as i32));
        self.ld(r, W::B1, rm(t, rn_core::jit_layout::string::SHRLEN as i32));
        self.push(Op::And(7, Src::V(r)));
        self.br(Cc::Ne, 7, Src::Imm(0xFF), slow_r);
        self.ld(r, W::B8, rm(s, rn_core::jit_layout::string::LNGLEN as i32));
        self.push(Op::BrMR {
            cc: Cc::Ne,
            m: rm(t, rn_core::jit_layout::string::LNGLEN as i32),
            src: r,
            to: if mutants::active("streqx_len_diff_eq") {
                eq_l
            } else {
                ne_l
            },
        });
        // (a string of fewer than eight bytes has header bytes in the window: the helper)
        self.br(Cc::Lt, r, Src::Imm(8), slow_r);
        self.push(Op::LdI {
            dst: 7,
            w: W::B8,
            m: Mi {
                base: s,
                idx: r,
                scale: 1,
                off: data - 8,
            },
        });
        self.push(Op::LdI {
            dst: r,
            w: W::B8,
            m: Mi {
                base: t,
                idx: r,
                scale: 1,
                off: data - 8,
            },
        });
        self.br(
            Cc::Ne,
            7,
            Src::V(r),
            if mutants::active("streqx_tail_ne_eq") {
                eq_l
            } else {
                ne_l
            },
        );
        self.push(Op::Jmp(slow_r));
        if fix {
            for (l, to) in [(eql, eq_to), (ne, ne_to)] {
                self.push(Op::Bind(l));
                if let Some(m) = spilled {
                    self.ld(r, W::B8, m);
                }
                for x in &post {
                    self.reload(x);
                }
                self.push(Op::Jmp(to));
            }
        } else {
            // (the labels are unused: bound so that the program has no dangling label)
            self.push(Op::Bind(eql));
            self.push(Op::Bind(ne));
        }
        // the helper call: the scratch register (when it is not the destination) gets its value back first
        self.push(Op::Bind(slow_r));
        if let Some(m) = spilled {
            self.ld(r, W::B8, m);
        }
        self.push(Op::Bind(slow));
        Ok(Some(done))
    }

    /// BUNDLE-G1: the inline form of `a == b` of two long strings (`lib_core`'s `STREQ` does the full compare in the helper): the same
    /// object is equal; two inline long strings of different lengths are unequal; two of the same length whose last eight bytes differ
    /// are unequal (a difference is usually at the end of strings that share a prefix); everything else (equal tails, an external
    /// buffer, a short string) takes the helper call, the slow path. Writes `V7` and the destination (a scratch until the answer, so it
    /// must differ from both operand registers), which is 2 (equal) or 1 (unequal) as the helper's answer.
    fn streq_fast(&mut self, ops: &[Loc], d: V) -> Option<L> {
        let (Loc::G(s), Loc::G(t)) = (ops[0], ops[1]) else {
            return None;
        };
        // the second scratch register: the destination, unless it is one of the operands (the allocator reuses the register of a dying
        // operand, the usual case: both strings were loaded just before); then a register that is neither, saved in a save slot
        let (r, spilled) = if d != s && d != t {
            (d, None)
        } else {
            let r = (0..7u8).find(|&r| r != s && r != t && r != d)?;
            let m = spill_m(self.save_slot(self.saved.len()));
            self.st(W::B8, m, Src::V(r));
            (r, Some(m))
        };
        let (slow, slow_r, done, eql, ne) = (
            self.label(),
            self.label(),
            self.label(),
            self.label(),
            self.label(),
        );
        let data = rn_core::jit_layout::string::CONTENTS as i32;
        self.br(Cc::Eq, s, Src::V(t), eql);
        // inline long strings only (`shrlen == -1`)
        self.ld(7, W::B1, rm(s, rn_core::jit_layout::string::SHRLEN as i32));
        self.br(Cc::Ne, 7, Src::Imm(0xFF), slow);
        self.ld(7, W::B1, rm(t, rn_core::jit_layout::string::SHRLEN as i32));
        self.br(Cc::Ne, 7, Src::Imm(0xFF), slow);
        self.ld(r, W::B8, rm(s, rn_core::jit_layout::string::LNGLEN as i32));
        self.ld(7, W::B8, rm(t, rn_core::jit_layout::string::LNGLEN as i32));
        self.br(
            Cc::Ne,
            r,
            Src::V(7),
            if mutants::active("streq_inline_len_diff_eq") {
                eql
            } else {
                ne
            },
        );
        // a long string has more than 40 bytes: the eight-byte read at the end is inside the contents
        self.br(Cc::Lt, r, Src::Imm(8), slow_r);
        self.push(Op::MovR(7, r));
        self.push(Op::Add(7, Src::V(s)));
        self.ld(7, W::B8, rm(7, data - 8));
        self.push(Op::Add(r, Src::V(t)));
        self.ld(r, W::B8, rm(r, data - 8));
        self.br(
            Cc::Ne,
            7,
            Src::V(r),
            if mutants::active("streq_inline_tail_ne_eq") {
                eql
            } else {
                ne
            },
        );
        if mutants::active("streq_inline_tail_eq") {
            self.push(Op::Jmp(eql));
        } else {
            self.push(Op::Jmp(slow_r));
        }
        self.push(Op::Bind(eql));
        if let Some(m) = spilled {
            self.ld(r, W::B8, m);
        }
        self.push(Op::Mov(d, 2));
        self.push(Op::Jmp(done));
        self.push(Op::Bind(ne));
        if let Some(m) = spilled {
            self.ld(r, W::B8, m);
        }
        self.push(Op::Mov(d, 1));
        self.push(Op::Jmp(done));
        // the helper call: the scratch register (when it is not the destination) gets its value back first
        self.push(Op::Bind(slow_r));
        if let Some(m) = spilled {
            self.ld(r, W::B8, m);
        }
        self.push(Op::Bind(slow));
        Some(done)
    }

    fn tbar(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        if ins.aux & super::ir::TBAR_DUP != 0 {
            return Ok(()); // covered by an earlier barrier on the same table in this GC-free region
        }
        let ops = self.ops(i);
        let vt = self.ir.ty_of(ins.b);
        if !collectable(vt) {
            return Ok(()); // nothing to protect
        }
        if mutants::active("tbar_skip") || (ins.aux & 1 != 0 && mutants::active("upbar_asm_skip")) {
            return Ok(());
        }
        // Wave 32: table backward barriers (`aux & 1 == 0`) going through the naked leaf stub or inline
        // `grayagain` fallback preserve all allocatable registers and never read `site`.
        let inline_tbar =
            ins.aux & 1 == 0 && (self.env.tbar_stub_off != 0 || self.env.grayagain != 0);
        let site = if inline_tbar {
            CallSite {
                at: i,
                live: super::ra::CallClobber { gpr: 0, xmm: 0 },
            }
        } else {
            self.call_site(i)?
        };
        let done = self.label();
        let tab_only = ins.aux & super::ir::TBAR_TAB_ONLY != 0;
        if self.env.peep & 2 != 0 {
            // Section 93.1 (`peep` bit 1): `test byte [t + marked], black; je done` (a constant operand still goes through `V7`); bit 2: the slow
            // path out of line (`tbar_cold`), the fast path falls through to `done`
            let cold = self.env.peep & 4 != 0;
            let slow = if cold { self.label() } else { done };
            let tst = |s: &mut Self, l: Loc, mask: u8, cc: Cc, to: L| {
                let b = match l {
                    Loc::G(t) => t,
                    Loc::Const(r) => {
                        let b = s.kbits_of(r);
                        s.push(Op::Mov(7, b));
                        7
                    }
                    l => panic!("operand {l:?}"),
                };
                s.push(Op::TstM {
                    cc,
                    m: rm(b, table::MARKED as i32),
                    imm: mask,
                    to,
                });
            };
            // MUTANT `peep_tbar_white_skip`: the value's colour is not tested (a white value is stored into a black table without the barrier)
            let white_skip = mutants::active("peep_tbar_white_skip");
            if cold {
                if tab_only {
                    tst(self, ops[0], BLACKBIT, Cc::Ne, slow);
                } else {
                    // black table and white value -> slow
                    let fast = done;
                    tst(self, ops[0], BLACKBIT, Cc::Eq, fast);
                    if white_skip {
                        self.push(Op::Jmp(fast));
                    } else {
                        tst(self, ops[1], WHITEBITS, Cc::Ne, slow);
                    }
                }
                self.bind(done);
                self.tbar_cold.push((slow, done, i, site, [ops[0], ops[1]]));
                return Ok(());
            }
            tst(self, ops[0], BLACKBIT, Cc::Eq, done);
            if !tab_only {
                if white_skip {
                    self.push(Op::Jmp(done));
                } else {
                    tst(self, ops[1], WHITEBITS, Cc::Eq, done);
                }
            }
            let _ = slow;
            self.tbar_slow(i, &site, [ops[0], ops[1]]);
            self.bind(done);
            return Ok(());
        }
        // table black?
        match ops[0] {
            Loc::G(t) => self.ld(7, W::B1, rm(t, table::MARKED as i32)),
            Loc::Const(r) => {
                let b = self.kbits_of(r);
                self.push(Op::Mov(7, b));
                self.ld(7, W::B1, rm(7, table::MARKED as i32));
            }
            l => panic!("operand {l:?}"),
        }
        self.push(Op::And(7, Src::Imm(i32::from(BLACKBIT))));
        self.br(Cc::Eq, 7, Src::Imm(0), done);
        if !tab_only {
            // value white?
            match ops[1] {
                Loc::G(v) => self.ld(7, W::B1, rm(v, table::MARKED as i32)),
                Loc::Const(r) => {
                    let b = self.kbits_of(r);
                    self.push(Op::Mov(7, b));
                    self.ld(7, W::B1, rm(7, table::MARKED as i32));
                }
                l => panic!("operand {l:?}"),
            }
            self.push(Op::And(7, Src::Imm(i32::from(WHITEBITS))));
            self.br(Cc::Eq, 7, Src::Imm(0), done);
        }
        self.tbar_slow(i, &site, [ops[0], ops[1]]);
        self.bind(done);
        Ok(())
    }

    /// The slow path of `TBAR` `i`: `barrier_back(table, (tag, payload))`.
    /// For table backward barriers (`ins.aux & 1 == 0`) with `env.grayagain != 0`, emits
    /// `Heap::barrier_back_slow` inline using only 3 saved GPRs (`V0..V2` + `V7`) — no `save_live`
    /// of 26 GPR+XMM registers, no `CallH`, no `state_from_thread`, no atomic `BARRIER_CALLS`.
    fn tbar_slow(&mut self, i: usize, site: &CallSite, ops: [Loc; 2]) {
        let ins = self.ir.ins[i];
        if ins.aux & 1 == 0 && self.env.tbar_stub_off != 0 {
            let m_arg = |off: usize| area_m(exit_area::ARGS + off);
            match ops[0] {
                Loc::G(0) => {
                    self.push(Op::CallCnt(self.env.tbar_stub_off));
                }
                Loc::G(n) => {
                    self.st(W::B8, m_arg(0), Src::V(0));
                    self.push(Op::MovR(0, n));
                    self.push(Op::CallCnt(self.env.tbar_stub_off));
                    self.ld(0, W::B8, m_arg(0));
                }
                Loc::Const(r) => {
                    let b = self.kbits_of(r);
                    self.st(W::B8, m_arg(0), Src::V(0));
                    self.push(Op::Mov(0, b));
                    self.push(Op::CallCnt(self.env.tbar_stub_off));
                    self.ld(0, W::B8, m_arg(0));
                }
                l => panic!("operand {l:?}"),
            }
            return;
        }
        if ins.aux & 1 == 0 && self.env.grayagain != 0 {
            let m_arg = |off: usize| area_m(exit_area::ARGS + off);
            match ops[0] {
                Loc::G(n) => self.st(W::B8, m_arg(24), Src::V(n)),
                Loc::Const(r) => {
                    let b = self.kbits_of(r);
                    self.push(Op::Mov(7, b));
                    self.st(W::B8, m_arg(24), Src::V(7));
                }
                l => panic!("operand {l:?}"),
            }
            self.st(W::B8, m_arg(0), Src::V(0));
            self.st(W::B8, m_arg(8), Src::V(1));
            self.st(W::B8, m_arg(16), Src::V(2));
            self.ld(0, W::B8, m_arg(24)); // V0 = o (Table*)
            self.ld(1, W::B1, rm(0, table::MARKED as i32)); // V1 = marked (u8 zero-ext)
            self.push(Op::MovR(7, 1));
            self.push(Op::And(7, Src::Imm(i32::from(rn_core::gc::AGEBITS)))); // V7 = age
            let linked = self.label();
            let store = self.label();
            self.br(
                Cc::Eq,
                7,
                Src::Imm(i32::from(rn_core::gc::G_TOUCHED2)),
                linked,
            );
            // linkgclist(o, List::GrayAgain)
            self.push(Op::Mov(2, self.env.grayagain));
            self.ld(7, W::B8, rm(2, 0));
            self.st(W::B8, rm(0, table::GCLIST as i32), Src::V(7));
            self.st(W::B8, rm(2, 0), Src::V(0));
            // reload age into V7
            self.push(Op::MovR(7, 1));
            self.push(Op::And(7, Src::Imm(i32::from(rn_core::gc::AGEBITS))));
            self.bind(linked);
            // set2gray: clear BLACKBIT | WHITEBITS (0x38 -> keep 0xC7)
            self.push(Op::And(1, Src::Imm(0xC7)));
            // if isold(o) (age >= G_OLD0): setage(G_TOUCHED1)
            self.br(Cc::Ult, 7, Src::Imm(i32::from(rn_core::gc::G_OLD0)), store);
            self.push(Op::And(1, Src::Imm(0xF8)));
            self.push(Op::Or(1, Src::Imm(i32::from(rn_core::gc::G_TOUCHED1))));
            self.bind(store);
            self.st(W::B1, rm(0, table::MARKED as i32), Src::V(1));
            self.ld(0, W::B8, m_arg(0));
            self.ld(1, W::B8, m_arg(8));
            self.ld(2, W::B8, m_arg(16));
            return;
        }
        let vt = self.ir.ty_of(ins.b);
        for (k, a) in [ops[0], ops[1]].into_iter().enumerate() {
            let m = area_m(exit_area::ARGS + 8 * k);
            match a {
                Loc::G(n) => self.st(W::B8, m, Src::V(n)),
                Loc::Const(r) => {
                    let b = self.kbits_of(r);
                    self.push(Op::Mov(7, b));
                    self.st(W::B8, m, Src::V(7));
                }
                l => panic!("operand {l:?}"),
            }
        }
        self.save_live(site);
        let tag = tag_of(vt).expect("a collectable type has a tag");
        self.push(Op::CallH {
            f: self.env.barrier,
            a: u32::from(tag),
            b: u32::from(ins.aux & 3), // bit 0: upvalue barrier; bit 1: table-only hoisted barrier
        });
        self.reload_live(site);
    }

    /// `ATOUCH tab u` (5.4, TR30): the `alimit_touch` sequence of `templates_table.rs` on the table `ops[0]` and the
    /// 0-based index `ops[1]` (already known `< asize`): while `flags & BITRAS`, `u >= lim && (u & !(lim - 1)) < lim`
    /// makes `u + 1` the new limit (the `u32` at `array + 0`). Fast path (no `BITRAS`): `V7` only. The slow part
    /// saves the temporaries it needs in extension slots and restores them at its single join point. Mutant
    /// `alimit_touch`: the new limit is not stored.
    #[cfg(rustynail_lua54)]
    fn atouch(&mut self, i: usize) -> Result<(), AsmError> {
        let ops = self.ops(i);
        let done0 = self.label();
        let done = self.label();
        // flags & BITRAS (V7 only)
        let t_reg = match ops[0] {
            Loc::G(t) => {
                self.ld(7, W::B1, rm(t, table::FLAGS as i32));
                Some(t)
            }
            Loc::Const(r) => {
                let b = self.kbits_of(r);
                self.push(Op::Mov(7, b));
                self.ld(7, W::B1, rm(7, table::FLAGS as i32));
                None
            }
            l => panic!("operand {l:?}"),
        };
        self.push(Op::And(7, Src::Imm(i32::from(table::BITRAS))));
        self.br(Cc::Eq, 7, Src::Imm(0), done0);
        // temporaries: `s` (the limit), and `tt` for a constant table
        let mut used: Vec<V> = Vec::new();
        for l in [ops[0], ops[1]] {
            if let Loc::G(n) = l {
                used.push(n);
            }
        }
        let mut pick = |cx: &Self| -> V {
            let v = (0..=6u8)
                .find(|v| !used.contains(v) && Some(*v) != cx.env.budget_reg)
                .expect("a free temporary register");
            used.push(v);
            v
        };
        let s = pick(self);
        let tt = if t_reg.is_none() {
            Some(pick(self))
        } else {
            None
        };
        self.saved.clear();
        self.save(Loc::G(s));
        if let Some(tt) = tt {
            self.save(Loc::G(tt));
        }
        let t = match (t_reg, tt) {
            (Some(t), _) => t,
            (None, Some(tt)) => {
                if let Loc::Const(r) = ops[0] {
                    let b = self.kbits_of(r);
                    self.push(Op::Mov(tt, b));
                }
                tt
            }
            _ => unreachable!(),
        };
        // the index as a `Src` (a constant index fits 32 bits: it is below `asize`)
        let u: Src = match ops[1] {
            Loc::G(n) => Src::V(n),
            Loc::Const(r) => match fits(self.kbits_of(r) as i64) {
                Some(k) if k >= 0 => Src::Imm(k),
                _ => return unsup("ATOUCH of a constant index beyond 32 bits"),
            },
            l => panic!("operand {l:?}"),
        };
        self.ld(s, W::B8, rm(t, table::ARRAY as i32));
        self.ld(s, W::B4, rm(s, table::LENHINT as i32));
        // lim > u: nothing to update
        self.br(Cc::Gt, s, u, done);
        // is (u & !(lim - 1)) < lim ?
        self.push(Op::MovR(7, s));
        self.push(Op::Sub(7, Src::Imm(1)));
        self.push(Op::Not(7));
        self.push(Op::And(7, u));
        self.br(Cc::Ge, 7, Src::V(s), done);
        if !mutants::active("alimit_touch") {
            // new limit u + 1 (V7 = u + 1, stored through the re-read array pointer)
            match u {
                Src::V(n) => {
                    self.push(Op::MovR(7, n));
                    self.push(Op::Add(7, Src::Imm(1)));
                }
                Src::Imm(k) => self.push(Op::Mov(7, k as u64 + 1)),
            }
            self.ld(s, W::B8, rm(t, table::ARRAY as i32));
            self.st(W::B4, rm(s, table::LENHINT as i32), Src::V(7));
        }
        self.bind(done);
        self.restore_all();
        self.saved.clear();
        self.bind(done0);
        Ok(())
    }

    /// Section 111A-L (`farr`): the 5.5 `ATOUCH table`: with `F_GUARD` the guard "the table is a float array" (`test byte [t + flags], BITFARR;
    /// je exit`), without it the clear of that bit before a store of a non-float (`test; je done; and byte [t + flags], !BITFARR`: no write
    /// when the bit is clear already, the common case of an integer array). `V7` only.
    #[cfg(not(rustynail_lua54))]
    fn atouch(&mut self, i: usize) -> Result<(), AsmError> {
        let ins = self.ir.ins[i];
        let ops = self.ops(i);
        let t = match ops[0] {
            Loc::G(t) => t,
            Loc::Const(r) => {
                let b = self.kbits_of(r);
                self.push(Op::Mov(7, b));
                7
            }
            l => panic!("operand {l:?}"),
        };
        if ins.flags & F_GUARD == 0 && ins.aux == super::ir::FARR_CLR_DUP {
            return Ok(()); // (section 116.4: covered by an earlier clear, `farrdup`)
        }
        let m = rm(t, table::FLAGS as i32);
        if ins.flags & F_GUARD != 0 {
            if mutants::active("farr_chk_skip") {
                return Ok(());
            }
            let x = self.guard_label(i)?;
            self.push(Op::TstM {
                cc: Cc::Eq,
                m,
                imm: table::BITFARR,
                to: x,
            });
            return Ok(());
        }
        let done = self.label();
        self.push(Op::TstM {
            cc: Cc::Eq,
            m,
            imm: table::BITFARR,
            to: done,
        });
        if t == 7 {
            return unsup("ATOUCH clear of a constant table (the recorder clears it)");
        }
        self.ld(7, W::B1, m);
        self.push(Op::And(7, Src::Imm(i32::from(!table::BITFARR))));
        self.st(W::B1, m, Src::V(7));
        self.bind(done);
        Ok(())
    }

    // ---- BUNDLE-K L1 (`lazyci`) ----------------------------------------------------------------------------------------

    /// The region root word (`ExitArea::lazy_root`).
    fn lroot_m() -> M {
        M {
            base: Base::Cnt,
            off: exit_area::FROM_R15 + exit_area::LAZY_ROOT as i32,
        }
    }

    /// Label of the shared leave block: `V6` = the address to continue at, every other register dead. It completes the lazy chain
    /// (`exit::lazy_leave`) and jumps to `V6`; `new_frame`: the innermost frame was pushed natively just now.
    fn lz_leave_label(&mut self, new_frame: bool) -> L {
        let k = usize::from(new_frame);
        if let Some(l) = self.lz_leave[k] {
            return l;
        }
        if self.dshared.leave[k] != 0 {
            // S1: the leave block an earlier deferred stub of the trace placed
            let l = self.tramp(self.dshared.leave[k]);
            self.lz_leave[k] = Some(l);
            self.ext_leave_used[k] = true;
            return l;
        }
        let l = self.label();
        self.lz_leave[k] = Some(l);
        l
    }

    /// `V6 = target; jmp leave block` (registers are dead).
    fn lazy_leave_then(&mut self, target: u64, new_frame: bool) {
        let l = self.lz_leave_label(new_frame);
        self.push(Op::Mov(6, target));
        self.push(Op::Jmp(l));
    }

    /// The completion sequence of a lazy chain, emitted in line (every register is dead; `V0..V2` are used; `save_v6`: `V6` survives the helper).
    /// `new_frame == false` first tests for the common case without lazy frames (no region, or the running frame is the root).
    fn lazy_leave_seq(&mut self, new_frame: bool, save_v6: bool) {
        let lroot = Self::lroot_m();
        let thw = |o: usize| M {
            base: Base::Thread,
            off: o as i32,
        };
        let call = self.label();
        let done = self.label();
        if !new_frame {
            // no lazy frames: the frame is complete; the thread follows it
            let plain = self.label();
            self.ld(0, W::B8, lroot);
            self.br(Cc::Eq, 0, Src::Imm(0), plain);
            self.push(Op::Lea(
                1,
                M {
                    base: Base::Ci,
                    off: 0,
                },
            ));
            self.br(Cc::Ne, 0, Src::V(1), call);
            self.bind(plain);
            self.push(Op::Lea(
                1,
                M {
                    base: Base::Ci,
                    off: 0,
                },
            ));
            self.st(W::B8, thw(thr::CI), Src::V(1));
            self.st(W::B8, lroot, Src::V(1));
            self.ld(2, W::B8, rm(1, ci::TOP as i32));
            self.st(W::B8, thw(thr::TOP), Src::V(2));
            self.push(Op::Jmp(done));
        }
        self.bind(call);
        if let (Some(cs), true) = (
            self.env.lazy_cs,
            self.env.root_maxstack != 0 && (!new_frame || self.env.root_code != 0),
        ) {
            {
                // the frames above the root are all of the root's prototype: `top`, `kcache`, `trap` and `callstatus` are constants of it (V0 = root, V1 = the frame)
                let (lp, fin) = (self.label(), self.label());
                let top_extra = 1;
                if new_frame {
                    self.ld(0, W::B8, lroot);
                }
                self.ld(3, W::B8, rm(0, ci::KCACHE as i32));
                self.push(Op::Lea(
                    1,
                    M {
                        base: Base::Ci,
                        off: 0,
                    },
                ));
                self.bind(lp);
                self.br(Cc::Eq, 1, Src::V(0), fin);
                self.ld(2, W::B8, rm(1, ci::FUNC as i32));
                self.push(Op::Add(
                    2,
                    Src::Imm(top_extra + i32::from(self.env.root_maxstack)),
                ));
                self.st(W::B8, rm(1, ci::TOP as i32), Src::V(2));
                self.st(W::B8, rm(1, ci::KCACHE as i32), Src::V(3));
                if self.env.lazy_tail {
                    self.ld(7, W::B4, rm(1, ci::CALLSTATUS as i32));
                    self.push(Op::And(7, Src::Imm(ci::CIST_TAIL as i32)));
                    self.push(Op::Or(7, Src::Imm(cs as i32)));
                    self.st(W::B4, rm(1, ci::CALLSTATUS as i32), Src::V(7));
                } else {
                    self.st(W::B4, rm(1, ci::CALLSTATUS as i32), Src::Imm(cs as i32));
                }
                self.st(W::B4, rm(1, ci::TRAP as i32), Src::Imm(0));
                self.ld(1, W::B8, rm(1, ci::PREVIOUS as i32));
                self.push(Op::Jmp(lp));
                self.bind(fin);
                self.push(Op::Lea(
                    1,
                    M {
                        base: Base::Ci,
                        off: 0,
                    },
                ));
                self.st(W::B8, thw(thr::CI), Src::V(1));
                self.st(W::B8, lroot, Src::V(1));
                if new_frame {
                    // a frame pushed just now: it starts at the first instruction of its prototype and `thread.top` is the end of its arguments
                    self.push(Op::Mov(3, self.env.root_code));
                    self.st(W::B8, rm(1, ci::SAVEDPC as i32), Src::V(3));
                    self.ld(2, W::B8, rm(1, ci::FUNC as i32));
                    self.push(Op::Add(2, Src::Imm(1 + i32::from(self.env.lazy_nparams))));
                } else {
                    self.ld(2, W::B8, rm(1, ci::TOP as i32));
                }
                self.st(W::B8, thw(thr::TOP), Src::V(2));
                self.push(Op::Jmp(done));
            }
        }
        if save_v6 {
            self.st(W::B8, area_m(exit_area::ARGS), Src::V(6));
        }
        self.push(Op::CallH {
            f: self.env.lazy_leave_fn,
            a: u32::from(new_frame),
            b: 0,
        });
        if save_v6 {
            self.ld(6, W::B8, area_m(exit_area::ARGS));
        }
        self.bind(done);
    }

    /// The bodies of the shared leave blocks requested so far.
    /// S1: a label whose code jumps to `addr` (a block of an earlier deferred stub of the same trace; `V7` is dead where these blocks are entered).
    fn tramp(&mut self, addr: u64) -> L {
        let l = self.label();
        self.tramps.push((l, addr));
        l
    }

    fn emit_lazy_leave_blocks(&mut self) {
        for k in 0..2usize {
            let Some(l) = self.lz_leave[k] else { continue };
            if self.ext_leave_used[k] {
                continue;
            }
            self.bind(l);
            self.lazy_leave_seq(k == 1, true);
            self.push(Op::JmpR(6));
        }
    }

    // ---- stubs (7.6) ---------------------------------------------------------------------------------------------------

    fn stubs_and_tail(&mut self, entry_fail: L, rec_fail: Option<L>) -> Result<(), AsmError> {
        let at0 = self.p.ops.len();
        let r = self.stubs_and_tail_in(entry_fail, rec_fail);
        super::phase::size(super::phase::SZ_STUBOPS, self.p.ops.len() - at0);
        r
    }

    fn stubs_and_tail_in(&mut self, entry_fail: L, rec_fail: Option<L>) -> Result<(), AsmError> {
        // TR6 failures: entry-failure bookkeeping, then tier 1 at pcl[H]
        self.bind(entry_fail);
        self.entry_failure_ops(false, true);
        if self.lazy_region_side() && !mutants::active("lazy_sidefail_no_leave") {
            // docs/JIT_TRACE.md 36.1 (the lazy-chain defect of 35.8): a side trace entered by an exit of its parent runs inside the parent's region,
            // with the lazy frames above `lazy_root` still incomplete; tier 1 may only run once they are completed (a failing room check of a side
            // trace whose inlined frames need more than its parent's checks promised used to land in tier 1 with them incomplete)
            self.lazy_leave_then(self.env.pcl_h, false);
        } else {
            self.push(Op::Mov(7, self.env.pcl_h));
            self.push(Op::JmpR(7));
        }
        if let Some(l) = rec_fail {
            // P-M3: the room checks of a natively pushed frame failed: tier 1 continues at the pre-count label of the head
            // in the new frame (a legal fresh frame); the budget register holds tier 1's state at that label
            self.bind(l);
            if let Some(r) = self.env.budget_reg {
                self.st(
                    W::B4,
                    M {
                        base: Base::Cnt,
                        off: 0,
                    },
                    Src::V(r),
                );
            }
            if self.env.lazy && !mutants::active("lazy_recfail_no_leave") {
                // BUNDLE-K L1: the chain is completed first; the frame of a function-entry head was pushed natively just now
                let nf = self.env.head_pc == 0;
                self.lazy_leave_then(self.env.pcl_h, nf);
            } else {
                self.push(Op::Mov(7, self.env.pcl_h));
                self.push(Op::JmpR(7));
            }
        }
        // CP1: the spare-`CallInfo` repairs (the budget register is saved around the helper, which destroys every register)
        for (slow, done) in std::mem::take(&mut self.rec_ci_cold) {
            self.bind(slow);
            self.save_vb();
            self.push(Op::CallH {
                f: self.env.ci_spare_fn,
                a: u32::from(self.ir.depth),
                b: 0,
            });
            self.reload_vb();
            if let Some(l) = rec_fail {
                self.br(Cc::Eq, 0, Src::Imm(0), l);
            }
            self.push(Op::Jmp(done));
        }
        // K4: the spare-`CallInfo` repairs of the root entries (an allocation failure books the entry failure like the failing check did)
        for (slow, done, fail) in std::mem::take(&mut self.root_ci_cold) {
            self.bind(slow);
            self.save_vb();
            self.push(Op::CallH {
                f: self.env.ci_spare_root_fn,
                a: u32::from(self.ir.depth),
                b: 0,
            });
            self.reload_vb();
            self.br(Cc::Eq, 0, Src::Imm(0), fail);
            self.push(Op::Jmp(done));
        }
        // J1-1: the cold disambiguators of the fused `HREFK`+`HLOAD` pairs (registers are as at the failed compare): a key tag
        // mismatch is the `HREFK` guard, otherwise the value tag was wrong
        for c in std::mem::take(&mut self.hk_cold) {
            self.bind(c.label);
            let (kx, vx) = if mutants::active("hkfuse_cold_swap") {
                (c.hload_exit, c.hrefk_exit)
            } else {
                (c.hrefk_exit, c.hload_exit)
            };
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: c.m,
                imm: i32::from(ctb(LUA_VSHRSTR) as i8),
                to: kx,
            });
            self.push(Op::Jmp(vx));
        }
        // S4: the cold paths of the shape guards (registers as at the failed compare): the node vector and its size go to the exit area and the exit
        // through the handler (`exit::EXIT_SHAPE`)
        for c in std::mem::take(&mut self.shape_cold) {
            self.bind(c.label);
            let zero = self.label();
            let check = self.label();
            // a slot that is 0 (the id of this table was not computed yet): the handler fills it (until its budget is spent, see below)
            self.push(Op::BrM {
                cc: Cc::Eq,
                w: W::B8,
                m: rm(c.node, -(node::LAYOUT_ID_BYTES as i32)),
                imm: 0,
                to: zero,
            });
            self.bind(check);
            if self.env.pollgc && c.node != 7 {
                // section 122B.1: the handler that filled a zero id resumes here (the key compares decide, as for any other layout)
                if let Some(snap) = self
                    .stubs
                    .iter()
                    .find(|t| t.shape && t.label == c.stub)
                    .map(|t| t.snap)
                {
                    self.shape_back.push((snap, check));
                }
            }
            // another layout: the guard stands for the key compares of the `HREFK`s it covers, so they are done here (the node vector has not changed since the guard:
            // the covered `HREFK`s are separated from it by header-safe instructions only). A table whose layout differs in keys that this trace never reads passes,
            // as it did with the plain `HREFK`s; a key that is not where the trace expects it is an ordinary exit of the guard (counted, a side trace can attach).
            for &(off, key) in &c.keys {
                let at = |o: usize| rm(c.node, off + o as i32);
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: at(node::KEY_TT),
                    imm: i32::from(ctb(LUA_VSHRSTR) as i8),
                    to: c.exit,
                });
                if mutants::active("shape_fallback_key_skip") {
                    continue;
                }
                if c.node != 7 && self.env.hk_key64 {
                    // (as the plain `HREFK`, H3-F: the 64-bit key address in one compare against V7, which no live value occupies between two
                    // instructions: `movabs; cmp; jne` instead of two 32-bit memory-immediate compares)
                    self.push(Op::Mov(7, key));
                    self.push(Op::BrMR {
                        cc: Cc::Ne,
                        m: at(node::KEY),
                        src: 7,
                        to: c.exit,
                    });
                    continue;
                }
                for (half, o) in [(key as u32, 0), ((key >> 32) as u32, 4)] {
                    self.push(Op::BrM {
                        cc: Cc::Ne,
                        w: W::B4,
                        m: at(node::KEY + o as usize),
                        imm: half as i32,
                        to: c.exit,
                    });
                }
            }
            self.push(Op::Jmp(c.back));
            // the exit through the handler (`exit::EXIT_SHAPE`): the node vector and its size go to the exit area
            self.bind(zero);
            // the handler's budget of fills is spent (`ExitArea::shape_nofill`): the same key compares, no exit (a loop that meets a fresh table every iteration does not
            // pay a handler call per iteration, and no family is re-recorded because of it)
            if !mutants::active("shape_nofill_ignored") {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B8,
                    m: area_m(exit_area::SHAPE_NOFILL),
                    imm: 0,
                    to: check,
                });
            }
            let m = |off: usize| area_m(exit_area::ARGS + off);
            self.st(W::B8, m(8), Src::V(c.node));
            self.st(W::B8, m(16), Src::Imm(i32::from(c.lsizenode)));
            self.push(Op::Jmp(c.stub));
        }
        // Section 93.1 (`peep` bit 2): the out-of-line `TBAR` slow paths
        for (label, back, i, site, ops) in std::mem::take(&mut self.tbar_cold) {
            self.bind(label);
            self.tbar_slow(i, &site, ops);
            self.push(Op::Jmp(back));
        }
        // Section 111A-L (`farr`): a NaN loaded from a float array: the slot's tag decides (a float NaN goes back, nil / empty leaves)
        for (label, back, x, m, neg_src) in std::mem::take(&mut self.farr_cold) {
            self.bind(label);
            if let Some(n) = neg_src {
                // section 154G: the index of the tag byte, from the negated one
                self.push(Op::MovR(7, n));
                if !mutants::active("ivr_cold_no_neg") {
                    self.push(Op::Neg(7));
                }
            }
            self.push(Op::BrMi {
                cc: Cc::Ne,
                w: W::B1,
                m,
                imm: i32::from(LUA_VNUMFLT as i8),
                to: x,
            });
            self.push(Op::Jmp(back));
        }
        // R1: the cold exits of a carrying link
        for (label, x, stores) in std::mem::take(&mut self.rc_cold) {
            self.bind(label);
            for (slot, r, loc) in stores {
                self.store_slot(slot, r, loc)?;
            }
            self.push(Op::Jmp(x));
        }
        // Section 89.1 (`lzretf` bit 2): the native returns of lazy `RETF`s at another site
        self.lzretf_alt_tails();
        // P2-3a: the refund stubs of the budget (registers and flags are dead at the exit; only the budget register changes)
        for (label, exit, n) in std::mem::take(&mut self.bud_cold) {
            self.bind(label);
            let r = self
                .env
                .budget_reg
                .expect("a refund stub needs the budget register");
            let back = if mutants::active("budget_refund_short") {
                n - 1
            } else {
                n
            };
            if !mutants::active("budget_refund_skip") {
                self.push(Op::Add(r, Src::Imm(back)));
            }
            self.push(Op::Jmp(exit));
        }
        // Section 59: the refund trampolines of the hoisted loop's body exits (`V7` and the flags are dead at every exit)
        if let Some(p) = self.bh {
            let r = self
                .env
                .budget_reg
                .expect("a hoisted budget needs the budget register");
            for (label, exit, extra) in std::mem::take(&mut self.bh_tramps) {
                self.bind(label);
                if !mutants::active("bh_refund_skip") {
                    if extra != 0 {
                        self.push(Op::Lea(7, rm(p.cnt, extra)));
                    } else {
                        self.push(Op::MovR(7, p.cnt));
                    }
                    self.push(Op::Mul(7, Src::Imm(p.n)));
                    self.push(Op::Add(r, Src::V(7)));
                }
                if !mutants::active("bh_bias_skip") {
                    self.ld(7, W::B8, spill_m(self.ext_slot(BH_SLOT_K)));
                    self.push(Op::Add(p.cnt, Src::V(7)));
                }
                self.push(Op::Jmp(exit));
            }
        }
        if let Some(p) = self.pc {
            let r = self
                .env
                .budget_reg
                .expect("a poll-clamped loop needs the budget register");
            let x_poll = self.plain_guard_label(p.poll_idx)?;
            let x_bud = self.plain_guard_label(p.budget_idx)?;
            let bias = spill_m(self.ext_slot(BH_SLOT_K));
            let kn = (p.kmax * i64::from(p.n)) as i32;
            self.bind(p.refill);
            self.push(Op::Add(r, Src::Imm(p.n)));
            self.ld(7, W::B8, bias);
            self.push(Op::Add(r, Src::V(7)));
            self.poll_ops(x_poll);
            self.br(Cc::Lt, r, Src::Imm(p.n), x_bud);
            let small = self.label();
            self.br(Cc::Le, r, Src::Imm(kn), small);
            self.push(Op::MovR(7, r));
            self.push(Op::Sub(7, Src::Imm(kn)));
            self.st(W::B8, bias, Src::V(7));
            self.push(Op::Mov(r, (kn - p.n) as u64));
            self.push(Op::Jmp(p.resume));
            self.bind(small);
            self.st(W::B8, bias, Src::Imm(0));
            self.push(Op::Sub(r, Src::Imm(p.n)));
            self.push(Op::Jmp(p.resume));
            for (label, exit) in std::mem::take(&mut self.pc_tramps) {
                self.bind(label);
                self.ld(7, W::B8, bias);
                self.push(Op::Add(r, Src::V(7)));
                self.push(Op::Jmp(exit));
            }
        }
        let mut shared: Option<L> = None;
        let disps = std::mem::take(&mut self.disps);
        for d in &disps {
            // V7 is dead at every exit
            self.bind(d.label);
            self.ld(7, W::B8, spill_m(self.ext_slot(FIRST_SLOT_K)));
            self.br(Cc::Ne, 7, Src::Imm(0), d.entry);
            self.push(Op::Jmp(d.plain));
        }
        let mut k = 0;
        // the allocation is final here: `uses_gpr` scans every instruction and snapshot (with cspeed=0), so it is asked once, not per exit
        let uses_r14 = self.al.uses_gpr(10);
        // stubs are only requested while the instructions are assembled, so the list is final here
        while k < self.stubs.len() {
            let (snap, entry, label, poll, shape) = {
                let s = &self.stubs[k];
                (s.snap, s.entry, s.label, s.poll, s.shape)
            };
            k += 1;
            self.nstubs += 1;
            // Section 80.2 (`cspeed` lever `M1`): the snapshot in place (the slice outlives the assembler state)
            let snaps: &'a Snaps = self.snaps;
            // section 121D (`coent` bit 10): the switch stub of an exit at the final coroutine `CALL`
            if let Some(co) = self.env.co.filter(|co| {
                !entry
                    && !poll
                    && !shape
                    && snaps.head(snap as usize).pc == co.pc
                    && snaps.head(snap as usize).usable
            }) {
                if let Some(es) = snaps.get(snap as usize).filter(|es| Self::co_stub_ok(es)) {
                    self.bind(label);
                    self.co_stub(es, co);
                    continue;
                }
            }
            // Section 114D (stage X, `xdefer`): a head resolved without the scan: the exit of a guard is deferred whatever its stub will be (decided
            // at the first exit, `assemble_deferred`); the entry checks build their description now
            let unscanned = snaps.head(snap as usize).flags & exit::HEAD_UNSCANNED != 0;
            if unscanned && !snaps.head(snap as usize).usable {
                return incons(format!("snapshot {snap} is used by a guard but unusable"));
            }
            if unscanned && !entry && !poll && !shape && self.env.defer && self.env.xdefer {
                self.bind(label);
                self.defer_stub(snap, StubPlan::Generic, label, &mut shared);
                continue;
            }
            // Section 111B-P (`lazyexit`): the decision reads the head; the description is built only for a stub emitted now
            let sh = snaps.shape(snap as usize);
            if !sh.usable {
                return incons(format!("snapshot {snap} is used by a guard but unusable"));
            }
            self.bind(label);
            if poll {
                self.generic_stub(snap, false, true, &mut shared);
                continue;
            }
            if shape {
                self.generic_stub_flags(snap, exit::EXIT_SHAPE, &mut shared);
                continue;
            }
            if entry {
                self.entry_failure_ops(true, false);
            }
            let plan = self.stub_plan(snap, entry, &sh);
            // S1 (`lazystub`): a stub with an inline part is assembled when its exit is first taken (entry checks keep theirs: they use the extension slots)
            if self.env.defer && !entry && !matches!(plan, StubPlan::Generic) {
                if self.dl_ok_of(snap, plan, &sh, uses_r14) {
                    self.dl_ok.push(snap);
                }
                self.defer_stub(snap, plan, label, &mut shared);
                continue;
            }
            let es: &ExitSnap = &snaps[snap as usize];
            self.emit_stub(snap, entry, es, plan, &mut shared)?;
        }
        self.emit_tails(shared);
        Ok(())
    }

    /// The cold blocks the stubs requested (dense stores, carry paths, lazy leave blocks, shared frame rebuilds) and the embedded copy of the shared exit
    /// routine (when a generic stub jumps to it).
    fn emit_tails(&mut self, shared: Option<L>) {
        for (label, back, ops) in std::mem::take(&mut self.dense_cold) {
            self.bind(label);
            self.st(W::B4, rm(7, 0), Src::Imm(0));
            if !mutants::active("carry_dense_skip") {
                for op in ops {
                    self.push(op);
                }
            }
            self.push(Op::Jmp(back));
        }
        for (label, generic_l, ac, es) in std::mem::take(&mut self.carry_slow) {
            self.bind(label);
            self.emit_carry_path(&es, ac, generic_l);
        }
        self.emit_lazy_leave_blocks();
        for (l, addr) in std::mem::take(&mut self.tramps) {
            // (`jmp l` at the users: [`DeferredStub::far`] lets the placement turn them into `jmp addr`; this indirect form stays for a far target)
            self.bind(l);
            self.push(Op::Mov(7, addr));
            self.push(KEEP_R14);
            self.push(Op::JmpR(7));
            self.far.push((l, addr));
        }
        let chains = std::mem::take(&mut self.mat_frames);
        let labels: Vec<L> = self.mat_shared.iter().map(|(_, l)| *l).collect();
        let codes = std::mem::take(&mut self.mat_codes);
        for ((frames, l), (code, reload_frame)) in chains.iter().zip(labels).zip(codes) {
            self.bind(l);
            for op in exit::frame_mat_shared_ops(frames, code) {
                self.push(op);
            }
            if frames.is_empty() {
                self.ld(
                    4,
                    W::B8,
                    rm(2, rn_core::jit_layout::callinfo::KCACHE as i32),
                );
            }
            self.push(Op::SetK(4));
            if !reload_frame && !frames.is_empty() {
                let shift = (i32::from(frames.last().unwrap().func_slot) + 1) * 16;
                self.push(Op::AddFrame(shift));
            } else {
                self.push(Op::ReloadFrame {
                    stack_off: self.env.stack_off,
                });
            }
            self.push(Op::JmpR(6));
        }
        if let (Some(l), 0, g) = (shared, self.env.shared_exit, self.env.shared_global) {
            if g != 0 {
                // Section 80.1 (`gexit`): a trampoline into the state's routine (`V7` is dead at every exit; `r14` is saved there: not a jump out
                // of compiled code)
                self.bind(l);
                let plain = if self.env.compact_exits {
                    // bit 1: the compact generic stubs left their exit number in `V7`; the trace number is stored here once (the generic twins of
                    // the deferred stubs store both themselves and enter at `plain`)
                    let src = if mutants::active("gexit_exitno_imm") {
                        // MUTANT: the trampoline stores a constant exit number instead of the stub's
                        Src::Imm(0)
                    } else {
                        Src::V(7)
                    };
                    self.st(W::B4, area_m(exit::GENERIC_STUB_STORES[1].0), src);
                    self.st(
                        W::B4,
                        area_m(exit::GENERIC_STUB_STORES[0].0),
                        Src::Imm(self.env.trace_id as i32),
                    );
                    let plain = self.label();
                    self.bind(plain);
                    plain
                } else {
                    l
                };
                self.push(Op::Mov(7, g));
                self.push(KEEP_R14);
                self.push(Op::JmpR(7));
                self.shared_l = Some(plain);
                return;
            }
            // the embedded copy of the shared routine (every stub ends in a jump: nothing falls into it)
            let at = self.p.ops.len();
            if self.enc.is_some() {
                // (section 113D: encoded directly: the routine is built aside and pushed op by op behind its label)
                let mut tmp = Program {
                    ops: Vec::with_capacity(64),
                    nlabels: self.p.nlabels,
                    blob: None,
                };
                exit::append_shared_exit(
                    &mut tmp,
                    &SharedExitEnv {
                        handler: self.env.exit_handler,
                        stack_off: self.env.stack_off,
                        resume: self.env.defer,
                    },
                );
                self.p.nlabels = tmp.nlabels;
                self.bind(l);
                for o in tmp.ops {
                    self.push(o);
                }
                self.shared_l = Some(l);
                return;
            }
            exit::append_shared_exit(
                &mut self.p,
                &SharedExitEnv {
                    handler: self.env.exit_handler,
                    stack_off: self.env.stack_off,
                    resume: self.env.defer,
                },
            );
            self.p.ops.insert(at, Op::Bind(l));
            super::phase::size(super::phase::SZ_SHAREDOPS, self.p.ops.len() - at);
            self.shared_l = Some(l);
        }
    }

    /// E6 (`dlink`) / section 50 (`slink`): may a side trace attached to the deferred exit of `snap` with stub `plan` take a direct link? (Section
    /// 114D: also asked at the first exit when the stub is decided there.)
    fn dl_ok_of(&self, snap: u32, plan: StubPlan, sh: &SnapShape, uses_r14: bool) -> bool {
        // E6 (`dlink`): an exit whose stub is an inline stub continuing through its cell (frameless, or a frame cell), counted only to find the hot
        // count (no pre-roll or chain rule), may be linked directly to a side trace attached to it (`cache::dlink_attach`)
        // Section 50 (`slink`): the same exits of a trace that is not lazy-aware may take a carry link (the side trace's link entry joins its carry
        // entry); not when the trace allocated `r14` (its stubs reload the constants pointer in front of their jump, a link would skip that)
        let slink = self.env.slink_snaps
            && !self.env.lazy
            && !uses_r14
            && self.env.budget_reg == Some(super::ra::BUDGET_GPR);
        ((self.env.dlink_snaps && self.env.lazy) || slink)
            && self.env.exit_cells != 0
            && self.env.counters != 0
            && matches!(plan, StubPlan::Inline { frame_cell, .. } if frame_cell == !sh.frames.is_empty())
            && (!self.pre_snaps.get(snap as usize).copied().unwrap_or(false)
                || (self.env.pre_dl
                    && ((self.env.lazy && self.env.lz_inner) || slink)
                    && !matches!(
                        self.sites.get(snap as usize),
                        Some(super::cache::ExitSite::TypeGuard)
                    )))
            && !self
                .chain_snaps
                .get(snap as usize)
                .copied()
                .unwrap_or(false)
            && (sh.frames.is_empty() || sh.frame_side_ok())
            && !sh.sunk()
            && sh.top.is_none()
            && sh.seg_pops == 0
            // (section 108.1: a link entry stores the exit's slots without labels of its own)
            && sh.flags & exit::HEAD_DYN == 0
    }

    /// The stub the loop of [`Cx::stubs_and_tail`] emits for a non-poll, non-shape snapshot (S1: also what a deferred stub becomes).
    fn stub_plan(&self, snap: u32, entry: bool, es: &SnapShape) -> StubPlan {
        // section 108.1: a dynamic number whose float is spilled is restored by the handler (the stub has no double register to convert it in)
        if es.flags & exit::HEAD_DYN_GEN != 0 {
            return StubPlan::Generic;
        }
        // (the same scratch register `inline_stub` looks for: one that no slot reads and that is not the budget register)
        let scratch_free = [0u8, 1, 2, 3, 4, 5, 6, 8]
            .iter()
            .any(|r| es.gprs & (1 << r) == 0 && Some(*r) != self.env.budget_reg);
        let counting = self.env.counters != 0;
        // P-L: without a free scratch register the exit counter is kept with memory-destination ops (`cmp/add [ctr]`,
        // V7 only); the pre-roll test of Q2 needs a value in a register, so those sites keep the generic stub
        let frame_cell = self.env.frame_cells
            && self.env.exit_cells != 0
            && snap != self.env.frame_link_snap
            && es.frame_side_ok();
        // J1-2: a frameless exit that materialises sunk tables is restored by its inline stub (slot stores, then the light
        // helper `jit_tr_mat` creates the tables); the hot exits and the policy keep going through the handler (the generic twin)
        let lz = self.env.lazy;
        let sunk_stub = es.sunk()
            && !lz
            && self.env.sink_stub
            && self.env.mat_fn != 0
            && !mutants::active("sinkstub_never")
            && es.sunk_stub_ok()
            && !entry
            && !matches!(
                self.sites.get(snap as usize),
                Some(super::cache::ExitSite::Alloc)
            );
        // J1-2: the same for a frameful exit (the callee of an inlined constructor): hook test, the counter of the `fmat` stub, slot
        // stores, budget, the helper, then the frames are rebuilt in place (`mat_shared`) and the stub lands in tier 1
        let site = self.sites.get(snap as usize).copied();
        let sunk_frames = es.sunk()
            && !lz
            && self.env.sink_stub
            && self.env.mat_fn != 0
            && !mutants::active("sinkstub_never")
            && !mutants::active("sinkstub_frames_never")
            && (es.sunk_frame_stub_ok()
                || (self.env.sink_mm
                    && frame_cell
                    && self.env.exit_cells != 0
                    && es.sunk_frame_stub_mm_ok()))
            && self.env.root_code != 0
            && self.env.counters != 0
            && !self.env.generic_only
            && !entry
            && match site {
                Some(super::cache::ExitSite::TypeGuard) => self.env.hot_exit >= 2,
                Some(super::cache::ExitSite::Other) => {
                    self.env.hot_exit.is_power_of_two() && self.env.hot_exit >= 2
                }
                _ => false,
            };
        // BUNDLE-K L1: a lazy-aware trace has inline stubs only for frameless exits that continue through their cell (the stub
        // completes the chain before it lands at the tier-1 label); every other exit goes through the handler, which does
        let lz_ok =
            !lz || ((es.frames.is_empty() || frame_cell) && !es.sunk() && self.env.exit_cells != 0);
        let inline = (es.frames.is_empty() || frame_cell)
            && lz_ok
            && !(self.env.seg_oracle && es.seg_pops > 0)
            && (!es.sunk() || sunk_stub)
            // (section 111B.7, `topstub`: a frameless exit of an eager trace before any pop stores `thread.top` itself, see `exit::top_stub_ok`)
            && (es.top.is_none()
                || (self.env.top_stub
                    && !lz
                    && !entry
                    // (the shape's form of `exit::top_stub_ok`)
                    && es.frames.is_empty()
                    && !es.sunk()
                    && es.seg_pops == 0
                    && es.usable
                    && es.link_cell == 0
                    && !mutants::active("topstub_never")))
            && !self.env.generic_only
            && (scratch_free || !counting || entry || !self.pre_snaps[snap as usize]);
        if inline && es.top.is_some() {
            TOPSTUB_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // H2: while the cell is 0 (no side trace attached) the stub rebuilds the inlined frames itself instead of calling the
        // handler; the handler keeps the exits that do bookkeeping per exit (entry checks, allocation sites, pre-roll sites,
        // hooked threads) and the report at the hot counts
        let site = self.sites.get(snap as usize).copied();
        let mat = inline
            && frame_cell
            && counting
            && self.env.root_code != 0
            && !entry
            && !self.pre_snaps[snap as usize]
            && es.frame_mat_ok()
            && self.env.counters != 0
            && match site {
                Some(super::cache::ExitSite::TypeGuard) => self.env.hot_exit >= 2,
                Some(super::cache::ExitSite::Other) => {
                    self.env.hot_exit.is_power_of_two() && self.env.hot_exit >= 2
                }
                _ => false,
            };
        // N3b: the linking exit of a side trace (frames rebuilt, then the head's dispatch cell): an inline stub instead of the handler
        let link_mat = self.env.link_mat
            && snap == self.env.frame_link_snap
            && !lz
            && !entry
            && !self.env.generic_only
            && !(self.env.seg_oracle && es.seg_pops > 0)
            && self.env.root_code != 0
            && self.env.counters != 0
            && !self.pre_snaps[snap as usize]
            && es.frame_link_mat_ok();
        if sunk_frames {
            return StubPlan::SunkFrames {
                site: site.expect("site"),
                frame_cell,
            };
        }
        if link_mat {
            return StubPlan::LinkMat;
        }
        if inline {
            StubPlan::Inline {
                frame_cell,
                mat: if mat { site } else { None },
                twin: counting || frame_cell,
            }
        } else {
            StubPlan::Generic
        }
    }

    /// Section 121D: may the exit of `es` take the switch stub? (A frameless snapshot of the root without sunk tables, a fixed `top` or dynamic
    /// numbers: the inline stub's slot stores restore it completely.)
    fn co_stub_ok(es: &ExitSnap) -> bool {
        es.frames.is_empty()
            && es.sunk.is_empty()
            && es.top.is_none()
            && es.usable
            && es.seg_pops == 0
            && es.slots.iter().all(|e| {
                e.tag != exit::TAG_DYN_NUM
                    && e.tag != exit::TAG_DYN_STR
                    && e.tag != exit::TAG_NEG_INT
            })
    }

    /// Section 121D: the switch stub of [`CoEnd`] for the exit of `es` (its label is bound).
    fn co_stub(&mut self, es: &ExitSnap, co: CoEnd) {
        use rn_core::jit_helpers::{H_DONE, H_ERR, H_YIELD};
        use rn_core::jit_hooks::JitExit;
        let mut ops = exit::with_stub_labels(&mut self.p.nlabels, || {
            exit::inline_stub_ops_via(es, self.env.vb(), None)
        });
        // (the slot stores and the budget; the final `mov V7, land; jmp V7` is the refusal's path below)
        assert!(
            matches!(ops[ops.len() - 2..], [Op::Mov(7, _), Op::JmpR(7)]),
            "inline stub tail"
        );
        ops.truncate(ops.len() - 2);
        for o in ops {
            self.push(o);
        }
        let i = rn_core::instruction::Instruction(co.instr);
        let (a, b, c) = (i.a(), i.b(), i.c());
        let land = self.label();
        // `savedpc` behind the `CALL`, `top` behind its arguments (stack indices: `func + 1 + A + B`)
        self.push(Op::Mov(7, co.savedpc));
        self.st(
            W::B8,
            M {
                base: Base::Ci,
                off: ci::SAVEDPC as i32,
            },
            Src::V(7),
        );
        self.ld(
            7,
            W::B8,
            M {
                base: Base::Ci,
                off: ci::FUNC as i32,
            },
        );
        self.push(Op::Lea(
            7,
            M {
                base: Base::Reg(7),
                off: (a + b + 1) as i32,
            },
        ));
        self.st(
            W::B8,
            M {
                base: Base::Thread,
                off: thr::TOP as i32,
            },
            Src::V(7),
        );
        let fm = |off: i32| M {
            base: Base::Frame,
            off: a as i32 * 16 + off,
        };
        let fr = |slot: u32, off: i32| M {
            base: Base::Frame,
            off: slot as i32 * 16 + off,
        };
        let thw = |off: usize| M {
            base: Base::Thread,
            off: off as i32,
        };
        let ciw = |off: usize| M {
            base: Base::Ci,
            off: off as i32,
        };
        if co.kind == 1 {
            // the callee must be `coroutine.yield` (MUTANT `coswitch_ident_skip`: not tested)
            if !mutants::active("coswitch_ident_skip") {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: fm(0),
                    imm: i32::from(LUA_VLCF),
                    to: land,
                });
                self.push(Op::Mov(0, co.yield_fn));
                self.push(Op::BrMR {
                    cc: Cc::Ne,
                    m: fm(8),
                    src: 0,
                    to: land,
                });
            }
            // Inline fast yield: mirrors `t1inline::t1i_yield` (V7 holds `stop = ci.func + a + b + 1`).
            if b >= 1
                && co.co_thunk_off != 0
                && rn_core::coro::coent() & (256 | 512) == (256 | 512)
                && !rn_core::jit_hooks::stress_stackmove()
                && !rn_core::coro::mut_cofuse_any()
            {
                let slow_y = self.label();
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: thw(thr::HOOKMASK),
                    imm: 0,
                    to: slow_y,
                });
                self.ld(0, W::B4, thw(thr::NCALLS));
                self.push(Op::And(0, Src::Imm(0xffff_0000u32 as i32)));
                self.br(Cc::Ne, 0, Src::Imm(0), slow_y);
                self.ld(2, W::B8, ciw(ci::NEXT));
                self.br(Cc::Eq, 2, Src::Imm(0), slow_y);
                self.ld(0, W::B8, thw(thr::STACK_SIZE));
                self.push(Op::Sub(0, Src::V(7)));
                self.br(
                    Cc::Le,
                    0,
                    Src::Imm(rn_core::state::LUA_MINSTACK as i32),
                    slow_y,
                );
                self.ld(3, W::B8, ciw(ci::FUNC));
                self.push(Op::Add(3, Src::Imm((a + 1) as i32)));
                self.st(W::B8, rm(2, ci::FUNC as i32), Src::V(3));
                let cs = c | ci::CIST_C | ci::CIST_NFAST | ci::CIST_FASTY;
                self.st(W::B4, rm(2, ci::CALLSTATUS as i32), Src::Imm(cs as i32));
                self.push(Op::Lea(
                    4,
                    M {
                        base: Base::Reg(7),
                        off: rn_core::state::LUA_MINSTACK as i32,
                    },
                ));
                self.st(W::B8, rm(2, ci::TOP as i32), Src::V(4));
                self.st(W::B8, rm(2, ci::K as i32), Src::Imm(0));
                self.st(W::B4, rm(2, ci::U2 as i32), Src::Imm((b - 1) as i32));
                self.st(W::B8, thw(thr::CI), Src::V(2));
                self.st(W::B1, thw(thr::STATUS), Src::Imm(1)); // Status::Yield
                self.push(Op::Ret(rn_core::jit_hooks::YIELD_EXIT_CODE));
                self.bind(slow_y);
            }
            self.push(Op::CallH {
                f: co.helper,
                a: a | (b << 8) | (c << 16),
                b: 0,
            });
            let yx = self.label();
            self.br(Cc::Eq, 0, Src::Imm(H_YIELD as i32), yx);
            self.push(Op::Jmp(land));
            self.bind(yx);
            self.push(Op::Ret(rn_core::jit_hooks::YIELD_EXIT_CODE));
        } else if co.kind == 3 {
            // `coroutine.resume(co, ...)`: verify callee identity, then inline direct `Op::CallCo` switch.
            if !mutants::active("coswitch_ident_skip") {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: fm(0),
                    imm: i32::from(LUA_VLCF),
                    to: land,
                });
                self.push(Op::Mov(0, co.yield_fn));
                self.push(Op::BrMR {
                    cc: Cc::Ne,
                    m: fm(8),
                    src: 0,
                    to: land,
                });
            }
            let (done, err, leave) = (self.label(), self.label(), self.label());
            let direct = co.co_thunk_off != 0
                && (b == 2 || b == 3)
                && (1..=3).contains(&c)
                && rn_core::coro::coent() & (256 | 512) == (256 | 512)
                && !rn_core::jit_hooks::stress_stackmove()
                && !rn_core::coro::mut_cofuse_any();
            if direct {
                use rn_core::jit_layout::proto;
                let call_helper = self.label();
                let co_slow_fin = self.label();
                let no_arg_copy = self.label();
                let skip_tb = self.label();
                // Keep V5 = stop (`ci.func + a + b + 1` from V7).
                self.push(Op::MovR(5, 7));
                // 1. Check `frame[a + 1]` is a coroutine (`LUA_VTHREAD`) -> V1 = co.
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: fr(a + 1, 0),
                    imm: i32::from(ctb(LUA_VTHREAD) as i8),
                    to: call_helper,
                });
                self.ld(1, W::B8, fr(a + 1, 8));
                // 2. Check `co.hookmask == 0` and `co.status == Status::Yield (1)`.
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: rm(1, thr::HOOKMASK as i32),
                    imm: 0,
                    to: call_helper,
                });
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: rm(1, thr::STATUS as i32),
                    imm: 1,
                    to: call_helper,
                });
                // 3. Check `yci = co.ci` has `CIST_FASTY` and `fw = callstatus & NRESULTS_MASK` in {1, 2}.
                self.ld(3, W::B8, rm(1, thr::CI as i32));
                self.ld(7, W::B4, rm(3, ci::CALLSTATUS as i32));
                self.push(Op::MovR(2, 7));
                self.push(Op::And(2, Src::Imm(ci::CIST_FASTY as i32)));
                self.br(Cc::Eq, 2, Src::Imm(0), call_helper);
                self.push(Op::And(7, Src::Imm(ci::NRESULTS_MASK as i32)));
                self.br(Cc::Eq, 7, Src::Imm(0), call_helper);
                self.br(Cc::Gt, 7, Src::Imm(2), call_helper);
                // 4. Resolve `prev = yci.previous` (`V0`), `co.stack` (`V8`), `co_base` (`V8 + (prev.func + 1)*16`),
                //    and check `Proto::co_loop == prev.savedpc` && `Proto::co_target != 0` (`V2`).
                self.ld(0, W::B8, rm(3, ci::PREVIOUS as i32));
                self.ld(8, W::B8, rm(1, self.env.stack_off));
                self.ld(2, W::B8, rm(0, ci::FUNC as i32));
                self.push(Op::Shl(2, 4));
                self.push(Op::Add(2, Src::V(8))); // V2 = &co.stack[prev.func]
                self.ld(6, W::B8, rm(2, 8)); // LClosure*
                self.ld(6, W::B8, rm(6, lclosure::PROTO as i32));
                self.ld(4, W::B8, rm(6, proto::CO_LOOP as i32));
                self.push(Op::BrMR {
                    cc: Cc::Ne,
                    m: rm(0, ci::SAVEDPC as i32),
                    src: 4,
                    to: call_helper,
                });
                self.push(Op::Lea(4, rm(2, 16))); // V4 = co_base = &co.stack[prev.func + 1]
                self.ld(2, W::B8, rm(6, proto::CO_TARGET as i32));
                self.br(Cc::Eq, 2, Src::Imm(0), call_helper);
                // 5. Check `JitData.enabled != 0` and `JitData.co_thunk != 0` (kept in `V6` until CallCo).
                self.push(Op::BrM {
                    cc: Cc::Eq,
                    w: W::B1,
                    m: M {
                        base: Base::Cnt,
                        off: co.co_enabled_off,
                    },
                    imm: 0,
                    to: call_helper,
                });
                self.ld(
                    6,
                    W::B8,
                    M {
                        base: Base::Cnt,
                        off: co.co_thunk_off,
                    },
                );
                self.br(Cc::Eq, 6, Src::Imm(0), call_helper);
                // 6. Resumer preconditions: `caller.next != 0`, `nc < LUAI_MAXCCALLS`, stack room, `!INTERRUPT`, `!REC_ARMED`.
                // Save `co_base` (V4) temporarily? Move `co_base` -> `V8` after checking `fw`, or keep V3 = yci, V8 = co.stack.
                // Check `caller.next != 0`: load into V6 after checking thunk, or use `BrM` for interrupt/rec_armed!
                if let Some(off) = self.env.poll_off {
                    self.push(Op::BrM {
                        cc: Cc::Ne,
                        w: W::B1,
                        m: M {
                            base: Base::Cnt,
                            off,
                        },
                        imm: 0,
                        to: call_helper,
                    });
                } else {
                    self.push(Op::Mov(6, rn_core::jit_hooks::interrupt_flag_addr() as u64));
                    self.push(Op::BrM {
                        cc: Cc::Ne,
                        w: W::B1,
                        m: rm(6, 0),
                        imm: 0,
                        to: call_helper,
                    });
                }
                let rec_addr = rn_core::jit_hooks::rec_armed_addr();
                if rec_addr != 0 {
                    self.push(Op::Mov(6, rec_addr as u64));
                    self.ld(6, W::B8, rm(6, 0));
                    self.br(Cc::Ne, 6, Src::Imm(0), call_helper);
                }
                self.ld(6, W::B8, ciw(ci::NEXT));
                self.br(Cc::Eq, 6, Src::Imm(0), call_helper);
                self.ld(6, W::B4, thw(thr::NCALLS));
                self.push(Op::And(6, Src::Imm(0xffff)));
                self.br(
                    Cc::Ge,
                    6,
                    Src::Imm(rn_core::state::LUAI_MAXCCALLS as i32),
                    call_helper,
                );
                self.ld(6, W::B8, thw(thr::STACK_SIZE));
                self.push(Op::Sub(6, Src::V(5)));
                self.br(
                    Cc::Le,
                    6,
                    Src::Imm(rn_core::state::LUA_MINSTACK as i32),
                    call_helper,
                );
                // ---- Committed: V0=prev, V1=co, V2=target, V3=yci, V4=co_base, V5=stop, V7=fw, V8=co.stack ----
                // 7. Populate resumer's fake C frame `V6 = caller.next` and update `resumer.ci` / `resumer.top`.
                self.ld(6, W::B8, ciw(ci::NEXT));
                self.ld(5, W::B8, ciw(ci::FUNC));
                self.push(Op::Add(5, Src::Imm((a + 1) as i32)));
                self.st(W::B8, rm(6, ci::FUNC as i32), Src::V(5));
                let rcs = c | ci::CIST_C | ci::CIST_NFAST;
                self.st(W::B4, rm(6, ci::CALLSTATUS as i32), Src::Imm(rcs as i32));
                // V5 = func + a + 1; stop = V5 + b; fake_top = stop + LUA_MINSTACK
                self.push(Op::Lea(
                    5,
                    M {
                        base: Base::Reg(5),
                        off: (b as i32) + rn_core::state::LUA_MINSTACK as i32,
                    },
                ));
                self.st(W::B8, rm(6, ci::TOP as i32), Src::V(5));
                self.st(W::B8, rm(6, ci::K as i32), Src::Imm(0));
                self.st(W::B8, thw(thr::CI), Src::V(6));
                self.ld(5, W::B8, rm(6, ci::FUNC as i32));
                self.push(Op::Add(5, Src::Imm(2)));
                self.st(W::B8, thw(thr::TOP), Src::V(5));
                // 8. Pass arg to `co` when `fw == 2`, and set `co.top` (V7 = fw, V8 = co.stack).
                self.ld(5, W::B8, rm(3, ci::FUNC as i32)); // yf
                self.br(Cc::Ne, 7, Src::Imm(2), no_arg_copy);
                self.push(Op::MovR(6, 5));
                self.push(Op::Shl(6, 4));
                self.push(Op::Add(6, Src::V(8)));
                if b == 2 {
                    self.st(W::B8, rm(6, 0), Src::Imm(0));
                    self.st(W::B8, rm(6, 8), Src::Imm(0));
                } else {
                    self.ld(7, W::B8, fr(a + 2, 0));
                    self.st(W::B8, rm(6, 0), Src::V(7));
                    self.ld(7, W::B8, fr(a + 2, 8));
                    self.st(W::B8, rm(6, 8), Src::V(7));
                }
                self.push(Op::Add(5, Src::Imm(1)));
                self.bind(no_arg_copy);
                self.st(W::B8, rm(1, thr::TOP as i32), Src::V(5));
                // 9. Update `co` state (`ci = prev`, `ncalls = nc + 1`, `prot_depth += 1`, `status = Ok`).
                self.st(W::B8, rm(1, thr::CI as i32), Src::V(0));
                self.ld(6, W::B4, thw(thr::NCALLS));
                self.push(Op::And(6, Src::Imm(0xffff)));
                self.push(Op::Add(6, Src::Imm(1)));
                self.st(W::B4, rm(1, thr::NCALLS as i32), Src::V(6));
                self.ld(6, W::B4, rm(1, thr::PROT_DEPTH as i32));
                self.push(Op::Add(6, Src::Imm(1)));
                self.st(W::B4, rm(1, thr::PROT_DEPTH as i32), Src::V(6));
                self.st(W::B1, rm(1, thr::STATUS as i32), Src::Imm(0));
                // 10. Move `co_base` -> `V3`, load `co_thunk` -> `V4`, switch via `Op::CallCo`!
                self.push(Op::MovR(3, 4));
                self.ld(
                    4,
                    W::B8,
                    M {
                        base: Base::Cnt,
                        off: co.co_thunk_off,
                    },
                );
                self.push(Op::CallCo);
                // 11. Reload resumer frame (in case GC inside `co` moved resumer's stack).
                self.push(Op::ReloadFrame {
                    stack_off: self.env.stack_off,
                });
                // 12. Check plain unhooked yield return (`V0 == YIELD_EXIT_CODE && resumer.hookmask == 0`).
                self.br(
                    Cc::Ne,
                    0,
                    Src::Imm(rn_core::jit_hooks::YIELD_EXIT_CODE as i32),
                    co_slow_fin,
                );
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: thw(thr::HOOKMASK),
                    imm: 0,
                    to: co_slow_fin,
                });
                // 13. Fast yield completion: mirror `coro.rs:1125-1140`.
                self.ld(1, W::B8, fr(a + 1, 8)); // V1 = co
                self.ld(4, W::B4, rm(1, thr::PROT_DEPTH as i32));
                self.push(Op::Sub(4, Src::Imm(1)));
                self.st(W::B4, rm(1, thr::PROT_DEPTH as i32), Src::V(4));
                self.ld(6, W::B4, thw(thr::NCALLS));
                self.push(Op::And(6, Src::Imm(0xffff)));
                self.push(Op::Add(6, Src::Imm(1)));
                self.st(W::B4, rm(1, thr::NCALLS as i32), Src::V(6));
                self.br(Cc::Ne, 4, Src::Imm(0), skip_tb);
                self.st(W::B1, rm(1, thr::THROW_BASE as i32), Src::Imm(0));
                self.bind(skip_tb);
                self.ld(2, W::B8, rm(1, thr::CI as i32)); // yci
                self.ld(3, W::B4, rm(2, ci::U2 as i32)); // n = yielded count
                self.ld(4, W::B8, rm(1, thr::TOP as i32));
                self.push(Op::Sub(4, Src::V(3))); // first = co.top - n
                self.st(W::B8, rm(1, thr::TOP as i32), Src::V(4));
                if c >= 2 {
                    self.st(W::B1, fr(a, 0), Src::Imm(i32::from(LUA_VTRUE)));
                }
                if c == 3 {
                    let yld_nil = self.label();
                    let yld_done = self.label();
                    self.br(Cc::Eq, 3, Src::Imm(0), yld_nil);
                    self.ld(6, W::B8, rm(1, self.env.stack_off));
                    self.push(Op::Shl(4, 4));
                    self.push(Op::Add(6, Src::V(4)));
                    self.ld(2, W::B8, rm(6, 0));
                    self.st(W::B8, fr(a + 1, 0), Src::V(2));
                    self.ld(2, W::B8, rm(6, 8));
                    self.st(W::B8, fr(a + 1, 8), Src::V(2));
                    self.push(Op::Jmp(yld_done));
                    self.bind(yld_nil);
                    self.st(W::B8, fr(a + 1, 0), Src::Imm(0));
                    self.st(W::B8, fr(a + 1, 8), Src::Imm(0));
                    self.bind(yld_done);
                }
                self.ld(6, W::B8, ciw(ci::FUNC));
                self.push(Op::Add(6, Src::Imm((a + c) as i32)));
                self.st(W::B8, thw(thr::TOP), Src::V(6));
                self.push(Op::Lea(6, ciw(0)));
                self.st(W::B8, thw(thr::CI), Src::V(6));
                // Jump straight to `*co.next_cell` (tier-1 or continuation trace behind the CALL)!
                self.push(Op::Mov(7, co.next_cell));
                self.ld(7, W::B8, rm(7, 0));
                self.br(Cc::Eq, 7, Src::Imm(0), leave);
                self.push(Op::JmpR(7));

                // Cold completion when `co` returned, errored, ran out of budget, changed frame, or resumer hooked.
                self.bind(co_slow_fin);
                let w_pack = a | (b << 8) | (c << 16);
                let fin_fn =
                    rn_core::jit_helpers::jit_t1_resume_finish as *const () as usize as u64;
                let (l_err, l_ret, l_fc, l_yld) =
                    (self.label(), self.label(), self.label(), self.label());
                self.br(Cc::Eq, 0, Src::Imm(JitExit::Error as i32), l_err);
                self.br(Cc::Eq, 0, Src::Imm(JitExit::Returned as i32), l_ret);
                self.br(Cc::Eq, 0, Src::Imm(JitExit::FrameChanged as i32), l_fc);
                self.br(
                    Cc::Eq,
                    0,
                    Src::Imm(rn_core::jit_hooks::YIELD_EXIT_CODE as i32),
                    l_yld,
                );
                for (lbl, code) in [
                    (None, JitExit::Continue as u32),
                    (Some(l_err), JitExit::Error as u32),
                    (Some(l_ret), JitExit::Returned as u32),
                    (Some(l_fc), JitExit::FrameChanged as u32),
                    (Some(l_yld), rn_core::jit_hooks::YIELD_EXIT_CODE),
                ] {
                    if let Some(l) = lbl {
                        self.bind(l);
                    }
                    self.push(Op::CallH {
                        f: fin_fn,
                        a: w_pack,
                        b: code,
                    });
                    self.br(Cc::Eq, 0, Src::Imm(H_DONE as i32), done);
                    self.push(Op::Jmp(err));
                }
                self.bind(call_helper);
            }
            self.push(Op::CallH {
                f: co.helper,
                a: a | (b << 8) | (c << 16),
                b: 0,
            });
            self.br(Cc::Eq, 0, Src::Imm(H_DONE as i32), done);
            self.br(Cc::Eq, 0, Src::Imm(H_ERR as i32), err);
            self.push(Op::Jmp(land));
            self.bind(err);
            self.push(Op::Ret(JitExit::Error as u32));
            self.bind(done);
            self.push(Op::ReloadFrame {
                stack_off: self.env.stack_off,
            });
            if !mutants::active("coswitch_hook_skip") {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: thw(thr::HOOKMASK),
                    imm: 0,
                    to: leave,
                });
            }
            self.push(Op::Mov(7, co.next_cell));
            self.ld(7, W::B8, rm(7, 0));
            self.br(Cc::Eq, 7, Src::Imm(0), leave);
            self.push(Op::JmpR(7));
            self.bind(leave);
            self.push(Op::Ret(JitExit::Continue as u32));
        } else {
            self.push(Op::CallH {
                f: co.helper,
                a: co.instr,
                b: 0,
            });
            let (done, err, leave) = (self.label(), self.label(), self.label());
            self.br(Cc::Eq, 0, Src::Imm(H_DONE as i32), done);
            self.br(Cc::Eq, 0, Src::Imm(H_ERR as i32), err);
            self.push(Op::Jmp(land));
            self.bind(err);
            self.push(Op::Ret(JitExit::Error as u32));
            self.bind(done);
            // the results are in place; the stack may have moved and a hook may have been set (what tier 1 does after a native callee)
            self.push(Op::ReloadFrame {
                stack_off: self.env.stack_off,
            });
            // (MUTANT `coswitch_hook_skip`: a hook set by the coroutine is not looked at)
            if !mutants::active("coswitch_hook_skip") {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: M {
                        base: Base::Thread,
                        off: thr::HOOKMASK as i32,
                    },
                    imm: 0,
                    to: leave,
                });
            }
            self.push(Op::Mov(7, co.next_cell));
            self.ld(
                7,
                W::B8,
                M {
                    base: Base::Reg(7),
                    off: 0,
                },
            );
            self.br(Cc::Eq, 7, Src::Imm(0), leave);
            self.push(Op::JmpR(7));
            // the interpreter continues behind the `CALL` (`savedpc` is set)
            self.bind(leave);
            self.push(Op::Ret(JitExit::Continue as u32));
        }
        // the refusal: nothing was changed, tier 1 performs the `CALL` (the plain stub's landing)
        self.bind(land);
        self.push(Op::Mov(7, es.land_addr));
        self.push(Op::JmpR(7));
    }

    /// Emits the stub of `plan` (the stub label is bound already).
    fn emit_stub(
        &mut self,
        snap: u32,
        entry: bool,
        es: &ExitSnap,
        plan: StubPlan,
        shared: &mut Option<L>,
    ) -> Result<(), AsmError> {
        match plan {
            StubPlan::SunkFrames { site, frame_cell } => {
                let generic_l = self.label();
                self.sunk_frame_stub(es, snap, generic_l, site, frame_cell)?;
                self.bind(generic_l);
                self.generic_stub(snap, entry, false, shared);
            }
            StubPlan::LinkMat => {
                let generic_l = self.label();
                self.link_mat_stub(es, snap, generic_l)?;
                self.bind(generic_l);
                self.generic_stub(snap, entry, false, shared);
            }
            StubPlan::Inline {
                frame_cell,
                mat,
                twin,
            } => {
                let generic_l = self.label();
                self.inline_stub(es, snap, generic_l, entry, frame_cell, mat)?;
                if twin {
                    // the generic twin the hot divert jumps to
                    self.bind(generic_l);
                    self.generic_stub(snap, entry, false, shared);
                }
            }
            StubPlan::Generic => self.generic_stub(snap, entry, false, shared),
        }
        Ok(())
    }

    /// S1 (`lazystub`): the deferred form of the stub of `snap` (its label is bound): a 5-byte `nop` and the generic stub tagged [`exit::EXIT_DEFER`]. At the first
    /// exit the handler assembles the stub of `plan` ([`assemble_deferred`]), patches the `nop` into `jmp stub` and resumes in the stub with the registers of the
    /// exit, so every exit runs the stub the eager assembly would have emitted. What the eager stub would have told the installer is told now (the
    /// double-counting `mat_stub`).
    fn defer_stub(&mut self, snap: u32, plan: StubPlan, label: L, shared: &mut Option<L>) {
        if let StubPlan::Inline { mat: Some(_), .. } = plan {
            if self.env.exit_cells != 0 && !mutants::active("lazystub_dbl_skip") {
                self.dbl.push(snap);
            }
        }
        if self.exit_stub_op() && self.twin_abs == 0 {
            // Section 111B-P (`denc`): the `nop` and the compact generic stub as one op (the same bytes)
            let l = *shared.get_or_insert_with(|| self.p.label());
            // (MUTANT `denc_defer_tag_lost`: the stub's exit number lacks the tag of a deferred exit)
            let tag = if mutants::active("denc_defer_tag_lost") {
                0
            } else {
                exit::EXIT_DEFER
            };
            self.push(Op::ExitStub {
                exitno: snap | tag,
                to: l,
                nop: true,
            });
        } else {
            self.push(Op::Pad(DEFER_PATCH_LEN as u8));
            self.generic_stub_flags(snap, exit::EXIT_DEFER, shared);
        }
        self.defer_g.push((snap, label));
    }

    fn generic_stub(&mut self, snap: u32, entry: bool, poll: bool, shared: &mut Option<L>) {
        let flags =
            if entry { exit::EXIT_ENTRY } else { 0 } | if poll { exit::EXIT_POLL } else { 0 };
        self.generic_stub_flags(snap, flags, shared);
    }

    /// Section 111B-P (`denc`): are the compact generic stubs emitted as [`Op::ExitStub`]? With the compact stubs of `gexit` (the exit number in
    /// `V7`, the jump to the trace's trampoline).
    fn exit_stub_op(&self) -> bool {
        self.env.denc
            && self.env.compact_exits
            && self.env.shared_exit == 0
            && self.env.shared_global != 0
    }

    fn generic_stub_flags(&mut self, snap: u32, flags: u32, shared: &mut Option<L>) {
        let exitno = snap | flags;
        if self.twin_abs != 0 {
            // S1: a deferred stub's generic twin jumps to the trace's shared exit routine (not a jump out of compiled code: `r14` is saved there)
            let ops = exit::generic_stub_ops(self.env.trace_id, exitno, self.twin_abs);
            self.push(ops[0]);
            self.push(ops[1]);
            self.push(ops[2]);
            self.push(KEEP_R14);
            self.push(ops[3]);
            return;
        }
        if self.env.compact_exits && self.env.shared_exit == 0 && self.env.shared_global != 0 {
            // Section 80.1 (`gexit` bit 1): `mov eax, exitno; jmp shared` (10 bytes instead of 27): the trampoline stores the exit and trace numbers
            if self.exit_stub_op() {
                let l = *shared.get_or_insert_with(|| self.p.label());
                self.push(Op::ExitStub {
                    exitno,
                    to: l,
                    nop: false,
                });
                return;
            }
            self.push(Op::Mov(7, u64::from(exitno)));
            let l = *shared.get_or_insert_with(|| self.p.label());
            self.push(Op::Jmp(l));
            return;
        }
        let ops = exit::generic_stub_ops(self.env.trace_id, exitno, self.env.shared_exit);
        self.push(ops[0]);
        self.push(ops[1]);
        if self.env.shared_exit != 0 {
            self.push(ops[2]);
            self.push(ops[3]);
        } else {
            let l = *shared.get_or_insert_with(|| self.p.label());
            self.push(Op::Jmp(l));
        }
    }

    /// H2: the inline stub of a frameful exit with a frame cell: hook test, exit counter (the handler is still called at the hot
    /// counts), slot stores, budget; then a non-zero cell continues in the side trace (frames stay virtual) and a zero cell rebuilds
    /// the inlined frames in place (`exit::frame_mat_ops`) and lands at the tier-1 label. No store happens before the last
    /// divert to the handler, which does the whole restore itself.
    fn mat_stub(
        &mut self,
        es: &ExitSnap,
        snap: u32,
        generic_l: L,
        site: super::cache::ExitSite,
        cell: u64,
    ) -> Result<(), AsmError> {
        use super::cache::ExitSite;
        self.dbl.push(snap);
        let full = exit::with_stub_labels(&mut self.p.nlabels, || {
            exit::inline_stub_ops_via(es, self.env.vb(), Some(cell))
        });
        let tail = exit::with_stub_labels(&mut self.p.nlabels, || {
            exit::inline_stub_ops_slots(es, &[], self.env.vb(), Some(cell))
        });
        assert!(full.ends_with(&tail), "inline stub layout");
        let head = &full[..full.len() - tail.len()];
        let addr = self.env.counters + 4 * u64::from(snap);
        let hot1 = self.env.hot_exit.clamp(1, i32::MAX as u32) as i32 - 1;
        // (An exit of a frame-cell stub is counted twice: by the inline counter and again by the handler it used to call
        // through the generic twin, so every counter value is even and the handler sees `old + 2`. This stub keeps those values:
        // it adds 2 itself and, when the handler is wanted, 1 (the handler adds the other 1).)
        let common = self.label();
        let unatt = self.label();
        let fix = self.label();
        // a side trace is attached: count and continue in it (no report: the handler had nothing to do for it)
        self.push(Op::Mov(7, cell));
        self.ld(7, W::B8, rm(7, 0));
        self.br(Cc::Eq, 7, Src::Imm(0), unatt);
        self.push(Op::Mov(7, addr));
        if self
            .chain_snaps
            .get(snap as usize)
            .copied()
            .unwrap_or(false)
        {
            // P3: the exit that makes the counter `CHAIN_EXITS` goes through the handler (the counter is even here: the handler adds the second 1 after `fix`
            // added the first). The handler re-bases the counter, so that the test comes up every `CHAIN_EXITS` exits (`cache::chain_check`)
            if !mutants::active("chain_stub_no_test") {
                self.push(Op::BrM {
                    cc: Cc::Eq,
                    w: W::B4,
                    m: rm(7, 0),
                    imm: exit::CHAIN_EXITS as i32 - 2,
                    to: fix,
                });
            }
        }
        self.push(Op::AddM {
            w: W::B4,
            m: rm(7, 0),
            imm: 2,
        });
        self.push(Op::Jmp(common));
        self.bind(unatt);
        // a hooked thread: the rebuilt frames need `trap = 1`
        {
            self.ld(
                7,
                W::B1,
                M {
                    base: Base::Thread,
                    off: rn_core::jit_hooks::thread::HOOKMASK as i32,
                },
            );
            self.br(Cc::Ne, 7, Src::Imm(0), generic_l);
        }
        self.push(Op::Mov(7, addr));
        match site {
            ExitSite::TypeGuard => {
                // the handler reports every exit from the threshold on (the flush rule)
                self.push(Op::BrM {
                    cc: Cc::Ge,
                    w: W::B4,
                    m: rm(7, 0),
                    imm: hot1 - 1,
                    to: fix,
                });
            }
            _ => {
                // the handler reports every `hot_exit`-th exit (the side-trace attempt and its retries)
                if !mutants::active("fmat_mask_skip") {
                    self.ld(7, W::B4, rm(7, 0));
                    // (H3-A: the mask also keeps the `Black` bit, so a blacklisted exit never compares equal)
                    self.push(Op::And(
                        7,
                        Src::Imm(
                            (self.env.hot_exit as i32 - 1) | super::cache::EXIT_BLACK_BIT as i32,
                        ),
                    ));
                    self.br(Cc::Eq, 7, Src::Imm(self.env.hot_exit as i32 - 2), fix);
                    self.push(Op::Mov(7, addr));
                }
            }
        }
        self.push(Op::AddM {
            w: W::B4,
            m: rm(7, 0),
            imm: 2,
        });
        self.bind(common);
        for op in head {
            self.push(*op);
        }
        let (last, rest) = tail.split_last().expect("stub tail");
        for op in rest {
            self.push(*op);
        }
        let mat_l = self.label();
        self.br(Cc::Eq, 7, Src::Imm(0), mat_l);
        self.push(*last);
        self.bind(mat_l);
        if self.env.lazy && !mutants::active("lazy_mat_no_leave") {
            // BUNDLE-K L1: the lazy frames below the root frame of the trace are completed before the inlined frames are rebuilt above it
            self.lazy_leave_seq(false, false);
        }
        // (the chain is rebuilt by a copy shared by the snapshots with the same frames: V5 = the innermost `savedpc`, V6 = the landing)
        self.push(Op::Mov(
            5,
            exit::frame_mat_innermost_pc(es, self.seg_code(es)),
        ));
        self.push(Op::Mov(6, es.land_addr));
        let key: Vec<MatKey> = es
            .frames
            .iter()
            .map(|f| {
                (
                    f.func_slot,
                    f.nresults,
                    f.call_pc,
                    f.code as usize,
                    f.k as usize,
                    f.maxstack,
                    f.tail,
                )
            })
            .collect();
        let shared = self.mat_label(key, es, self.env.lazy);
        self.push(Op::Jmp(shared));
        // the exit the handler is wanted for: it counts it (the second 1)
        self.bind(fix);
        self.push(Op::Mov(7, addr));
        self.push(Op::AddM {
            w: W::B4,
            m: rm(7, 0),
            imm: 1,
        });
        self.push(Op::Jmp(generic_l));
        Ok(())
    }

    /// N3b: the inline stub of the frame-linking exit of a side trace (the "re-push"): hook test (a hooked thread goes through the handler),
    /// slot stores and budget, then the shared frame rebuild (`exit::frame_mat_shared_ops`) with the landing `V6` = the content of the
    /// link target's dispatch cell (read now: it is whatever tier 1 would reach, a root trace entry or the tier-1 label).
    /// Wave 38: omit the unused per-exit counter RMW on compiled `LinkMat` stubs (no side-trace or hot policy reads it).
    fn link_mat_stub(&mut self, es: &ExitSnap, snap: u32, generic_l: L) -> Result<(), AsmError> {
        self.ld(
            7,
            W::B1,
            M {
                base: Base::Thread,
                off: rn_core::jit_hooks::thread::HOOKMASK as i32,
            },
        );
        self.br(Cc::Ne, 7, Src::Imm(0), generic_l);
        let full = exit::with_stub_labels(&mut self.p.nlabels, || {
            exit::inline_stub_ops_via(es, self.env.vb(), None)
        });
        // (the last two ops are `Mov V7, land; JmpR V7`)
        for op in &full[..full.len() - 2] {
            self.push(*op);
        }
        self.push(Op::Mov(
            5,
            exit::frame_link_innermost_pc(es, self.seg_code(es)),
        ));
        let (target, through) = exit::frame_link_target(es);
        let key: Vec<MatKey> = es
            .frames
            .iter()
            .map(|f| {
                (
                    f.func_slot,
                    f.nresults,
                    f.call_pc,
                    f.code as usize,
                    f.k as usize,
                    f.maxstack,
                    f.tail,
                )
            })
            .collect();
        let shared = self.mat_label(key, es, self.env.lazy);
        if through
            && self.env.frame_link_e2_cell != 0
            && self.env.frame_link_e2_sig != 0
            && snap == self.env.frame_link_snap
        {
            let slow = self.label();
            if let Some(off) = self.env.poll_off {
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: M {
                        base: Base::Cnt,
                        off,
                    },
                    imm: 0,
                    to: slow,
                });
            } else if self.env.interrupt != 0 {
                self.push(Op::Mov(7, self.env.interrupt));
                self.push(Op::BrM {
                    cc: Cc::Ne,
                    w: W::B1,
                    m: rm(7, 0),
                    imm: 0,
                    to: slow,
                });
            }
            self.push(Op::Mov(7, self.env.frame_link_e2_cell));
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B4,
                m: rm(
                    7,
                    (super::cache::head_off::E2SIG - super::cache::head_off::E2) as i32,
                ),
                imm: self.env.frame_link_e2_sig as i32,
                to: slow,
            });
            let (need_e, need_d) = exit::e2_room(self.env.frame_link_e2_sig);
            let base_off = es.frames.last().map_or(0, |f| f.func_slot + 1);
            let pop_delta = self
                .ir
                .segs
                .iter()
                .find(|s| s.pops == es.seg_pops)
                .map_or(0, |s| s.shift);
            let room_ok = self.env.guarddiet
                && !self.env.lazy
                && ((es.seg_pops == 0
                    && self.env.room_have.0 >= base_off.saturating_add(need_e)
                    && usize::from(self.env.room_have.1) >= es.frames.len() + usize::from(need_d))
                    || (es.seg_pops > 0
                        && es.frames.len() <= usize::from(es.seg_pops)
                        && base_off <= pop_delta
                        && need_d == 0
                        && self.env.room_have.0 >= need_e));
            // Wave 40: `frame_mat_shared_ops` (`shared`) takes `savedpc` in `V5`, which aliases
            // `ra::BUDGET_GPR == 5`. Only take `e2n` here when `e2n` does not expect `BUDGET_GPR`
            // live on entry; otherwise use `e2`, which reloads `BUDGET_GPR` after `shared` stores
            // `ci.savedpc`.
            if room_ok && self.env.budget_reg != Some(super::ra::BUDGET_GPR) {
                self.ld(
                    6,
                    W::B8,
                    rm(
                        7,
                        (super::cache::head_off::E2N - super::cache::head_off::E2) as i32,
                    ),
                );
                self.br(Cc::Eq, 6, Src::Imm(0), slow);
            } else {
                self.ld(6, W::B8, rm(7, 0));
            }
            self.push(Op::Jmp(shared));
            self.bind(slow);
            self.push(Op::Mov(7, target));
            self.ld(6, W::B8, rm(7, 0));
            self.push(Op::Jmp(shared));
        } else {
            self.push(Op::Mov(7, target));
            if through {
                self.ld(6, W::B8, rm(7, 0));
            } else {
                self.push(Op::MovR(6, 7));
            }
            self.push(Op::Jmp(shared));
        }
        Ok(())
    }

    /// J1-2: the inline stub of a frameful exit that materialises sunk tables (see `stubs_and_tail`). The hot divert and the counter follow
    /// the `fmat` stub of the same site class (`mat_stub`) but count once per exit (no second count): a TypeGuard exit goes through the
    /// handler from the threshold on (the flush rule), any other exit every `hot_exit`-th time (the side-trace attempt and its retries,
    /// never when blacklisted). SINK-F: with a frame cell (`frame_cell`) a side trace may be attached; then the stub counts, stores the slots,
    /// materialises and jumps through the cell (read after the helper: a flush by its policy leaves 0 or the tier-1 landing, and the frames are rebuilt).
    fn sunk_frame_stub(
        &mut self,
        es: &ExitSnap,
        snap: u32,
        generic_l: L,
        site: super::cache::ExitSite,
        frame_cell: bool,
    ) -> Result<(), AsmError> {
        use super::cache::ExitSite;
        let addr = self.env.counters + 4 * u64::from(snap);
        let hot1 = self.env.hot_exit.clamp(1, i32::MAX as u32) as i32 - 1;
        // SINK-F: a snapshot with a frame cell may have a side trace attached (cell != 0): count (and keep the pre-roll test of the ineffective
        // rule) and go on to the slot stores and the helper; the jump through the cell after it keeps the frames virtual
        let cell = (self.env.exit_cells != 0 && frame_cell)
            .then(|| self.env.exit_cells + 8 * u64::from(snap));
        // Section 52 (`sinkmm`): metamethod frames are never rebuilt by this stub (the shared frame rebuild knows only plain and tail frames)
        let mm = es.frames.iter().any(|f| f.mm);
        assert!(!mm || cell.is_some(), "sinkmm stub without a frame cell");
        let common = self.label();
        if let Some(c) = cell {
            let unatt = self.label();
            self.push(Op::Mov(7, c));
            self.ld(7, W::B8, rm(7, 0));
            self.br(Cc::Eq, 7, Src::Imm(0), unatt);
            self.push(Op::Mov(7, addr));
            if self.pre_snaps[snap as usize] {
                self.ld(7, W::B4, rm(7, 0));
                self.push(Op::And(7, Src::Imm(exit::INEFF_EXITS as i32 - 1)));
                self.br(Cc::Eq, 7, Src::Imm(exit::INEFF_EXITS as i32 - 1), generic_l);
                self.push(Op::Mov(7, addr));
            }
            self.push(Op::AddM {
                w: W::B4,
                m: rm(7, 0),
                imm: 1,
            });
            if mutants::active("sunkframe_cell_nomat") {
                // (MUTANT: the side trace is entered without the slot stores and the tables)
                self.push(Op::Mov(7, c));
                self.ld(7, W::B8, rm(7, 0));
                self.push(Op::JmpR(7));
            }
            self.push(Op::Jmp(common));
            self.bind(unatt);
            if mm && !mutants::active("sinkmm_unatt_inline") {
                // Section 52 (`sinkmm`): without a side trace the metamethod frames must be rebuilt (`nCcalls`, `CIST_MMRET`, `ctx`): the handler does it
                self.push(Op::Jmp(generic_l));
            }
        }
        // a hooked thread: the rebuilt frames need `trap = 1`, and a hook may look at the stack: the handler does it all
        self.ld(
            7,
            W::B1,
            M {
                base: Base::Thread,
                off: rn_core::jit_hooks::thread::HOOKMASK as i32,
            },
        );
        self.br(Cc::Ne, 7, Src::Imm(0), generic_l);
        self.push(Op::Mov(7, addr));
        match site {
            ExitSite::TypeGuard => {
                self.push(Op::BrM {
                    cc: Cc::Ge,
                    w: W::B4,
                    m: rm(7, 0),
                    imm: hot1,
                    to: generic_l,
                });
            }
            _ => {
                self.ld(7, W::B4, rm(7, 0));
                self.push(Op::And(
                    7,
                    Src::Imm((self.env.hot_exit as i32 - 1) | super::cache::EXIT_BLACK_BIT as i32),
                ));
                self.br(Cc::Eq, 7, Src::Imm(hot1), generic_l);
                self.push(Op::Mov(7, addr));
            }
        }
        if self.pre_snaps[snap as usize] {
            // Q2: every INEFF_EXITS-th exit of a pre-roll site goes through the handler (the ineffective-trace rule, `cache::pre_exit_check`;
            // the handler counts that exit, so divert before the store)
            self.push(Op::Mov(7, addr));
            self.ld(7, W::B4, rm(7, 0));
            self.push(Op::And(7, Src::Imm(exit::INEFF_EXITS as i32 - 1)));
            self.br(Cc::Eq, 7, Src::Imm(exit::INEFF_EXITS as i32 - 1), generic_l);
            self.push(Op::Mov(7, addr));
        }
        self.push(Op::AddM {
            w: W::B4,
            m: rm(7, 0),
            imm: 1,
        });
        self.bind(common);
        // the slot stores and the budget of a frameless exit (the helper needs the frame slots in place, the frames come after)
        let mut flat = es.clone();
        flat.frames.clear();
        let full = exit::with_stub_labels(&mut self.p.nlabels, || {
            exit::inline_stub_ops_via(&flat, self.env.vb(), None)
        });
        let mut bare = flat.clone();
        bare.slots.clear();
        let tail = exit::with_stub_labels(&mut self.p.nlabels, || {
            exit::inline_stub_ops_via(&bare, self.env.vb(), None)
        });
        assert!(full.ends_with(&tail), "inline stub layout");
        // (the last two ops of the tail are `Mov V7, land; JmpR V7`)
        for op in &full[..full.len() - 2] {
            self.push(*op);
        }
        for op in exit::sunk_save_ops(es) {
            self.push(op);
        }
        if let Some(c) = cell {
            self.replay_path(es, snap, c);
        }
        let err = self.label();
        self.push(Op::CallH {
            f: self.env.mat_fn,
            a: snap,
            b: self.env.trace_id,
        });
        if !mutants::active("sinkstub_err_ignored") {
            self.push(Op::Br {
                cc: Cc::Ne,
                a: 0,
                b: Src::Imm(0),
                to: err,
            });
        }
        if mm {
            // Section 52 (`sinkmm`): the helper read the cell after its own bookkeeping: `2` = no side trace is attached any more (a flush), it rebuilt the
            // frames (`exit::restore_chain`, metamethod frames included) and the stub lands in tier 1 in the innermost frame; `0` = continue in the side trace
            let chain = self.label();
            self.push(Op::Br {
                cc: Cc::Eq,
                a: 0,
                b: Src::Imm(2),
                to: chain,
            });
            let c = cell.expect("checked above");
            self.push(Op::Mov(7, c));
            self.ld(7, W::B8, rm(7, 0));
            self.push(Op::JmpR(7));
            self.bind(chain);
            self.ld(
                1,
                W::B8,
                M {
                    base: Base::Thread,
                    off: rn_core::jit_hooks::thread::CI as i32,
                },
            );
            self.push(Op::SetCi(1));
            self.push(Op::ReloadFrame {
                stack_off: self.env.stack_off,
            });
            self.ld(
                4,
                W::B8,
                rm(1, rn_core::jit_layout::callinfo::KCACHE as i32),
            );
            self.push(Op::SetK(4));
            self.push(Op::Mov(7, es.land_addr));
            self.push(Op::JmpR(7));
            self.bind(err);
            self.push(Op::Ret(rn_core::jit_hooks::JitExit::Error as u32));
            return Ok(());
        }
        // the chain is rebuilt by a copy shared by the snapshots with the same frames (V5 = the innermost `savedpc`, V6 = the landing)
        self.push(Op::Mov(
            5,
            exit::frame_mat_innermost_pc(es, self.seg_code(es)),
        ));
        self.push(Op::Mov(6, es.land_addr));
        if let Some(c) = cell {
            // the tables exist: a side trace continues with the frames virtual. The cell is read AFTER the helper, whose policy may have flushed the
            // family: the cell is then 0 or the tier-1 landing again (as the handler tests it), and the frames are rebuilt below
            let rebuild = self.label();
            self.push(Op::Mov(7, c));
            self.ld(7, W::B8, rm(7, 0));
            self.br(Cc::Eq, 7, Src::Imm(0), rebuild);
            self.br(Cc::Eq, 7, Src::V(6), rebuild);
            self.push(Op::JmpR(7));
            self.bind(rebuild);
        }
        let key: Vec<MatKey> = es
            .frames
            .iter()
            .map(|f| {
                (
                    f.func_slot,
                    f.nresults,
                    f.call_pc,
                    f.code as usize,
                    f.k as usize,
                    f.maxstack,
                    f.tail,
                )
            })
            .collect();
        let shared = self.mat_label(key, es, true);
        self.push(Op::Jmp(shared));
        // a host allocation failed: the helper rebuilt the frames (`restore_chain`) and recorded the memory error
        self.bind(err);
        self.push(Op::Ret(rn_core::jit_hooks::JitExit::Error as u32));
        Ok(())
    }

    /// Section 52 (`resink`): the path of a materialising stub into a side trace that keeps the exit's sunk tables sunk: after the slot stores, the budget and
    /// the save ops, the cell is compared with the exit's replay cell (nonzero and equal: the side trace attached now is the one that replays); then the
    /// field values go into the replay words and the stub jumps through the cell without the helper. Otherwise control continues at the helper call.
    fn replay_path(&mut self, es: &ExitSnap, snap: u32, cell: u64) {
        if self.env.exit_rcells == 0 || exit::replay_tabs(es).is_none() {
            return;
        }
        let rc = self.env.exit_rcells + 8 * u64::from(snap);
        let mat = self.label();
        self.push(Op::Mov(7, cell));
        self.ld(7, W::B8, rm(7, 0));
        self.push(Op::Mov(6, rc));
        self.ld(6, W::B8, rm(6, 0));
        self.br(Cc::Eq, 6, Src::Imm(0), mat);
        if !mutants::active("resink_flag_ignored") {
            self.br(Cc::Ne, 7, Src::V(6), mat);
        }
        // (the copies use `V6` only: `V7` still holds the cell)
        for op in exit::replay_copy_ops(es) {
            self.push(op);
        }
        self.push(Op::JmpR(7));
        self.bind(mat);
    }

    /// N2a: the code pointer of the root frame of `es`'s segment (`env.root_code` for segment 0).
    fn seg_code(&self, es: &ExitSnap) -> u64 {
        if es.root_code.is_null() {
            self.env.root_code
        } else {
            es.root_code as usize as u64
        }
    }

    /// The label of the shared frame-rebuild copy for `key` (the frames) with the segment's root code of `es`.
    fn mat_label(&mut self, key: Vec<MatKey>, es: &ExitSnap, reload_frame: bool) -> L {
        let code = self.seg_code(es);
        // S1: a deferred stub reuses the copy an earlier deferred stub of the trace placed (one hot copy per chain, as in the eager layout)
        if let Some(&(_, _, _, addr)) = self
            .dshared
            .chains
            .iter()
            .find(|(k, c, r, _)| *k == key && *c == code && *r == reload_frame)
        {
            return self.tramp(addr);
        }
        if let Some(i) = (0..self.mat_shared.len())
            .find(|&i| self.mat_shared[i].0 == key && self.mat_codes[i] == (code, reload_frame))
        {
            return self.mat_shared[i].1;
        }
        let l = self.label();
        self.mat_shared.push((key, l));
        self.mat_frames.push(es.frames.clone());
        self.mat_codes.push((code, reload_frame));
        l
    }

    /// The inline stub of `snap` with the exit counter and the hot divert to `generic_l` (7.6).
    /// R1 (half A): the carry path of an exit stub: when the carry cell at `ac` is set (a side trace compiled for register-carried entry is attached), the
    /// stub stores nothing but the tags the stack does not hold, adds the refund to the budget register and jumps to the carry entry with every value where the
    /// exit map has it; else control continues at `normal`.
    fn emit_carry_path(&mut self, es: &ExitSnap, ac: u64, normal: L) {
        self.push(Op::Mov(7, ac));
        self.ld(7, W::B8, rm(7, 0));
        self.br(Cc::Eq, 7, Src::Imm(0), normal);
        // the payloads travel in registers; a tag the stack does not hold already is stored (the side trace's tag elision and the proofs of its link rest on
        // the stack tags of the exit map being right)
        if !mutants::active("carry_exit_tag_skip") {
            for e in &es.slots {
                if !exit::tag_store_redundant(es, e) {
                    self.st(W::B8, fm(e.slot, 0), Src::Imm(i32::from(e.tag)));
                    match e.src {
                        ValSrc::Reg(r) => self.st(W::B8, fm(e.slot, 8), Src::V(r)),
                        ValSrc::Xmm(x) => self.push(Op::StF {
                            m: fm(e.slot, 8),
                            src: x,
                        }),
                        ValSrc::Spill(k) => {
                            self.ld(7, W::B8, spill_m(k));
                            self.st(W::B8, fm(e.slot, 8), Src::V(7));
                        }
                        ValSrc::Stack(a) => {
                            // (section 77.6: a home; no entry writes slot `a`)
                            self.ld(7, W::B8, fm(a, 8));
                            self.st(W::B8, fm(e.slot, 8), Src::V(7));
                        }
                        ValSrc::Imm(_) => unreachable!("checked by the eligibility test"),
                    }
                }
            }
        }
        if es.refund != 0 {
            let r = self
                .env
                .budget_reg
                .expect("checked by the eligibility test");
            self.push(Op::Add(r, Src::Imm(es.refund)));
        }
        // (`V7` held the cell: the spill copies above used it; load it again)
        self.push(Op::Mov(7, ac));
        self.ld(7, W::B8, rm(7, 0));
        self.push(Op::JmpR(7));
    }

    /// Section 136X.2: the counter facts of the plain inline stub of `snap` ([`InlineCount`]), shared by its emission and by [`deferred_count`].
    fn inline_count(
        &self,
        es: &ExitSnap,
        snap: u32,
        entry_check: bool,
        frame_cell: bool,
    ) -> InlineCount {
        let cell = self.env.exit_cells != 0;
        // (only through the counter's divert: a pre-roll site or a chain site spends its counter test on its own rules, and an inline carry test would cost every exit)
        let carry_ok = self.env.carry_exits
            && self.env.counters != 0
            && !self
                .chain_snaps
                .get(snap as usize)
                .copied()
                .unwrap_or(false)
            && cell
            && !entry_check
            && !frame_cell
            && es.frames.is_empty()
            && es.sunk.is_empty()
            && es.top.is_none()
            && es.usable
            && self.env.budget_reg.is_some()
            && !es.slots.iter().any(|s| {
                // (section 77.6: a home's entry has no register to carry)
                matches!(s.src, ValSrc::Reg(10) | ValSrc::Imm(_) | ValSrc::Stack(_))
                    || s.tag == exit::TAG_DYN_STR
                    || s.tag == exit::TAG_DYN_NUM
                    || s.tag == exit::TAG_NEG_INT
            });
        // a scratch register that no slot of this snapshot reads
        // (section 108.1: and no kind of a dynamic number: a slot's or a sunk field's)
        let mut used = 0u32;
        let mut note = |src: ValSrc| {
            if let ValSrc::Reg(r) = src {
                used |= 1 << r;
            }
        };
        for s in &es.slots {
            note(s.src);
            note(s.k);
        }
        for t in &es.sunk {
            for f in &t.fields {
                note(f.src);
                note(f.k);
            }
            if let Some(m) = t.mt {
                note(m.1);
            }
        }
        let sr = [0u8, 1, 2, 3, 4, 5, 6, 8]
            .into_iter()
            .find(|r| used & (1 << r) == 0 && Some(*r) != self.env.budget_reg);
        let pre_site = !entry_check && self.pre_snaps[snap as usize];
        // P3: a frameless callee-guard exit (no frame cell: counts once per exit) diverts to the handler when the counter reaches `CHAIN_EXITS` (the handler re-bases it)
        let chain_site = !pre_site
            && !entry_check
            && !frame_cell
            && es.frames.is_empty()
            && es.sunk.is_empty()
            && self
                .chain_snaps
                .get(snap as usize)
                .copied()
                .unwrap_or(false);
        InlineCount {
            counting: self.env.counters != 0,
            sr,
            pre_site,
            chain_site,
            carry_ok,
        }
    }

    fn inline_stub(
        &mut self,
        es: &ExitSnap,
        snap: u32,
        generic_l: L,
        entry_check: bool,
        frame_cell: bool,
        mat: Option<super::cache::ExitSite>,
    ) -> Result<(), AsmError> {
        let cell = (self.env.exit_cells != 0).then(|| self.env.exit_cells + 8 * u64::from(snap));
        if let (Some(site), Some(c)) = (mat, cell) {
            return self.mat_stub(es, snap, generic_l, site, c);
        }
        let tail = exit::with_stub_labels(&mut self.p.nlabels, || {
            exit::inline_stub_ops_slots(es, &[], self.env.vb(), cell)
        });
        // R1: the dense entries of a root (`SlotRestore::dense`) are stored behind a test of `HeadData::stale` (cold block), not on every exit
        let dense_on = self.env.stale_flag != 0 && es.slots.iter().any(|s| s.dense);
        let mut dense_ops: Vec<Op> = Vec::new();
        let full = if dense_on {
            let dense: Vec<SlotRestore> = es.slots.iter().filter(|s| s.dense).copied().collect();
            let plain: Vec<SlotRestore> = es.slots.iter().filter(|s| !s.dense).copied().collect();
            let fd = exit::with_stub_labels(&mut self.p.nlabels, || {
                exit::inline_stub_ops_slots(es, &dense, self.env.vb(), cell)
            });
            assert!(fd.ends_with(&tail), "inline stub layout");
            dense_ops = fd[..fd.len() - tail.len()].to_vec();
            exit::with_stub_labels(&mut self.p.nlabels, || {
                exit::inline_stub_ops_slots(es, &plain, self.env.vb(), cell)
            })
        } else {
            exit::with_stub_labels(&mut self.p.nlabels, || {
                exit::inline_stub_ops_via(es, self.env.vb(), cell)
            })
        };
        assert!(full.ends_with(&tail), "inline stub layout");
        let head = &full[..full.len() - tail.len()];
        // R1: the carry path of the stub (see below)
        // (only through the counter's divert: a pre-roll site or a chain site spends its counter test on its own rules, and an inline carry test would cost every exit)
        let ic = self.inline_count(es, snap, entry_check, frame_cell);
        let carry_ok = ic.carry_ok;
        // R1 (half A): `regcarry` leaves the exit's counter at the divert value once a side trace compiled for register-carried entry is attached
        // (`cache::install`): the equality test against it then lands in the cold block that looks at the carry cell, and the carry path costs the
        // other exits nothing. (An exit that takes the carry path is not counted: the counter stays at the divert value.)
        let slow_l: Option<L> = carry_ok.then(|| self.label());
        if self.env.counters != 0 {
            let addr = self.env.counters + 4 * u64::from(snap);
            let sr = ic.sr;
            let hot1 = self.env.hot_exit.clamp(1, i32::MAX as u32) as i32 - 1;
            // P-L: the counter lives in memory (`cmp [ctr], hot-1; je divert; add [ctr], 1`: three ops, V7 only) except at
            // a pre-roll site (Q2), whose `And` test needs the value in a register
            let (pre_site, chain_site) = (ic.pre_site, ic.chain_site);
            if let (true, Some(sr)) = (pre_site, sr) {
                self.push(Op::Mov(7, addr));
                self.ld(sr, W::B4, rm(7, 0));
                // `Eq`: the divert fires exactly once (the handler's count reaches `hot_exit`); afterwards the inline path
                // counts on (a `Ge` here would send every later exit through the handler)
                self.br(Cc::Eq, sr, Src::Imm(hot1), slow_l.unwrap_or(generic_l));
                if !entry_check && self.pre_snaps[snap as usize] {
                    // Q2: every INEFF_EXITS-th exit of a pre-roll site goes through the handler (the ineffective-trace
                    // rule, `cache::pre_exit_check`); the handler counts that exit, so divert before the store
                    self.push(Op::And(sr, Src::Imm(exit::INEFF_EXITS as i32 - 1)));
                    self.br(
                        Cc::Eq,
                        sr,
                        Src::Imm(exit::INEFF_EXITS as i32 - 1),
                        generic_l,
                    );
                    self.ld(sr, W::B4, rm(7, 0));
                }
                self.push(Op::Add(sr, Src::Imm(1)));
                self.st(W::B4, rm(7, 0), Src::V(sr));
            } else {
                if pre_site {
                    return incons("no scratch register for the exit counter of a pre-roll site");
                }
                self.push(Op::Mov(7, addr));
                if !mutants::active("exit_mem_counter_no_divert") {
                    self.push(Op::BrM {
                        cc: Cc::Eq,
                        w: W::B4,
                        m: rm(7, 0),
                        imm: hot1,
                        to: slow_l.unwrap_or(generic_l),
                    });
                }
                if chain_site && !mutants::active("chain_stub_no_test") {
                    self.push(Op::BrM {
                        cc: Cc::Eq,
                        w: W::B4,
                        m: rm(7, 0),
                        imm: exit::CHAIN_EXITS as i32 - 1,
                        to: generic_l,
                    });
                }
                if !mutants::active("exit_mem_counter_no_count") {
                    self.push(Op::AddM {
                        w: W::B4,
                        m: rm(7, 0),
                        imm: 1,
                    });
                }
            }
        }
        if carry_ok {
            // R1: a side trace compiled for register-carried entry takes over with the values where the exit map has them (the budget register
            // holds `vb`; the stub's `vb + refund` goes to the register instead of the budget word)
            let ac = self.env.exit_cells + 8 * (self.snaps.len() as u64 + u64::from(snap));
            let Some(l) = slow_l else {
                return incons("a carrying exit stub without its counter divert");
            };
            self.carry_slow.push((l, generic_l, ac, es.clone()));
        }
        if let (true, Some(c)) = (frame_cell, cell) {
            // S1: an exit with virtual-able frames continues through its cell only once a side trace is attached (the cell
            // starts at 0): until then the generic twin restores the frames. The test comes before any store: the twin
            // does the whole restore (and the budget) itself.
            if !mutants::active("frame_cell_no_test") {
                self.push(Op::Mov(7, c));
                self.ld(7, W::B8, rm(7, 0));
                self.br(Cc::Eq, 7, Src::Imm(0), generic_l);
            }
        }
        if dense_on {
            // R1: a carrying link has left the stack slots of the dense entries stale: store them (and clear the flag) in the cold block, else skip
            let (cold, back) = (self.label(), self.label());
            self.push(Op::Mov(7, self.env.stale_flag));
            self.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B4,
                m: rm(7, 0),
                imm: 0,
                to: cold,
            });
            self.bind(back);
            self.dense_cold.push((cold, back, dense_ops));
        }
        for op in head {
            self.push(*op);
        }
        if entry_check {
            // an entry check has an empty map: every register is free here
            self.entry_threshold_ops();
        }
        if !es.sunk.is_empty() {
            // J1-2: the budget is stored and the registers the sunk tables read are in the exit area before the helper call (it
            // clobbers every register); the jump through the cell comes after it (a policy flush in the helper may have changed the cell)
            let jump = if cell.is_some() { 3 } else { 2 };
            let (pre, fin) = tail.split_at(tail.len() - jump);
            for op in pre {
                self.push(*op);
            }
            for op in exit::sunk_save_ops(es) {
                self.push(op);
            }
            if let Some(c) = cell {
                self.replay_path(es, snap, c);
            }
            let err = self.label();
            self.push(Op::CallH {
                f: self.env.mat_fn,
                a: snap,
                b: self.env.trace_id,
            });
            if !mutants::active("sinkstub_err_ignored") {
                self.push(Op::Br {
                    cc: Cc::Ne,
                    a: 0,
                    b: Src::Imm(0),
                    to: err,
                });
            }
            for op in fin {
                self.push(*op);
            }
            // a host allocation failed: the helper left the frame at the exit's pc and recorded the memory error
            self.bind(err);
            self.push(Op::Ret(rn_core::jit_hooks::JitExit::Error as u32));
            return Ok(());
        }
        if self.env.lazy && cell.is_some() && !mutants::active("lazy_stub_no_leave") {
            // BUNDLE-K L1: a side trace attached to the exit continues in the region (lazy frames stay lazy: it is lazy-aware); the
            // tier-1 landing is entered after the chain is completed. V6 is dead after the slot and budget stores.
            let (last, rest) = tail.split_last().expect("stub tail");
            for op in rest {
                self.push(*op);
            }
            let leave = self.lz_leave_label(false);
            self.push(Op::Mov(6, es.land_addr));
            self.br(Cc::Eq, 7, Src::V(6), leave);
            self.push(*last);
            return Ok(());
        }
        for op in &tail {
            self.push(*op);
        }
        Ok(())
    }
}

// ---- driver support (test-only install path; PI replaces it with a per-proto pc map in `TrProto`) ---------------------

/// Support for tests and for the pipeline driver until `cache` keeps a per-prototype pc -> address map.
#[doc(hidden)]
#[path = "fuse.rs"]
pub mod fuse;

#[path = "facts.rs"]
pub(crate) mod facts;
#[path = "fastemit.rs"]
pub(crate) mod fastemit;

pub mod support {
    use crate::lower::{lower_ex, LowerCfg};
    use crate::tr::cache::{emit_dispatch, Dispatch, DispatchCfg, TrMode};
    use crate::{rt, x86};
    use rn_core::func::Proto;
    use rn_core::jit_hooks;
    use rn_core::state::State;

    /// The absolute tier-1 address of the label of every pc (`None` for a dead pc) of the compiled prototype whose
    /// `Proto` is at `proto_key` (a `ProtoKey`). The code is re-derived exactly as `rt::compile_inner` produced it (the
    /// same lowering over the same trace table) and **compared byte for byte with the placed block**; `Err` names the
    /// difference. Needs `trace` mode on in the state that compiled the prototype.
    ///
    /// # Safety
    /// `proto_key` must be the address of a live `Proto` of `st`'s heap that has been compiled by `st`'s compiler.
    pub unsafe fn tier1_pc_addrs(
        st: &mut State,
        proto_key: usize,
    ) -> Result<Vec<Option<u64>>, String> {
        // SAFETY: contract.
        let p: &Proto = unsafe { &*(proto_key as *const Proto) };
        let jp = p.jit.get() as usize;
        if jp <= rt::NOJIT {
            return Err("prototype is not compiled".into());
        }
        // SAFETY: a compiled prototype's `jit` is its live descriptor (contract).
        let jpr = unsafe { &*(jp as *const rt::JitProto) };
        let base = jpr.hdr.base_m1 + 1;
        let dp = rt::data_ptr(st);
        // SAFETY: the per-state data is live; no other reference is held.
        let d = unsafe { &mut *dp };
        let mut env = rt::call_env(st, d);
        if !jpr.used_t1_stubs {
            env.t1_stubs_off = 0;
        }
        // section 121D: the inline-cache cells of the placed code (their address is embedded in it)
        env.ic = rt::ic_env(jpr, d);
        let cfg = LowerCfg {
            code_addr: p.code_ptr() as usize,
            interrupt_addr: jit_hooks::interrupt_flag_addr(),
            calls: Some(env),
            consts: p.k(),
            t15_warmup: None,
        };
        // SAFETY: as above.
        let d = unsafe { &*dp };
        let mut dis = (d.tr.cfg.mode != TrMode::Off).then(|| {
            Dispatch::new(
                DispatchCfg {
                    hot: d.tr.cfg.hot_loop,
                    always: d.tr.cfg.mode == TrMode::Always,
                    tracemove: d.tr.cfg.opts.tracemove,
                    pfam: d.tr.cfg.limits.pfam,
                    seed: (p.linedefined as u32) ^ ((p.code().len() as u32) << 16),
                    line: p.linedefined,
                    fn_root: (d.tr.cfg.limits.fnroot != 0 || d.tr.cfg.limits.recnat != 0)
                        && !p.is_vararg(),
                    recnat: d.tr.cfg.limits.recnat != 0,
                    lazy: d.tr.cfg.limits.lazyci != 0,
                    lazy_any: d.tr.cfg.limits.lazyci >= 2,
                    lazy_loop: d.tr.cfg.limits.lazyloop != 0,
                    fn_loops: d.tr.cfg.limits.recany != 0,
                    rec_any: d.tr.cfg.limits.recany != 0,
                    c_entered: d.tr.centry.contains(&(p.code_ptr() as usize)),
                    fn_tail: d.tr.cfg.limits.fnleaf & 4096 != 0,
                },
                jpr.tr.as_deref(),
            )
        });
        // S73: the real compile publishes the dead registers for the typed landing labels; the re-derivation must see the same set
        rt::set_land_dead(d, p);
        let _land_guard = rt::LandDeadGuard;
        let low = match dis.as_mut() {
            Some(dis) => {
                let mut hook = |cx: &mut crate::lower::Cx<'_>,
                                env: &crate::lower::RegionEnv<'_>| {
                    emit_dispatch(cx, env, dis)
                };
                lower_ex(p.code(), cfg, Some(&mut hook), false)
            }
            None => lower_ex(p.code(), cfg, None, false),
        }
        .ok_or("the prototype does not lower")?;
        // (section 76.10: the helper trampolines as the real compile had them)
        let em = x86::with_tier1(env.t1exit & 2 != 0, || x86::emit(&low.prog))
            .map_err(|e| format!("emit: {e:?}"))?;
        if em.code.len() > jpr.block.size() {
            return Err("the re-derived tier-1 code is larger than the placed block".into());
        }
        // SAFETY: the block is the committed, readable code of the live descriptor and `em.code` fits in it.
        let actual = unsafe { std::slice::from_raw_parts(base as *const u8, em.code.len()) };
        if actual != em.code.as_slice() {
            return Err("the re-derived tier-1 code differs from the placed block".into());
        }
        Ok(low
            .land_labels
            .iter()
            .map(|l| {
                l.and_then(|l| em.label_off.get(l as usize).copied().flatten())
                    .map(|off| (base + off) as u64)
            })
            .collect())
    }
}

/// B4-4: the multiplier and shift of the magic-number division of a 63-bit non-negative dividend by `c` (`3 <= c <= 2^62`, not a power
/// of two): `m / c == ((m as u128 * mg as u128) >> 64) as u64 >> sh` for every `0 <= m < 2^63` (Granlund-Montgomery with N = 63:
/// `l = ceil(log2 c)`, `mg = ceil(2^(63 + l) / c)`, `sh = l - 1`; `mg < 2^64` is checked). `None` for every other divisor.
pub fn magic_u63(c: i64) -> Option<(u64, u8)> {
    if c < 3 || c > (1i64 << 62) || (c as u64).is_power_of_two() {
        return None;
    }
    let l = 64 - (c as u64).leading_zeros(); // c is not a power of two: ceil(log2 c) = bit length
    let mg = ((1u128 << (63 + l)) + c as u128 - 1) / c as u128;
    if mg > u128::from(u64::MAX) {
        return None;
    }
    Some((mg as u64, (l - 1) as u8))
}

#[cfg(test)]
mod b4_tests {
    use super::magic_u63;

    /// The arithmetic of `Cx::div_magic` on plain integers.
    fn model(a: i64, c: i64) -> (i64, i64) {
        let (mg, sh) = magic_u63(c).expect("magic");
        let s = a >> 63;
        let m = (a ^ s) as u64;
        let q = ((((m as u128) * (mg as u128)) >> 64) as u64 >> sh) as i64 ^ s;
        (q, a.wrapping_sub(q.wrapping_mul(c)))
    }

    fn floor_ref(a: i64, c: i64) -> (i64, i64) {
        let q = a.wrapping_div(c);
        let r = a.wrapping_rem(c);
        if r != 0 && (r ^ c) < 0 {
            (q - 1, r + c)
        } else {
            (q, r)
        }
    }

    #[test]
    fn magic_matches_floor_division() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut cs: Vec<i64> = (3..400).collect();
        for k in 2..63 {
            for d in [-2i64, -1, 1, 2, 3] {
                cs.push((1i64 << k) + d);
            }
        }
        cs.extend([
            i64::MAX,
            1 << 62,
            (1 << 62) - 1,
            1_000_003,
            255,
            1000,
            86400,
            0x7FFF_FFFF,
            0x8000_0001,
            0xFFFF_FFFF,
            0x1_0000_0001,
        ]);
        for _ in 0..300 {
            let sh = 1 + next() % 62;
            cs.push((next() >> sh) as i64);
        }
        let mut n_ok = 0;
        for &c in &cs {
            if magic_u63(c).is_none() {
                continue;
            }
            n_ok += 1;
            let mut ns: Vec<i64> = vec![
                0,
                1,
                -1,
                2,
                -2,
                c - 1,
                c,
                c + 1,
                -c + 1,
                -c,
                -c - 1,
                i64::MIN,
                i64::MIN + 1,
                i64::MAX,
                i64::MAX - 1,
                1 << 62,
                -(1 << 62),
            ];
            for k in 1..4 {
                for j in -2..=2i64 {
                    ns.push(c.wrapping_mul(k).wrapping_add(j));
                    ns.push(c.wrapping_mul(-k).wrapping_add(j));
                }
            }
            // multiples of c near the ends of the range
            let top = i64::MAX / c * c;
            for j in -2..=2i64 {
                ns.push(top.wrapping_add(j));
                ns.push((-top).wrapping_add(j));
            }
            for _ in 0..400 {
                let v = next();
                let (s1, s2) = (next() % 64, next() % 64);
                ns.push((v >> s1) as i64);
                ns.push(-((v >> s2) as i64));
            }
            for &a in &ns {
                assert_eq!(model(a, c), floor_ref(a, c), "a = {a}, c = {c}");
            }
        }
        assert!(n_ok > 600);
    }

    #[test]
    fn magic_rejects_the_rest() {
        for c in [i64::MIN, -7, -1, 0, 1, 2, 4, 8, (1 << 62) + 1, i64::MAX] {
            let want = c >= 3 && c <= 1 << 62 && !(c as u64).is_power_of_two();
            assert_eq!(magic_u63(c).is_some(), want, "c = {c}");
        }
    }
}
