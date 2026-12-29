//! 138P S3: the v3 recorder (LuaJIT `lj_record.c` in structure) for the prototype's subset, run in shadow beside the old
//! recorder (`RUSTYNAIL_JIT_V3=1`): both see every step of a recording; the old one's result is compiled; at the close the two
//! IRs are compared (op / type sequence, [`compare`]) and the instructions of both recorders on the same steps are counted.
//!
//! State: a slot array of `TRef`s over the trace's stack (slot 0 = the root function, the root frame's registers from slot 1),
//! the written-slot bit set, a frame stack of inlined calls. Types come from the live stack values at each step; there is no
//! model of the interpreter's state. A snapshot is taken lazily before the first guard of a bytecode (and merged by
//! [`Snapper::add`]'s rule when no guard was emitted since the previous one). Every handler emits its guards before it writes
//! a slot, so the snapshot of a bytecode is the state before it.
//!
//! Subset: `MOVE LOADI LOADF LOADK LOADFALSE LOADTRUE LOADNIL GETUPVAL GETFIELD SELF ADD SUB MUL DIV ADDK SUBK MULK DIVK ADDI`
//! (the `MMBIN*` behind a numeric arithmetic is skipped by the interpreter), `CALL` of a Lua function with fixed arguments and
//! one result (inlined), `RETURN1` of an inlined frame, the integer `FORLOOP` that closes the root loop. Anything else aborts
//! the v3 recording (the old recorder's result stands).

use super::ir::*;
use super::snap::{Snapper, Written, MAX_SLOTS};
use super::{ix, ixm};
use crate::lower::Lowered;
use rn_core::func::Proto;
use rn_core::instruction::Instruction;
use rn_core::state::{Ci, State, StkId};
use rn_core::string::StrRef;
use rn_core::table::TableRef;
use rn_core::value::*;
use rn_core::ver::active::OpCode;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[path = "rec_cov.rs"]
mod cov;

/// 141C: the kind of the head (the old recorder's classification, `tr::driver_start_in`): a loop, a function entry, a continuation.
pub const KIND_LOOP: u8 = 0;
pub const KIND_FN: u8 = 1;
pub const KIND_CONT: u8 = 2;
/// 141C: a side trace from an exit of the root frame (straight; ends with a link through a traced loop head's cell).
pub const KIND_SIDE: u8 = 3;

pub const MAX_FRAMES: usize = 8;
const VALUE_SIZE: u32 = std::mem::size_of::<Value>() as u32;

/// Why a v3 recording stopped before the old one closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Ab {
    None,
    /// A bytecode or form outside the subset.
    Nyi,
    /// The step's frame is not the one the recorder expects.
    Frame,
    /// A value type outside the subset.
    Type,
    /// IR or snapshot arena full.
    Full,
    /// A guard folded to false.
    Fail,
    /// 141C: a function or continuation root ends before its minimum length (the old recorder's `FnShort`: no fallback).
    Short,
}

#[derive(Clone, Copy, Default)]
struct Frame3 {
    /// Trace slot of register 0.
    base: u32,
    proto: usize,
    /// The frame's closure (0: the root's, loaded lazily from slot 0).
    cl: TRef,
    /// Caller's pc of the `CALL` (inlined frames).
    call_pc: u32,
    /// Caller's register of the call (the result goes there).
    ret_a: u32,
    maxstack: u32,
    /// 140I: index of the prototype in [`Rec3::lows`] / [`Rec3::protos`] and the address of its step table (`record::step_table`).
    low: u8,
    si: usize,
    /// 141C: the results the call wants (`C - 1`, -1: all, leaving `top`) and whether the frame was entered by a tail call.
    nres: i32,
    tail: bool,
}

/// 140I: what the exit of a snapshot needs beyond the map: the tier-1 count fetched before its bytecode in the iteration (the refund), the
/// snapshot is uncharged (the state at the head before `BUDGET`), and the prototype index of each frame (`fr[0]` the root, `fr[d]` the
/// frame at depth `d`).
#[derive(Clone, Copy, Default, Debug)]
pub struct SnapMeta3 {
    pub fetched: u32,
    pub uncharged: bool,
    pub depth: u8,
    pub fr: [u8; MAX_FRAMES],
    /// 141C: bit `d`: the frame at depth `d` was entered by a tail call; the results its call wants.
    pub tail: u8,
    pub nres: [i8; MAX_FRAMES],
    /// 141C: the `top` the snapshot's bytecode reads (a `B == 0` consumer: trace slot, 0 = none): the exit sets `thread.top` from it.
    pub top: u16,
}

/// The recorder's state; boxed once per thread and reused.
pub struct Rec3 {
    pub ir: Ir,
    pub sn: Snapper,
    slot: Box<[TRef; MAX_SLOTS]>,
    written: Written,
    frames: [Frame3; MAX_FRAMES],
    depth: usize,
    /// Absolute stack index of trace slot 0.
    root_abs: usize,
    head_pc: u32,
    cur_pc: u32,
    snap_pending: bool,
    /// 143F: the next bytecode needs a snapshot of its own (LuaJIT `J->needsnap`): after a side effect (an array store), a frame change
    /// (an inlined call or return), an element type check (its exit class) and the trace's entry protocol. Any other guard uses the last
    /// snapshot: its exit restores an earlier state and the interpreter executes the pure bytecodes in between again.
    needsnap: bool,
    /// 143I: the IR length and the frame (depth, base, prototype) at the start of the previous bytecode ([`Rec3::side_effect_since`]).
    ss_nins: u32,
    ss_frame: (usize, u32, usize),
    pub active: bool,
    pub closed: bool,
    pub why: Ab,
    pub why_op: u8,
    pub nbc: u32,
    /// Instructions of this recording: v3 steps, old steps (the same steps).
    ins_v3: u64,
    ins_old: u64,
    budget_ref: u32,
    /// 140I: the tier-1 lowerings and prototype addresses of the recording's frames (indexed by `Frame3::low`).
    pub lows: Vec<Rc<Lowered>>,
    pub protos: Vec<usize>,
    /// 140I: the tier-1 count of the steps recorded so far, and before the current step.
    pub cost: u32,
    fetched: u32,
    /// 140I: per snapshot (index as in `sn.snaps`).
    pub meta: Box<[SnapMeta3]>,
    /// 140I: the stack extent (slots above the trace's slot 0) and the inlined depth the trace reaches.
    pub extent: u32,
    pub maxdepth: u32,
    /// 140I: the head pc and the root prototype (exits, install).
    pub head: u32,
    /// 141C: the head's kind (`KIND_*`), the minimum length of a straight trace ending at a root return / tail call, and of one ending at
    /// a C call (0: never); the trace closed a loop (else it is straight); it ended at a C call (and the continuation head it feeds).
    pub kind: u8,
    pub end_min: u32,
    pub stitch_min: u32,
    pub looped: bool,
    pub stitched: bool,
    pub stitch_at: (usize, u32),
    /// 141C: the `top` a multi-result producer left (trace slot one past its last value, 0: none) and the one the current step reads.
    top: u32,
    top_in: u32,
    /// 141C: a side trace: the pc a backward edge of the root frame goes to (`u32::MAX`: none), the cell of the traced head it links to (0:
    /// it ends with an exit).
    back_at: u32,
    pub link_cell: u64,
    /// 142C: a side trace below a lazy-aware parent of the old recorder: no link (its region would have to be completed first).
    no_link: bool,
    /// 142C: the inlined frames a side trace starts in (virtual, from the parent's exit) that are still unchanged: slots of these frames
    /// are read from the stack (`SLOAD`) like the root frame's.
    vdepth: usize,
    /// 142C: `RETF`s recorded (the root frame's returns into its callers).
    nretf: u32,
    /// 142C: the recording stopped at a link target without a trace (the head is tried again: [`refused`]).
    pub transient: bool,
    /// 142C: the root prototype at the start (the key of the head in [`refused`]).
    start_proto: usize,
    /// 143F: float loads from float arrays are recorded as `FARR` + `ALOADF` ([`farr_on`] and the trace limits' `farr`).
    farr: bool,
}

/// 142C: the most `RETF`s of one side trace.
const MAX_RETF: u32 = 4;

/// 142C: what a side start hands to the v3 recorder ([`set_side_in`]): no link, and the frames of the exit (function slot, results wanted,
/// call pc, tail call).
pub type SideIn = (bool, Vec<(u16, i16, u32, bool)>);

thread_local! {
    static SIDE_IN: RefCell<SideIn> = const { RefCell::new((false, Vec::new())) };
}

/// 142C: sets what the next side recording starts with (consumed by [`start_primary`]).
pub fn set_side_in(no_link: bool, frames: Vec<(u16, i16, u32, bool)>) {
    SIDE_IN.with(|c| *c.borrow_mut() = (no_link, frames));
}

thread_local! {
    static FARR_SET: Cell<u8> = const { Cell::new(0xFF) };
}

/// 143F: `RUSTYNAIL_JIT_V3_FARR` (read once): 0 = every v3 array load checks the element's tag byte, else float loads from float arrays
/// (`rn_core::table::BITFARR`) read the payload alone (the default).
pub fn farr_on() -> bool {
    static K: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let o = FARR_SET.with(Cell::get);
    if o != 0xFF {
        return o != 0;
    }
    *K.get_or_init(|| std::env::var("RUSTYNAIL_JIT_V3_FARR").as_deref() != Ok("0"))
}

/// (tests) the float-array loads of this thread (`None`: the environment's).
pub fn set_farr(on: Option<bool>) {
    FARR_SET.with(|c| c.set(on.map_or(0xFF, u8::from)));
}

#[derive(Clone, Copy)]
struct Totals {
    started: u64,
    v3_closed: u64,
    same: u64,
    same_set: u64,
    differ: u64,
    aborted: [u64; 6],
    /// Over the recordings both closed: bytecodes, v3 instructions, old instructions, v3 IR, old IR, v3 snapshots, old snapshots.
    bc: u64,
    ins_v3: u64,
    ins_old: u64,
    nir_v3: u64,
    nir_old: u64,
    nsnap_v3: u64,
    nsnap_old: u64,
    /// `Nyi` aborts by opcode.
    nyi_op: [u32; 128],
    /// S4: traces assembled / failed, instructions of the assembly, their IR instructions, code bytes.
    asm_ok: u64,
    asm_fail: u64,
    asm_ins: u64,
    asm_ir: u64,
    asm_bytes: u64,
}

impl Default for Totals {
    fn default() -> Self {
        Totals {
            started: 0,
            v3_closed: 0,
            same: 0,
            same_set: 0,
            differ: 0,
            aborted: [0; 6],
            bc: 0,
            ins_v3: 0,
            ins_old: 0,
            nir_v3: 0,
            nir_old: 0,
            nsnap_v3: 0,
            nsnap_old: 0,
            nyi_op: [0; 128],
            asm_ok: 0,
            asm_fail: 0,
            asm_ins: 0,
            asm_ir: 0,
            asm_bytes: 0,
        }
    }
}

thread_local! {
    static R3: RefCell<Option<Box<Rec3>>> = const { RefCell::new(None) };
    static ON: Cell<bool> = const { Cell::new(false) };
    static TOT: Cell<Totals> = Cell::new(Totals::default());
    static DIFFS: Cell<u32> = const { Cell::new(0) };
    static ASM: RefCell<super::asm::Asm> = RefCell::new(super::asm::Asm::new());
}

/// `RUSTYNAIL_JIT_V3` (read once per process): 0 off, 1 primary (140I: the v3 recorder records and the v3 back end compiles every root
/// recording it can complete; on a bytecode outside its subset the recording ends and the old recorder records the head at its next trigger),
/// 2 = `shadow` (138P: beside the old recorder, IR compared).
pub fn mode() -> u8 {
    static K: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    if cfg!(rustynail_lua54) {
        // (the recorder's numeric `for` is the 5.5 layout: count, step, control variable)
        return 0;
    }
    let o = MODE_SET.with(Cell::get);
    if o != 0xFF {
        return o;
    }
    *K.get_or_init(|| match std::env::var("RUSTYNAIL_JIT_V3").as_deref() {
        Ok("1") => 1,
        Ok("shadow") | Ok("2") => 2,
        _ => 0,
    })
}

thread_local! {
    /// 140I: the mode of this thread set by [`set_mode`] (0xFF: the environment's).
    static MODE_SET: Cell<u8> = const { Cell::new(0xFF) };
}

/// 140I (tests): the v3 mode of this thread (`None`: the environment's `RUSTYNAIL_JIT_V3`).
pub fn set_mode(m: Option<u8>) {
    MODE_SET.with(|c| c.set(m.unwrap_or(0xFF)));
}

/// The v3 core is on (either mode).
pub fn knob() -> bool {
    mode() != 0
}

/// 140I: statistics of the primary mode: recordings started, closed and installed, fallbacks (the old recorder records the head),
/// compile failures, and exits restored from v3 snapshots.
#[derive(Clone, Copy, Default, Debug)]
pub struct PrimStats {
    pub started: u64,
    pub installed: u64,
    pub fallback: u64,
    pub failed: u64,
    pub refused_heads: u64,
    /// 141C: recordings that ended too short (booked `FnShort`, no fallback).
    pub short: u64,
    /// 142C: side traces installed below a parent of the old recorder, of them below a lazy-aware one.
    pub old_parent: u64,
    pub lazy_sides: u64,
    /// 142C: installed traces with a `RETF` / a `TAILF`.
    pub retf: u64,
    pub tailf: u64,
    pub ir: u64,
    pub snaps: u64,
    pub bytes: u64,
    /// 143F: float loads recorded as float-array loads (`FARR` + `ALOADF`).
    pub farr_loads: u64,
    /// 143F: array stores recorded (`ASTORE`).
    pub astores: u64,
}

thread_local! {
    static PRIM: Cell<PrimStats> = Cell::new(PrimStats::default());
    /// 140I: the heads (prototype, pc) whose v3 recording fell back: the old recorder records them from now on.
    /// 142C: per head the first stop of its v3 recordings (opcode, recordings stopped, the stop was transient: a link target without a trace).
    static REFUSED: RefCell<std::collections::HashMap<(usize, u32), (u8, u16, bool)>> = RefCell::new(std::collections::HashMap::new());
    static PRIM_ON: Cell<bool> = const { Cell::new(false) };
}

/// 140I: updates the primary-mode statistics.
pub fn prim_stat(f: impl FnOnce(&mut PrimStats)) {
    PRIM.with(|c| {
        let mut v = c.get();
        f(&mut v);
        c.set(v);
    });
}

/// 140I: the primary-mode statistics.
pub fn prim_stats() -> PrimStats {
    PRIM.with(Cell::get)
}

/// 140I: the head `(proto, pc)` fell back to the old recorder.
pub fn refuse(proto: usize, pc: u32) {
    // 142C: the stop of the recording that ended last (a fallback: `Rec3::why_op`, `Rec3::transient`)
    let (op, transient) = R3.with(|r| {
        r.borrow()
            .as_deref()
            .map_or((0, false), |rec| (rec.why_op, rec.transient))
    });
    let first = REFUSED.with(|r| {
        let mut m = r.borrow_mut();
        let e = m.entry((proto, pc)).or_insert((op, 0, transient));
        e.1 = e.1.saturating_add(1);
        e.2 &= transient;
        e.1 == 1
    });
    if first {
        prim_stat(|s| s.refused_heads += 1);
    }
}

/// 142C: recordings of a head whose v3 recordings stopped only at a link target without a trace (an inner loop or a loop head not compiled
/// yet: transient) before the head is left to the old recorder for good.
const TRANSIENT_TRIES: u16 = 3;

/// 143F (tests): forgets the heads that fell back (a new state's prototypes may reuse the addresses of a freed state's).
pub fn clear_refused() {
    REFUSED.with(|r| r.borrow_mut().clear());
}

/// 140I: has the head `(proto, pc)` fallen back before?
pub fn refused(proto: usize, pc: u32) -> bool {
    REFUSED.with(|r| {
        r.borrow()
            .get(&(proto, pc))
            .is_some_and(|&(_, n, tr)| !tr || n >= TRANSIENT_TRIES)
    })
}

/// 142C: the heads refused, by the opcode of their first stop (`RUSTYNAIL_JIT_VERBOSE` report).
pub fn refused_histogram() -> String {
    // (`try_with`: the report may run while the thread's locals are torn down)
    REFUSED
        .try_with(|r| {
            let mut h = [0u32; 128];
            let mut tr = 0;
            for &(op, _, t) in r.borrow().values() {
                h[op as usize & 127] += 1;
                tr += u32::from(t);
            }
            let mut s = String::new();
            for (o, &n) in h.iter().enumerate() {
                if n != 0 {
                    let name = rn_core::instruction::opcode_from_u8(o as u8)
                        .map_or_else(|| format!("op{o}"), |x| format!("{x:?}"));
                    s += &format!(" {name}:{n}");
                }
            }
            format!("{s} (transient {tr})")
        })
        .unwrap_or_default()
}

/// 140I: a primary v3 recording is armed on this thread (the old recorder's steps are not run).
#[inline]
pub fn primary_on() -> bool {
    PRIM_ON.with(Cell::get)
}

/// 140I: arms a primary v3 recording at `pc` of `ci` (the old recorder was armed for the VM's hook; its steps are not run). False: the v3
/// recorder refused the head (no lowering): the old recorder records it.
pub fn start_primary(
    st: &mut State,
    ci: Ci,
    pc: u32,
    kind: u8,
    end_min: u32,
    stitch_min: u32,
) -> bool {
    let ok = R3.with(|r| {
        let mut b = r.borrow_mut();
        let rec = b.get_or_insert_with(Rec3::new);
        rec.kind = kind;
        rec.end_min = end_min;
        rec.stitch_min = stitch_min;
        let (no_link, frames) = SIDE_IN.with(|c| std::mem::take(&mut *c.borrow_mut()));
        if kind != KIND_SIDE && !frames.is_empty() {
            return false;
        }
        rec.no_link = no_link && kind == KIND_SIDE;
        rec.begin(st, ci, pc, &frames)
    });
    PRIM_ON.with(|o| o.set(ok));
    ON.with(|o| o.set(false));
    if ok {
        prim_stat(|s| s.started += 1);
    }
    if why_on() {
        let line = st.ci_lclosure(ci).map_or(0, |c| c.proto().linedefined);
        eprintln!("[v3] start kind {kind} head line{line}:{pc} ok {ok}");
    }
    ok
}

/// 140I: one step of the primary recording: `0` keep recording, `1` closed (compile it), `2` stopped (fall back).
pub fn step_primary(st: &mut State, ci: Ci, pc: *const u32) -> u8 {
    R3.with(|r| {
        let mut b = r.borrow_mut();
        let Some(rec) = b.as_deref_mut() else {
            return 2;
        };
        if rec.active {
            rec.step(st, ci, pc);
        }
        if rec.active {
            0
        } else if rec.closed {
            1
        } else {
            if why_on() {
                // debugging aid: the first stop of each v3 recording that falls back
                // SAFETY: the frames' prototypes are live during the recording (their closures run).
                let (pl, hl) = unsafe {
                    (
                        (*(rec.frames[rec.depth].proto as *const Proto)).linedefined,
                        (*(rec.frames[0].proto as *const Proto)).linedefined,
                    )
                };
                let name = rn_core::instruction::opcode_from_u8(rec.why_op)
                    .map_or_else(|| format!("op{}", rec.why_op), |x| format!("{x:?}"));
                eprintln!(
                    "[v3] stop {:?} {} at line{}:{} depth {} head line{}:{} nbc {}",
                    rec.why, name, pl, rec.cur_pc, rec.depth, hl, rec.head, rec.nbc
                );
            }
            if rec.why == Ab::Nyi {
                TOT.with(|t| {
                    let mut v = t.get();
                    v.nyi_op[rec.why_op as usize & 127] += 1;
                    t.set(v);
                });
            }
            2
        }
    })
}

/// `RUSTYNAIL_JIT_V3_WHY` (debugging aid, read once): print the first stop of every v3 recording that falls back.
/// 142C (debugging aid `RUSTYNAIL_JIT_V3_OFF`, read once): bits of the 142C forms left to the old recorder: 1 `RETF`, 2 `TAILF`, 4 library
/// helpers, 8 nil fields, 16 inner `FORPREP`. `RETF` and the inner `FORPREP` are off unless `RUSTYNAIL_JIT_V3_EXP` sets their bit (1, 16):
/// measured failing on cd / raytrace (docs/JIT_TRACE.md 142C.2).
pub fn off(bit: u32) -> bool {
    static K: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let base = *K.get_or_init(|| {
        std::env::var("RUSTYNAIL_JIT_V3_OFF")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    });
    let exp = env_exp() | EXP_SET.with(Cell::get);
    (base | (EXPERIMENTAL & !exp)) & bit != 0
}

/// 142C: the 142C forms that are off unless asked for (`RETF`, the inner `FORPREP`).
const EXPERIMENTAL: u32 = 1 | 16;

fn env_exp() -> u32 {
    static K: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *K.get_or_init(|| {
        std::env::var("RUSTYNAIL_JIT_V3_EXP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

thread_local! {
    /// 142C (tests): experimental forms switched on for this thread.
    static EXP_SET: Cell<u32> = const { Cell::new(0) };
}

/// 142C (tests): switches the experimental forms `bits` on for this thread.
pub fn set_exp(bits: u32) {
    EXP_SET.with(|c| c.set(bits));
}

pub fn why_on() -> bool {
    static K: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *K.get_or_init(|| std::env::var_os("RUSTYNAIL_JIT_V3_WHY").is_some())
}

/// 141C: the last primary recording stopped too short to end (`Ab::Short`): the cache books it as the old recorder's `FnShort`.
pub fn last_short() -> bool {
    R3.with(|r| {
        r.borrow()
            .as_deref()
            .is_some_and(|rec| rec.why == Ab::Short)
    })
}

/// 140I: ends the primary recording (closed, stopped or aborted by the VM).
pub fn end_primary() {
    PRIM_ON.with(|o| o.set(false));
    R3.with(|r| {
        if let Some(rec) = r.borrow_mut().as_deref_mut() {
            rec.active = false;
        }
    });
}

/// 140I: runs `f` on the recorder state and the back end (the compile of a closed primary recording).
pub fn with_rec_asm<R>(f: impl FnOnce(&Rec3, &mut super::asm::Asm) -> R) -> Option<R> {
    R3.with(|r| {
        let b = r.borrow();
        let rec = b.as_deref()?;
        Some(ASM.with(|a| f(rec, &mut a.borrow_mut())))
    })
}

/// 141L: undoes the loop pass of the closed recording (the back end could not assemble the loop; the rolled loop is assembled instead).
pub fn undo_loop() -> bool {
    R3.with(|r| {
        let mut b = r.borrow_mut();
        let Some(rec) = b.as_deref_mut() else {
            return false;
        };
        if super::loop_::loop_ref(&rec.ir) == 0 {
            return false;
        }
        super::loop_::undo(&mut rec.ir, &mut rec.sn);
        true
    })
}

/// 140I: the root prototype and the head pc of the recording.
pub fn head_of() -> Option<(usize, u32)> {
    R3.with(|r| {
        // (a side trace's start is keyed apart from a root head at the same pc)
        r.borrow().as_deref().map(|rec| {
            let side = if rec.kind == KIND_SIDE { 1 << 31 } else { 0 };
            // (142C: the prototype the recording started in: a `RETF` / `TAILF` replaces the root frame's)
            (rec.start_proto, rec.head | side)
        })
    })
}

/// A v3 shadow recording is armed on this thread (it may have aborted: the old recorder's steps are still counted against it).
#[inline]
pub fn on() -> bool {
    ON.with(Cell::get)
}

fn ty_of(v: &Value) -> u8 {
    let t = v.tag();
    match t {
        LUA_VNIL => T_NIL,
        LUA_VFALSE => T_FALSE,
        LUA_VTRUE => T_TRUE,
        LUA_VNUMINT => T_INT,
        LUA_VNUMFLT => T_NUM,
        LUA_VLCF => T_CFN,
        LUA_VLIGHTUSERDATA => T_LUD,
        _ if t == ctb(LUA_VSHRSTR) || t == ctb(LUA_VLNGSTR) => T_STR,
        _ if t == ctb(LUA_VTABLE) => T_TAB,
        _ if t == ctb(LUA_VLCL) => T_LFN,
        _ if t == ctb(LUA_VUSERDATA) => T_UDATA,
        _ if t == ctb(LUA_VTHREAD) => T_THREAD,
        _ => T_MASK,
    }
}

impl Rec3 {
    fn new() -> Box<Rec3> {
        Box::new(Rec3 {
            ir: Ir::new(),
            sn: Snapper::new(),
            slot: Box::new([0; MAX_SLOTS]),
            written: Written::default(),
            frames: [Frame3::default(); MAX_FRAMES],
            depth: 0,
            root_abs: 0,
            head_pc: 0,
            cur_pc: 0,
            snap_pending: false,
            needsnap: false,
            ss_nins: 0,
            ss_frame: (0, 0, 0),
            active: false,
            closed: false,
            why: Ab::None,
            why_op: 0,
            nbc: 0,
            ins_v3: 0,
            ins_old: 0,
            budget_ref: 0,
            lows: Vec::new(),
            protos: Vec::new(),
            cost: 0,
            fetched: 0,
            meta: vec![SnapMeta3::default(); super::snap::MAX_SNAPS as usize].into_boxed_slice(),
            extent: 0,
            maxdepth: 0,
            head: 0,
            kind: KIND_LOOP,
            end_min: 0,
            stitch_min: 0,
            looped: false,
            stitched: false,
            stitch_at: (0, 0),
            top: 0,
            top_in: 0,
            back_at: u32::MAX,
            link_cell: 0,
            no_link: false,
            vdepth: 0,
            nretf: 0,
            transient: false,
            start_proto: 0,
            farr: false,
        })
    }

    /// 140I: the index of prototype `p` in [`Rec3::lows`] (its tier-1 lowering and step table made now if needed); `None`: no lowering.
    fn low_of(&mut self, st: &mut State, p: &Proto) -> Option<(u8, usize)> {
        let key = p as *const Proto as usize;
        if let Some(i) = self.protos.iter().position(|&q| q == key) {
            let si = self.lows[i]
                .stepinfo
                .get()
                .map_or(0, |t| t.as_ptr() as usize);
            return Some((i as u8, si));
        }
        if self.protos.len() >= 32 {
            return None;
        }
        let low = crate::tr::cache::landing_cached(p).or_else(|| {
            // (an inlined callee that tier 1 has not compiled yet: compiled now, as the old recorder's dependency edge does)
            crate::rt::ensure_compiled(st, p)
                .then(|| crate::tr::cache::landing_cached(p))
                .flatten()
        })?;
        crate::tr::cache::proto_ref(p)?;
        let si = crate::tr::record::step_table(st, &low, p).as_ptr() as usize;
        self.lows.push(low);
        self.protos.push(key);
        Some(((self.protos.len() - 1) as u8, si))
    }

    #[inline(always)]
    fn abort(&mut self, why: Ab) {
        self.active = false;
        self.why = why;
    }

    /// Starts a root recording at `pc` of the frame `ci` (the old recorder accepted the head).
    fn begin(
        &mut self,
        st: &mut State,
        ci: Ci,
        pc: u32,
        vframes: &[(u16, i16, u32, bool)],
    ) -> bool {
        let Some(cl) = st.ci_lclosure(ci) else {
            return false;
        };
        let p = cl.proto();
        let func = ci.r().func.0;
        self.lows.clear();
        self.protos.clear();
        let Some((low, si)) = self.low_of(st, &p) else {
            return false;
        };
        self.ir.reset();
        self.sn.reset();
        self.slot.fill(0);
        self.written.clear_all();
        self.frames[0] = Frame3 {
            base: 1,
            proto: &*p as *const Proto as usize,
            cl: 0,
            call_pc: 0,
            ret_a: 0,
            maxstack: u32::from(p.maxstacksize),
            low,
            si,
            nres: 1,
            tail: false,
        };
        self.depth = 0;
        self.looped = false;
        self.stitched = false;
        self.top = 0;
        self.top_in = 0;
        self.back_at = u32::MAX;
        self.link_cell = 0;
        // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
        let lim_farr = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg).limits.farr != 0 };
        self.farr =
            rn_core::table::BITFARR != 0 && rn_core::table::farr_on() && lim_farr && farr_on();
        self.cost = 0;
        self.fetched = 0;
        self.extent = 1 + u32::from(p.maxstacksize);
        self.maxdepth = 0;
        self.head = pc;
        self.root_abs = func;
        self.head_pc = pc;
        self.cur_pc = pc;
        self.active = true;
        self.closed = false;
        self.why = Ab::None;
        self.nbc = 0;
        self.ins_v3 = 0;
        self.ins_old = 0;
        self.vdepth = 0;
        self.nretf = 0;
        self.transient = false;
        self.start_proto = self.frames[0].proto;
        if !vframes.is_empty() && !self.begin_frames(st, vframes) {
            self.active = false;
            return false;
        }
        // our runtime's entry protocol: the interrupt poll and the tier-1 step budget (its count is patched at the close)
        // (142C: the closure guards of a side's virtual frames took snapshot 0 already: the poll and the budget share it)
        self.snap_pending = self.sn.nsnap == 0;
        self.guard(POLL, T_INT, 0, 0);
        self.budget_ref = tref_ref(self.guard(BUDGET, T_INT, 0, 0));
        // (the budget is charged behind snapshot 0: the next guard gets a snapshot of the charged state)
        self.needsnap = true;
        self.ss_nins = self.ir.nins;
        self.ss_frame = (
            self.depth,
            self.frames[self.depth].base,
            self.frames[self.depth].proto,
        );
        // (snapshot 0: the state at the head, before the charge)
        self.meta[0].uncharged = true;
        true
    }

    /// 142C: a side trace starting inside the inlined frames of its parent's exit: the frames are virtual frames of the recording (their
    /// closures loaded from their function slots and guarded by prototype, like an inlined call's), the start pc is in the innermost one.
    fn begin_frames(&mut self, st: &mut State, vframes: &[(u16, i16, u32, bool)]) -> bool {
        // (the start pc is not a pc of the root prototype: no link or loop close at it)
        self.head_pc = u32::MAX;
        self.vdepth = vframes.len();
        let mut fs = [0u32; MAX_FRAMES];
        for (d, &(func_slot, nres, call_pc, tail)) in vframes.iter().enumerate() {
            let fslot = u32::from(func_slot) + 1;
            let caller = self.frames[d];
            let Some(cl) = self.val(st, fslot).as_lclosure() else {
                return false;
            };
            let cp = cl.proto();
            if cp.is_vararg() || d + 1 >= MAX_FRAMES || fslot < caller.base {
                return false;
            }
            let Some((low, si)) = self.low_of(st, &cp) else {
                return false;
            };
            let ms = u32::from(cp.maxstacksize);
            let base = fslot + 1;
            if base + ms + 1 >= MAX_SLOTS as u32 {
                return false;
            }
            self.frames[d + 1] = Frame3 {
                base,
                proto: &*cp as *const Proto as usize,
                cl: 0,
                call_pc,
                ret_a: fslot - caller.base,
                maxstack: ms,
                low,
                si,
                nres: i32::from(nres),
                tail,
            };
            fs[d + 1] = fslot;
            self.extent = self.extent.max(base + ms);
        }
        self.depth = vframes.len();
        self.maxdepth = self.depth as u32;
        // the closures (the snapshot of the first guard is the state at the start, with every frame)
        self.snap_pending = true;
        for d in 1..=self.depth {
            let fslot = fs[d];
            let fr = self.sload(st, fslot);
            if !self.active {
                return false;
            }
            let kp = tref_ref(self.ir.kgc(self.frames[d].proto as u64, T_P64));
            self.guard(EQREF, T_INT, tref_ref(fr), kp);
            *ixm!(self.slot[..], fslot) = fr | TREF_FRAME;
            self.written.set(fslot);
            self.frames[d].cl = fr;
        }
        self.active
    }

    /// 143I: did the bytecodes recorded since the last call emit a side effect (a store, a clear of the float-array bit, an allocation, a
    /// key insertion, a helper call, `RETF` / `TAILF`) or change the frame? Moves the mark to now.
    #[inline(always)]
    fn side_effect_since(&mut self) -> bool {
        let fr = (
            self.depth,
            self.frames[self.depth].base,
            self.frames[self.depth].proto,
        );
        let mut any = fr != self.ss_frame;
        let mut r = self.ss_nins.max(REF_FIRST);
        while !any && r < self.ir.nins {
            // (MUTANT `v3_needsnap_skip` also here: an array store asks for no snapshot of its own)
            let o = self.ir.at(r).o;
            any = matches!(
                o,
                HSTORE | USTORE | FSTORE | NEWREF | TNEW | CALLN | RETF | TAILF
            ) || matches!(o, ASTORE | FCLR)
                && !crate::tr::mutants::active("v3_needsnap_skip");
            r += 1;
        }
        self.ss_nins = self.ir.nins;
        self.ss_frame = fr;
        any
    }

    #[inline(always)]
    fn nslots(&self) -> u32 {
        let f = &self.frames[self.depth];
        f.base + f.maxstack
    }

    #[inline(never)]
    fn snapshot(&mut self) {
        let mut fw = [0u32; MAX_FRAMES];
        for d in 1..=self.depth {
            let f = self.frames[d];
            fw[d - 1] = f.base << 16 | f.call_pc;
        }
        let ns = self.nslots();
        if !self.sn.has_room(ns, self.depth as u32) {
            self.abort(Ab::Full);
            return;
        }
        self.sn.add(
            &mut self.ir,
            &self.slot,
            &self.written,
            ns,
            self.cur_pc,
            &fw[..self.depth],
            true,
        );
        self.snap_pending = false;
        self.note_snap();
    }

    /// 140I: the exit facts of the snapshot just added (or merged).
    #[inline(always)]
    fn note_snap(&mut self) {
        let mut m = SnapMeta3 {
            fetched: self.fetched,
            uncharged: false,
            depth: self.depth as u8,
            fr: [0; MAX_FRAMES],
            tail: 0,
            nres: [0; MAX_FRAMES],
            top: self.top_in as u16,
        };
        for d in 0..=self.depth {
            m.fr[d] = self.frames[d].low;
            m.tail |= u8::from(self.frames[d].tail) << d;
            m.nres[d] = self.frames[d].nres as i8;
        }
        *ixm!(self.meta, self.sn.nsnap - 1) = m;
    }

    /// A guard: the bytecode's snapshot first (lazily), then the emission; a guard folded to false aborts.
    #[inline(always)]
    fn guard(&mut self, o: u8, t: u8, a: u32, b: u32) -> TRef {
        if self.snap_pending {
            self.snapshot();
        }
        let r = self.ir.emit(o, t | T_GUARD, a, b);
        if r == TREF_FAIL {
            self.abort(Ab::Fail);
        }
        r
    }

    #[inline(always)]
    fn val(&self, st: &State, s: u32) -> Value {
        st.get(StkId(self.root_abs + s as usize))
    }

    /// Register `r` of the current frame as a `TRef` (an `SLOAD` with a type guard on the first read of a root slot).
    #[inline(always)]
    fn rd(&mut self, st: &State, r: u32) -> TRef {
        let s = self.frames[self.depth].base + r;
        let tr = ix!(self.slot[..], s);
        if tr != 0 {
            return tr;
        }
        self.sload(st, s)
    }

    #[inline(never)]
    fn sload(&mut self, st: &State, s: u32) -> TRef {
        let t = ty_of(&self.val(st, s));
        if t == T_MASK || self.depth > self.vdepth {
            self.abort(Ab::Type);
            return tref(REF_NIL, T_NIL);
        }
        let tr = self.guard(SLOAD, t, s, SL_TYPECHECK);
        *ixm!(self.slot[..], s) = tr;
        tr
    }

    #[inline(always)]
    fn wr(&mut self, r: u32, tr: TRef) {
        let s = self.frames[self.depth].base + r;
        *ixm!(self.slot[..], s) = tr;
        self.written.set(s);
    }

    /// A constant of the prototype as a `TRef`.
    fn konst(&mut self, v: &Value) -> TRef {
        match ty_of(v) {
            T_INT => match i32::try_from(v.as_int().unwrap_or(0)) {
                Ok(i) => self.ir.kint(i),
                Err(_) => {
                    self.abort(Ab::Type);
                    tref(REF_NIL, T_NIL)
                }
            },
            T_NUM => self.ir.knum(v.as_float().unwrap_or(0.0)),
            T_STR if !v.is_long_string() => self.ir.kgc(v.as_gc().map_or(0, |p| p as u64), T_STR),
            T_NIL => tref(REF_NIL, T_NIL),
            T_FALSE => tref(REF_FALSE, T_FALSE),
            T_TRUE => tref(REF_TRUE, T_TRUE),
            _ => {
                self.abort(Ab::Type);
                tref(REF_NIL, T_NIL)
            }
        }
    }

    /// The closure of the current frame.
    fn closure_ref(&mut self) -> TRef {
        let c = self.frames[self.depth].cl;
        if c != 0 {
            return c;
        }
        // the root function (slot 0): no guard, the trace's entry is that frame
        let c = self.ir.emit(SLOAD, T_LFN, 0, 0);
        self.frames[0].cl = c;
        c
    }

    /// The header of table `t` (size guard and node vector: emitted each time, CSE finds the earlier ones).
    #[inline(always)]
    fn hdr(&mut self, t: TRef, tbl: TableRef) -> u32 {
        let tr = tref_ref(t);
        let ls = tref_ref(self.ir.emit(FLOAD, T_U32, tr, FL_TAB_LSIZENODE));
        let kl = tref_ref(self.ir.kint(i32::from(tbl.lsizenode())));
        self.guard(EQ, T_INT, ls, kl);
        tref_ref(self.ir.emit(FLOAD, T_P64, tr, FL_TAB_NODE))
    }

    /// `t[key]` for a short-string constant key, following `__index` tables (LuaJIT `lj_record_idx` for this case).
    fn field_get(
        &mut self,
        st: &State,
        mut tbl: TableRef,
        mut t: TRef,
        key: StrRef,
        kptr: u64,
    ) -> TRef {
        let kref = self.ir.kgc(kptr, T_STR);
        for _ in 0..4 {
            let found = tbl.short_str_node(key);
            if let Some(idx) = found {
                let v = tbl.node_value(idx);
                let vt = ty_of(&v);
                // (142C: a key whose value is nil, a field cleared by `t.k = nil`, loads a guarded nil)
                if vt != T_MASK && idx < 1 << 15 && !(vt == T_NIL && off(8)) {
                    let node = self.hdr(t, tbl);
                    let ks = tref_ref(self.ir.kslot(kref, idx as u32));
                    let hr = tref_ref(self.guard(HREFK, T_P64, node, ks));
                    return self.guard(HLOAD, vt, hr, 0);
                }
                self.abort(Ab::Nyi);
                return t;
            }
            // absent: the chain from the key's main position does not hold it, then the metatable's `__index` table
            let node = self.hdr(t, tbl);
            let mut ixn = tbl.short_str_mainpos(key);
            for _ in 0..8 {
                // (the `KSLOT` of a miss: the node index in the low byte, the node's recorded `next` in the high byte)
                let d = tbl.node_next(ixn);
                if ixn >= 256 || d as i8 as i32 != d {
                    self.abort(Ab::Nyi);
                    return t;
                }
                let ks = tref_ref(
                    self.ir
                        .kslot(kref, ixn as u32 | u32::from(d as i8 as u8) << 8),
                );
                self.guard(HMISS, T_INT, node, ks);
                if d == 0 {
                    break;
                }
                ixn = (ixn as i64 + i64::from(d)) as usize;
            }
            let Some(mt) = tbl.metatable() else {
                // 141C: absent from a table without a metatable: nil (LuaJIT's `HREFK` miss), the metatable guarded absent
                let mtr = tref_ref(self.ir.emit(FLOAD, T_TAB, tref_ref(t), FL_TAB_META));
                let knul = tref_ref(self.ir.knull(T_TAB));
                self.guard(EQ, T_TAB, mtr, knul);
                return tref(REF_NIL, T_NIL);
            };
            let mtr = self.ir.emit(FLOAD, T_TAB, tref_ref(t), FL_TAB_META);
            let knul = tref_ref(self.ir.knull(T_TAB));
            self.guard(NE, T_TAB, tref_ref(mtr), knul);
            let iname = st.g().heap.tm_name(rn_core::meta::Tm::Index);
            let Some(ii) = mt.short_str_node(iname) else {
                self.abort(Ab::Nyi);
                return t;
            };
            let iv = mt.node_value(ii);
            let Some(next) = iv.as_table() else {
                self.abort(Ab::Nyi);
                return t;
            };
            let kidx = self
                .ir
                .kgc(Value::string(iname).as_gc().map_or(0, |p| p as u64), T_STR);
            let node = self.hdr(mtr, mt);
            let ks = tref_ref(self.ir.kslot(kidx, ii as u32));
            let hr = tref_ref(self.guard(HREFK, T_P64, node, ks));
            t = self.guard(HLOAD, T_TAB, hr, 0);
            tbl = next;
        }
        self.abort(Ab::Nyi);
        t
    }

    /// Numeric arithmetic on the live operand types: integer op for two integers (not `DIV`), else floats with conversions.
    #[inline(always)]
    fn arith(&mut self, o: u8, x: TRef, y: TRef) -> TRef {
        let (tx, ty) = (tref_t(x), tref_t(y));
        if tx == T_INT && ty == T_INT && o != DIV {
            return self.ir.emit(o, T_INT, tref_ref(x), tref_ref(y));
        }
        if (tx != T_INT && tx != T_NUM) || (ty != T_INT && ty != T_NUM) {
            self.abort(Ab::Type);
            return x;
        }
        let a = if tx == T_INT {
            self.ir.emit(CONV, T_NUM, tref_ref(x), 0)
        } else {
            x
        };
        let b = if ty == T_INT {
            self.ir.emit(CONV, T_NUM, tref_ref(y), 0)
        } else {
            y
        };
        self.ir.emit(o, T_NUM, tref_ref(a), tref_ref(b))
    }

    /// One bytecode (before it executes).
    fn step(&mut self, st: &mut State, ci: Ci, pc: *const u32) {
        let Some(cl) = st.ci_lclosure(ci) else {
            self.abort(Ab::Frame);
            return;
        };
        let p = cl.proto();
        let f = self.frames[self.depth];
        if &*p as *const Proto as usize != f.proto
            || ci.r().func.0 != self.root_abs + f.base as usize - 1
        {
            if why_on() {
                eprintln!(
                    "[v3] frame mismatch: depth {} proto {:#x} vs {:#x} func {} vs {}",
                    self.depth,
                    &*p as *const Proto as usize,
                    f.proto,
                    ci.r().func.0,
                    self.root_abs + f.base as usize - 1
                );
            }
            self.abort(Ab::Frame);
            return;
        }
        let code = p.code();
        let idx = (pc as usize).wrapping_sub(code.as_ptr() as usize) / 4;
        if idx >= code.len() || !self.ir.has_room() {
            self.abort(Ab::Full);
            return;
        }
        let i = Instruction(code[idx]);
        // 140I: the tier-1 count of the step (the budget charge and the refunds of the exits); a pc without a tier-1 label stops
        // SAFETY: `si` is the step table of this frame's prototype (one byte per pc, `idx < code.len()`), kept alive by `lows`.
        let si = unsafe { *(f.si as *const u8).add(idx) };
        if si & crate::tr::record::SI_DEAD != 0 {
            self.abort(Ab::Frame);
            return;
        }
        if self.kind == KIND_SIDE
            && self.depth == 0
            && self.nbc != 0
            && (idx as u32 == self.back_at || idx as u32 == self.head_pc)
        {
            // 141C: a side trace at a backward edge's target (or its start again): the link to the head's trace, else the old recorder
            match self
                .traced_cell(st, &p, idx as u32)
                .filter(|_| !self.no_link)
            {
                Some(cell) => self.end_link(idx as u32, cell),
                None => {
                    // (142C: a head that may get its trace later, e.g. an inner loop recorded after this side: tried again)
                    self.transient = !self.no_link;
                    self.abort(Ab::Nyi)
                }
            }
            return;
        }
        if idx as u32 == self.head_pc && self.nbc != 0 && self.depth == 0 {
            // 141C: the head again in the root frame (a head at a `FORLOOP`, a continuation inside a loop): the loop closes here
            self.close_loop_opt(&p, f.base);
            return;
        }
        self.fetched = self.cost;
        self.cost += u32::from(si >> 1 & 3);
        self.cur_pc = idx as u32;
        // (143I: the recording of the previous bytecode had a side effect or changed the frames: a store of any kind, an allocation, a helper
        // call, `RETF` / `TAILF`, an inlined call or return: the next guard needs a snapshot of the state after it, else its exit would make
        // the interpreter execute the side effect again. 143F set `needsnap` at its own arms; 141C / 142C's arms are covered here)
        if self.side_effect_since() {
            self.needsnap = true;
        }
        // (143F: the 140I policy, a snapshot per bytecode with a guard, stays as `RUSTYNAIL_JIT_V3_SNAPBC=1`)
        if self.needsnap || snap_every_bc() {
            self.snap_pending = true;
            self.needsnap = false;
        }
        self.nbc += 1;
        self.top_in = self.top;
        self.top = 0;
        let a = i.a();
        let Some(op) = i.opcode() else {
            self.abort(Ab::Nyi);
            return;
        };
        self.why_op = op as u8;
        type O = OpCode;
        match op {
            O::Move => {
                let v = self.rd(st, i.b());
                self.wr(a, v);
            }
            O::Loadi => {
                let k = self.ir.kint(i.sbx());
                self.wr(a, k);
            }
            O::Loadf => {
                let k = self.ir.knum(f64::from(i.sbx()));
                self.wr(a, k);
            }
            O::Loadk => {
                let v = p.k()[i.bx() as usize];
                let k = self.konst(&v);
                self.wr(a, k);
            }
            // (141C: `LFALSESKIP` skips the next instruction itself: the next step is behind it)
            O::Loadfalse | O::Lfalseskip => self.wr(a, tref(REF_FALSE, T_FALSE)),
            O::Loadtrue => self.wr(a, tref(REF_TRUE, T_TRUE)),
            O::Loadnil => {
                for r in a..=a + i.b() {
                    self.wr(r, tref(REF_NIL, T_NIL));
                }
            }
            O::Getupval => {
                let n = i.b() as usize;
                if n >= cl.nupvalues() {
                    self.abort(Ab::Nyi);
                    return;
                }
                let uv = cl.upval(n);
                let at = uv.value_ptr() as usize;
                let lo = st.slot_ptr(StkId(self.root_abs)) as usize;
                if uv.is_open() && at >= lo && at < lo + (MAX_SLOTS * VALUE_SIZE as usize) {
                    self.abort(Ab::Nyi); // an upvalue that is a slot of the trace's frames
                    return;
                }
                let v = uv.get();
                let t = ty_of(&v);
                if t == T_MASK {
                    self.abort(Ab::Type);
                    return;
                }
                let c = tref_ref(self.closure_ref());
                let u = tref_ref(self.ir.emit(UREF, T_P64, c, n as u32));
                let lim = tref_ref(
                    self.ir
                        .kint(((self.frames[0].maxstack) * VALUE_SIZE) as i32),
                );
                self.guard(UVGE, T_INT, u, lim);
                let r = self.guard(ULOAD, t, u, 0);
                self.wr(a, r);
            }
            O::Getfield | O::SelfOp => {
                let b = i.b();
                let t = self.rd(st, b);
                let tv = self.val(st, f.base + b);
                let (Some(tbl), true) = (tv.as_table(), tref_t(t) == T_TAB) else {
                    self.abort(Ab::Nyi);
                    return;
                };
                let kv = p.k()[i.c() as usize];
                let Some(key) = kv.as_strref() else {
                    self.abort(Ab::Nyi);
                    return;
                };
                let kptr = kv.as_gc().map_or(0, |q| q as u64);
                let r = self.field_get(st, tbl, t, key, kptr);
                if op == O::SelfOp {
                    self.wr(a + 1, t);
                }
                self.wr(a, r);
            }
            O::Add | O::Sub | O::Mul | O::Div => {
                let o = match op {
                    O::Add => ADD,
                    O::Sub => SUB,
                    O::Mul => MUL,
                    _ => DIV,
                };
                let x = self.rd(st, i.b());
                let y = self.rd(st, i.c());
                let r = self.arith(o, x, y);
                self.wr(a, r);
            }
            O::Addk | O::Subk | O::Mulk | O::Divk => {
                let o = match op {
                    O::Addk => ADD,
                    O::Subk => SUB,
                    O::Mulk => MUL,
                    _ => DIV,
                };
                let x = self.rd(st, i.b());
                let kv = p.k()[i.c() as usize];
                let y = self.konst(&kv);
                let r = self.arith(o, x, y);
                self.wr(a, r);
            }
            O::Addi => {
                let x = self.rd(st, i.b());
                let y = self.ir.kint(i.sc());
                let r = self.arith(ADD, x, y);
                self.wr(a, r);
            }
            O::Call | O::Tailcall => self.rec_call(st, idx, i, op == O::Tailcall),
            O::Return1 => self.rec_ret(st, i, Some(1)),
            O::Return0 => self.rec_ret(st, i, Some(0)),
            O::Return => {
                let b = i.b();
                self.rec_ret(st, i, b.checked_sub(1));
            }
            O::Forloop => {
                // (143F: the loop's own guards get a snapshot of the state at the `FORLOOP`, as LuaJIT's loop snapshot: an older one would
                // keep the previous iteration's values of the loop-carried slots alive to the loop's end, so their PHIs could not share a
                // register, no fused tail, no chunked budget)
                self.snap_pending = true;
                let cv = self.val(st, f.base + a);
                if self.depth != 0 || cv.tag() != LUA_VNUMINT {
                    self.abort(Ab::Nyi);
                    return;
                }
                let target = idx as i64 + 1 - i64::from(i.bx());
                let side = self.kind == KIND_SIDE;
                if cv.as_int() == Some(0) {
                    // 141C: the loop ends here (a side trace from the loop's exit test): the count guarded zero, nothing changes
                    if !side {
                        self.abort(Ab::Nyi);
                        return;
                    }
                    let cnt = self.rd(st, a);
                    let k0 = tref_ref(self.ir.kint(0));
                    self.guard(EQ, T_INT, tref_ref(cnt), k0);
                    return;
                }
                // 141C: a head at the `FORLOOP` itself (LuaJIT's `FORL` start): its first step records the loop's step and goes on into
                // the body; the trace closes when the head is reached again (a side trace: links at the target)
                let closes = target == i64::from(self.head_pc) && !side;
                if side {
                    self.back_at = target as u32;
                } else if !closes && idx as u32 != self.head_pc {
                    self.abort(Ab::Nyi);
                    return;
                }
                // 143F: a step that the bytecode loads as a literal right before the `FORPREP` is a constant of the trace (guarded); any
                // other step (sieve's `for j = i * i, N, i`) is the loop-invariant slot value: a guarded constant would make every entry
                // with another step exit at the pre-roll (the 5.5 loop ends by its count, so the step's sign does not matter)
                // (143I: the body's start is the `FORLOOP`'s target, also for a head at the `FORLOOP` and for side traces)
                let lit = u32::try_from(target).is_ok_and(|t| step_literal(&p, t, a));
                let step = self.val(st, f.base + a + 1).as_int().unwrap_or(0);
                let step = match i32::try_from(step) {
                    Ok(s) if lit => s,
                    _ if !lit => 0,
                    _ => {
                        self.abort(Ab::Type);
                        return;
                    }
                };
                let st_ = self.rd(st, a + 1);
                let cnt = self.rd(st, a);
                let iv = self.rd(st, a + 2);
                let k0 = tref_ref(self.ir.kint(0));
                self.guard(NE, T_INT, tref_ref(cnt), k0);
                let ks = if lit {
                    let ks = tref_ref(self.ir.kint(step));
                    self.guard(EQ, T_INT, tref_ref(st_), ks);
                    ks
                } else {
                    tref_ref(st_)
                };
                let km = tref_ref(self.ir.kint(-1));
                let c2 = self.ir.emit(ADD, T_INT, tref_ref(cnt), km);
                let i2 = self.ir.emit(ADD, T_INT, tref_ref(iv), ks);
                self.wr(a, c2);
                self.wr(a + 2, i2);
                // the loop is closed: the budget guard charges the iteration's tier-1 count; the last snapshot is the writeback
                if closes {
                    // 141L: DCE and the loop pass at the close of a root loop (primary mode; the shadow comparison keeps the rolled
                    // recording). 143I: only a root's `FORLOOP` close takes it (a side trace never closes a loop, so no `RETF` / `TAILF` is
                    // in a looped recording); the loops closed by a backward `JMP` or at a head at the `FORLOOP` stay rolled
                    let lopt = mode() == 1 && super::loop_::enabled() && !side;
                    if lopt {
                        // 141L: the slots dead at the head are left out of the loop snapshot (no PHI, no restore for them)
                        super::loop_::purge_dead(&p, self.head_pc, f.base, &mut self.slot);
                    }
                    self.close_loop();
                    if lopt && self.closed && self.why == Ab::None {
                        let ns = self.nslots();
                        let fc = super::loop_::ForCtx {
                            iv: tref_ref(iv),
                            cnt: tref_ref(cnt),
                            // (143I: no bounds-check hoisting with an unspecialised step)
                            step: if lit { step } else { 0 },
                            i0: self.val(st, f.base + a + 2).as_int().unwrap_or(0),
                            cnt0: cv.as_int().unwrap_or(-1),
                            st,
                            root_abs: self.root_abs,
                        };
                        super::loop_::optimize(
                            &mut self.ir,
                            &mut self.sn,
                            &self.slot,
                            ns,
                            &mut self.meta,
                            Some(&fc),
                        );
                    }
                }
            }
            O::Forprep => self.rec_forprep(st, idx, i),
            O::Gettable | O::Geti => {
                let b = i.b();
                let t = self.rd(st, b);
                let tv = self.val(st, f.base + b);
                let (key, k) = if op == O::Gettable {
                    let c = i.c();
                    let kv = self.val(st, f.base + c);
                    (kv.as_int(), self.rd(st, c))
                } else {
                    (Some(i64::from(i.c())), self.ir.kint(i.c() as i32))
                };
                let (Some(tbl), Some(key), T_TAB, T_INT) =
                    (tv.as_table(), key, tref_t(t), tref_t(k))
                else {
                    self.abort(Ab::Nyi);
                    return;
                };
                let r = self.array_get(tbl, t, key, k);
                self.wr(a, r);
            }
            O::Gettabup => {
                // `_ENV[k]`: the upvalue's table (an upvalue load), then the field
                let n = i.b() as usize;
                let kv = p.k()[i.c() as usize];
                let (Some(key), true) = (kv.as_strref(), n < cl.nupvalues()) else {
                    self.abort(Ab::Nyi);
                    return;
                };
                let Some((tv, uval)) = self.upval_get(st, &cl, n) else {
                    return;
                };
                let (Some(tbl), T_TAB) = (uval.as_table(), tref_t(tv)) else {
                    self.abort(Ab::Nyi);
                    return;
                };
                let kptr = kv.as_gc().map_or(0, |q| q as u64);
                let r = self.field_get(st, tbl, tv, key, kptr);
                self.wr(a, r);
            }
            O::Lt | O::Le => {
                let o = if op == O::Lt { LT } else { LE };
                let (x, y) = (self.rd(st, a), self.rd(st, i.b()));
                let (vx, vy) = (self.val(st, f.base + a), self.val(st, f.base + i.b()));
                self.cmp_guard(o, x, y, &vx, &vy);
            }
            O::Lti | O::Lei | O::Gti | O::Gei => {
                let o = match op {
                    O::Lti => LT,
                    O::Lei => LE,
                    O::Gti => GT,
                    _ => GE,
                };
                let x = self.rd(st, a);
                let vx = self.val(st, f.base + a);
                let (y, vy) = self.imm_operand(i.sb(), tref_t(x) == T_NUM);
                self.cmp_guard(o, x, y, &vx, &vy);
            }
            O::Eq | O::Eqk | O::Eqi => {
                let x = self.rd(st, a);
                let vx = self.val(st, f.base + a);
                let (y, vy) = match op {
                    O::Eq => (self.rd(st, i.b()), self.val(st, f.base + i.b())),
                    O::Eqk => {
                        let kv = p.k()[i.b() as usize];
                        (self.konst(&kv), kv)
                    }
                    _ => self.imm_operand(i.sb(), tref_t(x) == T_NUM),
                };
                if self.active {
                    self.eq_guard(i.k() != 0, x, y, &vx, &vy);
                }
            }
            O::Jmp => {
                // a forward jump changes nothing the trace models; a backward one to the head at the root frame closes a `while` loop
                // (141C), one elsewhere closes a loop other than the root's
                if i.sj() < 0 {
                    if self.depth == 0 && self.kind == KIND_SIDE {
                        self.back_at = (idx as i64 + 1 + i64::from(i.sj())) as u32;
                    } else if self.depth == 0
                        && idx as i64 + 1 + i64::from(i.sj()) == i64::from(self.head_pc)
                    {
                        self.close_loop_opt(&p, f.base);
                    } else {
                        self.abort(Ab::Nyi);
                    }
                }
            }
            O::Unm => {
                let x = self.rd(st, i.b());
                let r = match tref_t(x) {
                    T_INT | T_NUM => self.ir.emit(NEG, tref_t(x), tref_ref(x), 0),
                    _ => {
                        self.abort(Ab::Nyi);
                        return;
                    }
                };
                self.wr(a, r);
            }
            O::Not => {
                let x = self.rd(st, i.b());
                let r = if matches!(tref_t(x), T_NIL | T_FALSE) {
                    tref(REF_TRUE, T_TRUE)
                } else {
                    tref(REF_FALSE, T_FALSE)
                };
                self.wr(a, r);
            }
            O::Len => {
                let x = self.rd(st, i.b());
                let vx = self.val(st, f.base + i.b());
                let r = self.len(st, x, &vx);
                self.wr(a, r);
            }
            O::Mod | O::Idiv | O::Pow => {
                let o = match op {
                    O::Mod => 0,
                    O::Idiv => 1,
                    _ => 2,
                };
                let x = self.rd(st, i.b());
                let y = self.rd(st, i.c());
                let r = self.arith2(o, x, y);
                self.wr(a, r);
            }
            O::Modk | O::Idivk | O::Powk => {
                let o = match op {
                    O::Modk => 0,
                    O::Idivk => 1,
                    _ => 2,
                };
                let x = self.rd(st, i.b());
                let kv = p.k()[i.c() as usize];
                let y = self.konst(&kv);
                let r = self.arith2(o, x, y);
                self.wr(a, r);
            }
            O::Band | O::Bor | O::Bxor => {
                let o = match op {
                    O::Band => BAND,
                    O::Bor => BOR,
                    _ => BXOR,
                };
                let x = self.rd(st, i.b());
                let y = self.rd(st, i.c());
                let r = self.bitop(o, x, y);
                self.wr(a, r);
            }
            O::Bandk | O::Bork | O::Bxork => {
                let o = match op {
                    O::Bandk => BAND,
                    O::Bork => BOR,
                    _ => BXOR,
                };
                let x = self.rd(st, i.b());
                let kv = p.k()[i.c() as usize];
                let y = self.konst(&kv);
                let r = self.bitop(o, x, y);
                self.wr(a, r);
            }
            O::Shri => {
                // `R[A] = R[B] >> sC`: a logical right shift by sC (a left shift by -sC)
                let x = self.rd(st, i.b());
                let c = i.sc();
                if tref_t(x) != T_INT || !(-63..=63).contains(&c) {
                    self.abort(Ab::Nyi);
                    return;
                }
                let r = match c {
                    0 => x,
                    c if c > 0 => {
                        let k = tref_ref(self.ir.kint(c));
                        self.ir.emit(BSHR, T_INT, tref_ref(x), k)
                    }
                    c => {
                        let k = tref_ref(self.ir.kint(-c));
                        self.ir.emit(BSHL, T_INT, tref_ref(x), k)
                    }
                };
                self.wr(a, r);
            }
            O::Bnot => {
                let x = self.rd(st, i.b());
                if tref_t(x) != T_INT {
                    self.abort(Ab::Nyi);
                    return;
                }
                let r = self.ir.emit(BNOT, T_INT, tref_ref(x), 0);
                self.wr(a, r);
            }
            O::Setupval => {
                let n = i.b() as usize;
                if n >= cl.nupvalues() {
                    self.abort(Ab::Nyi);
                    return;
                }
                self.upval_set(st, &cl, a, n);
            }
            O::Newtable => {
                #[cfg(not(rustynail_lua54))]
                let (b, mut c, cmul) = (i.vb(), i.vc(), rn_core::instruction::MAXARG_VC + 1);
                #[cfg(rustynail_lua54)]
                let (b, mut c, cmul) = (i.b(), i.c(), rn_core::instruction::MAXARG_C + 1);
                if i.k() != 0 {
                    let Some(&w) = code.get(idx + 1) else {
                        self.abort(Ab::Nyi);
                        return;
                    };
                    c = c.wrapping_add(Instruction(w).ax().wrapping_mul(cmul));
                }
                if c as usize > crate::tr::record::MAX_NEW_ASIZE
                    || b > crate::tr::record::MAX_NEW_HBITS
                {
                    self.abort(Ab::Nyi);
                    return;
                }
                let kb = tref_ref(self.ir.kint(b as i32));
                let kc = tref_ref(self.ir.kint(c as i32));
                let t = self.guard(TNEW, T_TAB, kb, kc);
                self.wr(a, t);
            }
            O::Setlist => self.setlist(st, i, code, idx),
            O::Settabup => {
                // `_ENV[k] = v`: the upvalue's table, then the field store
                let n = a as usize;
                let kv = p.k()[i.b() as usize];
                let (Some(key), true, false) =
                    (kv.as_strref(), n < cl.nupvalues(), kv.is_long_string())
                else {
                    self.abort(Ab::Nyi);
                    return;
                };
                let Some((tv, uval)) = self.upval_get(st, &cl, n) else {
                    return;
                };
                let v = if i.k() != 0 {
                    let cv = p.k()[i.c() as usize];
                    self.konst(&cv)
                } else {
                    self.rd(st, i.c())
                };
                let (Some(tbl), T_TAB, true) = (uval.as_table(), tref_t(tv), self.active) else {
                    self.abort(Ab::Nyi);
                    return;
                };
                let kptr = kv.as_gc().map_or(0, |q| q as u64);
                self.field_set(st, tbl, tv, key, kptr, v);
            }
            O::Setfield => {
                let t = self.rd(st, a);
                let tv = self.val(st, f.base + a);
                let kv = p.k()[i.b() as usize];
                let (Some(tbl), true, Some(key)) =
                    (tv.as_table(), tref_t(t) == T_TAB, kv.as_strref())
                else {
                    self.abort(Ab::Nyi);
                    return;
                };
                if kv.is_long_string() {
                    self.abort(Ab::Nyi);
                    return;
                }
                let v = if i.k() != 0 {
                    let cv = p.k()[i.c() as usize];
                    self.konst(&cv)
                } else {
                    self.rd(st, i.c())
                };
                if !self.active {
                    return;
                }
                let kptr = kv.as_gc().map_or(0, |q| q as u64);
                self.field_set(st, tbl, t, key, kptr, v);
            }
            O::Seti | O::Settable => {
                let t = self.rd(st, a);
                let tv = self.val(st, f.base + a);
                let (key, k) = if op == O::Settable {
                    let kv = self.val(st, f.base + i.b());
                    (kv.as_int(), self.rd(st, i.b()))
                } else {
                    (Some(i64::from(i.b())), self.ir.kint(i.b() as i32))
                };
                let v = if i.k() != 0 {
                    let cv = p.k()[i.c() as usize];
                    self.konst(&cv)
                } else {
                    self.rd(st, i.c())
                };
                let (Some(tbl), Some(key), T_TAB, T_INT, true) =
                    (tv.as_table(), key, tref_t(t), tref_t(k), self.active)
                else {
                    self.abort(Ab::Nyi);
                    return;
                };
                self.array_set(st, tbl, t, key, k, v);
            }
            O::Test => {
                // the value's type is guarded: its truth is a constant of the trace
                let _ = self.rd(st, a);
            }
            O::Testset => {
                let v = self.rd(st, i.b());
                let falsy = matches!(tref_t(v), T_NIL | T_FALSE);
                if falsy != (i.k() != 0) {
                    self.wr(a, v);
                }
            }
            _ => self.abort(Ab::Nyi),
        }
    }

    /// 140I: `t[key]` for an integer key in the array part (5.5 layout): the bound check `key - 1 <u asize`, then the slot's tag guard
    /// and payload (LuaJIT `rec_idx_abc` + `AREF` / `ALOAD`). A nil value or a key outside the array part stops the recording.
    fn array_get(&mut self, tbl: TableRef, t: TRef, key: i64, k: TRef) -> TRef {
        if cfg!(rustynail_lua54) {
            // (5.4: the array limit `alimit_touch` of an access above the limit: not modelled)
            self.abort(Ab::Nyi);
            return t;
        }
        let Some(v) = tbl.peek_int_arr(key) else {
            self.abort(Ab::Nyi);
            return t;
        };
        let vt = ty_of(&v);
        if vt == T_MASK || vt == T_NIL || (vt == T_STR && v.is_long_string()) {
            self.abort(Ab::Nyi);
            return t;
        }
        let ar = self.array_ref(t, k);
        // (the type check gets a snapshot of its own: an unstable element type is a type-guard exit, which the hot-exit policy re-records)
        self.snap_pending = true;
        if vt == T_NUM && self.farr && tbl.flags() & rn_core::table::BITFARR != 0 {
            // 143F: a float from a float array (116.4): the table's bit, then the payload without its tag byte. The live table has the bit
            // now; a clear this recording emitted for it was executed by the interpreter's store (the bit is gone), so no recorded clear
            // can precede this guard on the same table without a `FCLR` barrier between them (`fold::fwd_farr`).
            self.guard(FARR, T_NIL, tref_ref(t), 0);
            prim_stat(|s| s.farr_loads += 1);
            // (MUTANT `v3_needsnap_skip`: no snapshot of its own after an array load / store: a later guard restores the state before
            // the load and the interpreter loads the stored value again)
            self.needsnap = !crate::tr::mutants::active("v3_needsnap_skip");
            return self.guard(ALOADF, T_NUM, ar, 0);
        }
        // (MUTANT `v3_needsnap_skip`: no snapshot of its own after an array load / store: a later guard restores the state before
        // the load and the interpreter loads the stored value again)
        self.needsnap = !crate::tr::mutants::active("v3_needsnap_skip");
        self.guard(ALOAD, vt, ar, 0)
    }

    /// 140I / 143F: the reference of array slot `key` of table `t` (5.5 layout): the bound check `key - 1 <u asize` (LuaJIT `rec_idx_abc`)
    /// and `AREF (FLOAD array) (key - 1)`, shared by loads and stores.
    pub(super) fn array_ref(&mut self, t: TRef, k: TRef) -> u32 {
        let tr = tref_ref(t);
        let asz = tref_ref(self.ir.emit(FLOAD, T_U32, tr, FL_TAB_ASIZE));
        let km1 = tref_ref(self.ir.kint(-1));
        let idx = tref_ref(self.ir.emit(ADD, T_INT, tref_ref(k), km1));
        self.guard(ULT, T_INT, idx, asz);
        let arr = tref_ref(self.ir.emit(FLOAD, T_P64, tr, FL_TAB_ARRAY));
        tref_ref(self.ir.emit(AREF, T_P64, arr, idx))
    }

    /// 140I: the value of upvalue `n` of the current frame's closure (`UREF`, the range guard, `ULOAD`), `None` after an abort.
    fn upval_get(
        &mut self,
        st: &State,
        cl: &rn_core::value::Gc<rn_core::func::LClosure>,
        n: usize,
    ) -> Option<(TRef, Value)> {
        let uv = cl.upval(n);
        let at = uv.value_ptr() as usize;
        let lo = st.slot_ptr(StkId(self.root_abs)) as usize;
        if uv.is_open() && at >= lo && at < lo + (MAX_SLOTS * VALUE_SIZE as usize) {
            self.abort(Ab::Nyi);
            return None;
        }
        let v = uv.get();
        let t = ty_of(&v);
        if t == T_MASK || (t == T_STR && v.is_long_string()) {
            self.abort(Ab::Type);
            return None;
        }
        let c = tref_ref(self.closure_ref());
        let u = tref_ref(self.ir.emit(UREF, T_P64, c, n as u32));
        let lim = tref_ref(
            self.ir
                .kint(((self.frames[0].maxstack) * VALUE_SIZE) as i32),
        );
        self.guard(UVGE, T_INT, u, lim);
        Some((self.guard(ULOAD, t, u, 0), v))
    }

    /// 140I: an immediate operand of `LTI` .. `EQI`, compared with a float register as a float (`luai_numlt(f, cast_num(im))`).
    fn imm_operand(&mut self, sb: i32, float: bool) -> (TRef, Value) {
        if float {
            (self.ir.knum(f64::from(sb)), Value::float(f64::from(sb)))
        } else {
            (self.ir.kint(sb), Value::int(i64::from(sb)))
        }
    }

    /// 140I: the guard of an order comparison of two numbers that keeps the outcome the interpreter takes now (LuaJIT `rec_comp`):
    /// integers compare as integers, two floats as floats (the negation of a float comparison is the swapped strict one: a NaN fails
    /// both, so the trace exits); an integer against a float stops the recording.
    fn cmp_guard(&mut self, o: u8, x: TRef, y: TRef, vx: &Value, vy: &Value) {
        if !self.active {
            return;
        }
        let (tx, ty) = (tref_t(x), tref_t(y));
        let res = match (vx.as_int(), vy.as_int(), vx.as_float(), vy.as_float()) {
            (Some(a), Some(b), _, _) if tx == T_INT && ty == T_INT => match o {
                LT => a < b,
                LE => a <= b,
                GT => a > b,
                _ => a >= b,
            },
            (None, None, Some(a), Some(b)) if tx == T_NUM && ty == T_NUM => match o {
                LT => a < b,
                LE => a <= b,
                GT => a > b,
                _ => a >= b,
            },
            _ => {
                self.abort(Ab::Nyi);
                return;
            }
        };
        let t = if tx == T_INT { T_INT } else { T_NUM };
        let (a, b) = (tref_ref(x), tref_ref(y));
        let (o2, a2, b2) = match (res, o) {
            (true, _) => (o, a, b),
            // the negation: integers exactly, floats by the swapped strict / non-strict comparison
            (false, LT) if t == T_INT => (GE, a, b),
            (false, LE) if t == T_INT => (GT, a, b),
            (false, GT) if t == T_INT => (LE, a, b),
            (false, _) if t == T_INT => (LT, a, b),
            (false, LT) => (LE, b, a),
            (false, LE) => (LT, b, a),
            (false, GT) => (LE, a, b),
            (false, _) => (LT, a, b),
        };
        self.guard(o2, t, a2, b2);
    }

    /// 140I: the guard of an equality whose outcome the interpreter takes now: numbers of one type, short strings and the
    /// primitive values by identity (their types are guarded: `nil == false` and the like are constants), anything else stops.
    fn eq_guard(&mut self, _k: bool, x: TRef, y: TRef, vx: &Value, vy: &Value) {
        let (tx, ty) = (tref_t(x), tref_t(y));
        let (a, b) = (tref_ref(x), tref_ref(y));
        if tx != ty {
            // different guarded types: never equal (an integer against a float: stop, Lua compares their values)
            if matches!((tx, ty), (T_INT, T_NUM) | (T_NUM, T_INT)) {
                self.abort(Ab::Nyi);
            }
            return;
        }
        let eq = match tx {
            T_NIL | T_FALSE | T_TRUE => return,
            T_INT => vx.as_int() == vy.as_int(),
            T_NUM => vx.as_float() == vy.as_float(),
            T_STR if !vx.is_long_string() && !vy.is_long_string() => vx.as_gc() == vy.as_gc(),
            _ => {
                self.abort(Ab::Nyi);
                return;
            }
        };
        if tx == T_STR && is_k(a) && is_k(b) {
            return;
        }
        self.guard(if eq { EQ } else { NE }, tx, a, b);
    }
}

/// 143F: `RUSTYNAIL_JIT_V3_SNAPBC` (read once): 1 = a snapshot per bytecode that has a guard (the 140I policy), else snapshots only where
/// `needsnap` asks (the default).
fn snap_every_bc() -> bool {
    static K: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *K.get_or_init(|| std::env::var("RUSTYNAIL_JIT_V3_SNAPBC").as_deref() == Ok("1"))
}

/// 143F: is the step of the numeric `for` whose body starts at `head` (its `FORPREP` at `head - 1`, base register `a`) a literal: the
/// instruction in front of the `FORPREP` loads the step register (`a + 2` before the `FORPREP`) with `LOADI` / `LOADK`?
fn step_literal(p: &Proto, head: u32, a: u32) -> bool {
    let code = p.code();
    let h = head as usize;
    if h < 2 || h > code.len() {
        return false;
    }
    let i = Instruction(code[h - 2]);
    matches!(i.opcode(), Some(OpCode::Loadi) | Some(OpCode::Loadk)) && i.a() == a + 2
}

/// Arms a shadow recording (the old recorder armed a root recording at `pc` of `ci`).
pub fn start(st: &mut State, ci: Ci, pc: u32) {
    R3.with(|r| {
        let mut b = r.borrow_mut();
        let rec = b.get_or_insert_with(Rec3::new);
        let ok = rec.begin(st, ci, pc, &[]);
        ON.with(|o| o.set(ok));
        if ok {
            TOT.with(|t| {
                let mut v = t.get();
                v.started += 1;
                t.set(v);
            });
        }
    });
}

/// Arms nothing: a side recording or another start (the v3 prototype records root loops only).
pub fn disarm() {
    ON.with(|o| o.set(false));
}

/// One step of the shadow recorder; `t_v3` / `t_old` are the instructions of the two recorders on this step (0 if not counted).
pub fn step(st: &mut State, ci: Ci, pc: *const u32) {
    R3.with(|r| {
        if let Some(rec) = r.borrow_mut().as_deref_mut() {
            if rec.active {
                rec.step(st, ci, pc);
            }
        }
    });
}

/// Adds the instructions of this step: the v3 recorder's and the old one's.
pub fn account(v3: u64, old: u64) {
    R3.with(|r| {
        if let Some(rec) = r.borrow_mut().as_deref_mut() {
            rec.ins_v3 += v3;
            rec.ins_old += old;
        }
    });
}

/// The old recorder closed the recording with `ir`: compare and count.
pub fn old_closed(ir: &crate::tr::ir::TraceIr) {
    if !on() {
        return;
    }
    ON.with(|o| o.set(false));
    R3.with(|r| {
        let b = r.borrow();
        let Some(rec) = b.as_deref() else { return };
        TOT.with(|t| {
            let mut v = t.get();
            if rec.closed {
                v.v3_closed += 1;
                match compare(rec, ir) {
                    0 => v.same += 1,
                    1 => v.same_set += 1,
                    _ => v.differ += 1,
                }
                v.bc += u64::from(rec.nbc);
                v.ins_v3 += rec.ins_v3;
                v.ins_old += rec.ins_old;
                v.nir_v3 += rec.ir.len() as u64;
                v.nir_old += ir.ins.len() as u64;
                v.nsnap_v3 += u64::from(rec.sn.nsnap - 1);
                v.nsnap_old += ir.snaps.len() as u64;
                // S4: the v3 back end on the recording (shadow: the code is not installed)
                let t0 = crate::tr::phase::now();
                let res = ASM.with(|a| a.borrow_mut().assemble(&rec.ir, &rec.sn));
                let t1 = crate::tr::phase::now();
                match res {
                    Ok(bytes) => {
                        v.asm_ok += 1;
                        v.asm_ins += t1.wrapping_sub(t0);
                        v.asm_ir += rec.ir.len() as u64;
                        v.asm_bytes += bytes as u64;
                    }
                    Err(_) => v.asm_fail += 1,
                }
            } else {
                v.aborted[(rec.why as usize).min(5)] += 1;
                if rec.why == Ab::Nyi {
                    v.nyi_op[rec.why_op as usize & 127] += 1;
                }
            }
            t.set(v);
        });
    });
}

/// The old recorder aborted.
pub fn old_aborted() {
    ON.with(|o| o.set(false));
}

/// The old IR's op name in v3 terms (`None`: no v3 counterpart).
fn old_name(op: crate::tr::ir::TOp) -> &'static str {
    use crate::tr::ir::TOp as T;
    match op {
        T::Poll => "POLL",
        T::Budget => "BUDGET",
        T::Sload => "SLOAD",
        T::Uref => "UREF",
        T::Uvge => "UVGE",
        T::Uload => "ULOAD",
        T::Fload => "FLOAD",
        T::Eq => "EQ",
        T::Ne => "NE",
        T::Hmiss => "HMISS",
        T::Hrefk => "HREFK",
        T::Hload => "HLOAD",
        T::Eqref => "EQREF",
        T::Fmul | T::Mul => "MUL",
        T::Fadd | T::Add => "ADD",
        T::Fsub | T::Sub => "SUB",
        T::Fdiv => "DIV",
        T::ConvNumInt => "CONV",
        T::Hshape => "HSHAPE",
        _ => "?",
    }
}

fn old_ty(t: crate::tr::ir::Ty) -> u8 {
    use crate::tr::ir::Ty;
    match t {
        Ty::Int => T_INT,
        Ty::Num => T_NUM,
        Ty::Tab => T_TAB,
        Ty::Lcf => T_LFN,
        Ty::ShrStr | Ty::LngStr => T_STR,
        Ty::P64 => T_P64,
        Ty::U32 => T_U32,
        Ty::Nil => T_NIL,
        Ty::True => T_TRUE,
        Ty::False => T_FALSE,
        _ => 0xFF,
    }
}

/// 0 = the same op / type sequence, 1 = the same multiset in another order, 2 = different. (Guards compare by op only.)
fn compare(rec: &Rec3, ir: &crate::tr::ir::TraceIr) -> u32 {
    let key = |name: &'static str, t: u8| -> (&'static str, u8) {
        match name {
            // (guards compare by op; an `FLOAD`'s type is its field's: the old IR types the metatable load `p64`, v3 `tab`)
            "EQ" | "NE" | "POLL" | "BUDGET" | "UVGE" | "HMISS" | "EQREF" | "HSHAPE" | "FLOAD" => {
                (name, 0)
            }
            _ => (name, t),
        }
    };
    let a: Vec<(&str, u8)> = (REF_FIRST..rec.ir.nins)
        .map(|r| rec.ir.at(r))
        // (141L: the negated index of an `ALOAD` has no counterpart in the old IR)
        .filter(|i| i.o != NEG)
        .map(|i| key(OPNAMES[i.o as usize], i.t & T_MASK))
        .collect();
    let b: Vec<(&str, u8)> = ir
        .ins
        .iter()
        .map(|i| key(old_name(i.op), old_ty(i.t)))
        .collect();
    if a == b {
        return 0;
    }
    let (mut sa, mut sb) = (a.clone(), b.clone());
    sa.sort_unstable();
    sb.sort_unstable();
    let res = if sa == sb { 1 } else { 2 };
    if std::env::var_os("RUSTYNAIL_JIT_V3_DIFF").is_some()
        && DIFFS.with(|d| d.replace(d.get() + 1)) < 3
    {
        let mut s = format!(
            "[v3] recording differs ({}):\n",
            if res == 1 { "order" } else { "content" }
        );
        for r in REF_FIRST..rec.ir.nins {
            s += &format!("  v3 {}\n", rec.ir.fmt_ins(r));
        }
        s += &crate::tr::print::dump(ir);
        eprintln!("{s}");
    }
    res
}

/// One line for the phase report: the shadow comparison and the per-bytecode instructions of both recorders.
pub fn report() -> String {
    let v = TOT.with(Cell::get);
    let ps = prim_stats();
    if ps.started != 0 {
        let mut nyi = String::new();
        for (o, &n) in v.nyi_op.iter().enumerate() {
            if n != 0 {
                let name = rn_core::instruction::opcode_from_u8(o as u8)
                    .map_or_else(|| format!("op{o}"), |x| format!("{x:?}"));
                nyi += &format!(" {name}:{n}");
            }
        }
        let bar = |k: usize| super::call::BAR_CALLS[k].load(std::sync::atomic::Ordering::Relaxed);
        let (lok, lundo, lphi, ldce, labc) = super::loop_::stats();
        return format!(
            " v3 primary: started {} installed {} fallback {} failed {} refused_heads {} ir {} snaps {} bytes {} farr {} astores {} nyi_at{} barriers {}/{} short {} oldp {} lazy {} retf {} tailf {} refused_at{} \
             loop ok {lok} undo(room/type/fail/swap/aref/phiov/slot/asm) {lundo:?} phis {lphi} dce {ldce} abc {labc}",
            ps.started, ps.installed, ps.fallback, ps.failed, ps.refused_heads, ps.ir, ps.snaps, ps.bytes, ps.farr_loads, ps.astores, nyi, bar(0), bar(1), ps.short,
            ps.old_parent, ps.lazy_sides, ps.retf, ps.tailf, refused_histogram()
        );
    }
    if v.started == 0 {
        return String::new();
    }
    let per = |x: u64| {
        if v.bc == 0 {
            0.0
        } else {
            x as f64 / v.bc as f64
        }
    };
    let mut nyi = String::new();
    for (o, &n) in v.nyi_op.iter().enumerate() {
        if n != 0 {
            let name = rn_core::instruction::opcode_from_u8(o as u8)
                .map_or_else(|| format!("op{o}"), |x| format!("{x:?}"));
            nyi += &format!(" {name}:{n}");
        }
    }
    format!(
        " v3 started {} closed {} same {} same_set {} differ {} aborted(nyi/frame/type/full/fail) {}/{}/{}/{}/{} \
         bytecodes {} v3_per_bc {:.0} old_per_bc {:.0} ir v3/old {}/{} snaps v3/old {}/{} nyi_at{} \
         asm ok/fail {}/{} asm_per_ir {:.0} bytes_per_trace {:.0}",
        v.started,
        v.v3_closed,
        v.same,
        v.same_set,
        v.differ,
        v.aborted[1],
        v.aborted[2],
        v.aborted[3],
        v.aborted[4],
        v.aborted[5],
        v.bc,
        per(v.ins_v3),
        per(v.ins_old),
        v.nir_v3,
        v.nir_old,
        v.nsnap_v3,
        v.nsnap_old,
        nyi,
        v.asm_ok,
        v.asm_fail,
        if v.asm_ir == 0 { 0.0 } else { v.asm_ins as f64 / v.asm_ir as f64 },
        if v.asm_ok == 0 { 0.0 } else { v.asm_bytes as f64 / v.asm_ok as f64 }
    )
}
