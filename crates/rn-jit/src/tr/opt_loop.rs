//! Loop optimisation by peeling (docs/JIT_TRACE.md 6.4, 7.8; TR24, TR24e) with memory forwarding (6.6, TR13, see
//! [`super::opt_mem`]).
//!
//! # What the pass does
//!
//! The recorder closes one *rolled* iteration (`loop_at = None`, 7.8): `POLL; BUDGET n; [entry checks]; body`, with
//! the slots the iteration wrote listed in [`Recorded::writeback`]. This pass re-emits that iteration twice through the
//! folding / CSE [`Builder`] and the memory log:
//!
//! * the **pre-roll** copy, in which every live-in slot is its own `SLOAD` (the stack at trace entry); then `LOOP`;
//! * the **body** copy, in which a live-in slot is *the pre-roll's final value of that slot* (`subst`, LuaJIT's
//!   copy-substitution): the body is exactly "one more iteration" (TR24a). Everything the body computes from
//!   invariant values CSEs to the pre-roll copy and disappears (hoisting, also of the guards that depend only on
//!   invariants); loads that no store between the pre-roll copy and the body copy may alias become the pre-roll load
//!   (the memory log sees the pre-roll's stores after the load and the body's stores before it, TR24b); loads that a
//!   must-alias store feeds are forwarded (store-to-load, also across the back-edge: the pre-roll store feeds the body
//!   load).
//!
//! A pre-roll ref `e` that the body uses stands for *`e` in the previous iteration*. If the body has its own copy of
//! `e` (`b(e) != e`) the value is loop carried and `e` gets a `PHI(e, b(e))` (slot PHIs and non-slot PHIs alike,
//! TR24e); every body use of `e` then names the PHI. The recorded `S_H` map is emitted for `POLL` / `BUDGET` after
//! `LOOP` and for the body copies of the entry guards (state at `H` of the next iteration, TR27b).
//!
//! The pass also leaves the **rolled** layout with intra-iteration forwarding when only `-fwd` is on (`-loop`).
//!
//! Anything the pass cannot do (a constant-false guard in the body, more than [`MAX_PHI`] PHIs, too many
//! instructions or snapshots, a PHI whose operand types differ) leaves the recorded rolled trace unchanged.

use super::ir::*;
use super::mutants;
use super::opt_mem::{self, Found};
use super::ra::MAX_PHI;
use super::record::Recorded;
use super::snap;
use super::TraceOpts;
use crate::fx::{HashMap, HashSet};
use std::collections::BTreeMap;

/// The pass-list entry (`loop`, `fwd`): see the module documentation.
pub fn run(rec: &mut Recorded, opts: &TraceOpts) -> Result<(), String> {
    if rec.ir.loop_at.is_some() || !(opts.loop_opt || opts.fwd) || !rec.ir.segs.is_empty() {
        // (N2b: a trace with `RETF`s is a rolled side trace: slots, `UVREL` and the frame change under it; the passes below assume one root frame)
        return Ok(());
    }
    let peel = opts.loop_opt && shaped_for_peeling(&rec.ir);
    match transform(rec, opts, peel, false) {
        Ok(()) => Ok(()),
        // everything the optimiser gives up on keeps the recorded rolled trace
        Err(Gave::Up(why)) => {
            NOTE_STATS.with(|c| c.set(None));
            NOTE.with(|n| *n.borrow_mut() = format!("loop: gave up: {why}"));
            Ok(())
        }
    }
}

/// Section 113C: what is left of the forwarding pass of a side / stitched trace whose recorder forwarded while it recorded: the trace
/// as the pass left it when it found nothing to replace (the writeback by slot, the notes of the recording dropped, the dead
/// instructions swept). A trace with an op that is not header-safe stays as recorded, as the pass left it (but for the sweep).
fn fwd_post(rec: &mut Recorded, opts: &TraceOpts, hashed: bool) {
    for i in &rec.ir.ins {
        if (!opt_mem::header_safe_ins(i, opts.hdrlib) && !mutants::active("hdr_op_no_barrier"))
            || matches!(i.op, TOp::Loop | TOp::Phi)
        {
            NOTE_STATS.with(|c| c.set(None));
            NOTE.with(|n| *n.borrow_mut() = format!("fwd: gave up: header-mutating op {:?}", i.op));
            return;
        }
    }
    // the loop state: the final value of every slot the segment wrote, by slot
    let sorted = rec.writeback.windows(2).all(|w| w[0].slot < w[1].slot);
    if !sorted {
        // Keep the last entry per slot (matching the previous BTreeMap semantics) without allocating.
        rec.writeback.sort_by_key(|e| e.slot);
        let n = rec.writeback.len();
        if n > 1 {
            let mut w = 0usize;
            for r in 0..n {
                if r + 1 < n && rec.writeback[r].slot == rec.writeback[r + 1].slot {
                    continue;
                }
                rec.writeback[w] = rec.writeback[r];
                w += 1;
            }
            rec.writeback.truncate(w);
        }
    }
    let ir = &mut rec.ir;
    // what the copy does not carry over (`Em::new`)
    ir.gm_end_site = false;
    ir.hoisted = false;
    ir.carry.clear();
    ir.presize.clear();
    ir.replay.clear();
    ir.replay_range = Default::default();
    // The dead instructions: the sweep of the pass walked every snapshot map of every trace to find them (cd: 2.19 M instructions for
    // 247 traces, 35 dead instructions of 13.5 k). A header load or an address that no instruction uses is dead whatever the snapshots
    // say (no map names an internal value), and that and an unused `SLOAD` is what a recording leaves behind: [`dead_recorded`]
    // looks for one with one walk over the instructions, and only a trace that has one is swept.
    INPLACE[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if dead_recorded(ir, &rec.writeback) {
        INPLACE[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = cleanup_dead_ir(ir, &mut rec.writeback, false);
    }
    if hashed && !mutants::active("rfwd_consts_as_recorded") {
        canon_consts(ir, &mut rec.writeback);
    }
    NOTE_STATS.with(|c| c.set(Some((false, Stats::default()))));
}

/// Section 113C: does the trace hold an instruction of the kinds a recording leaves dead: a header load or an address computation
/// (`FLOAD`, `AREF`, `UREF` without a guard) that no instruction uses (no snapshot map names an internal value), or an unchecked
/// `SLOAD` that no instruction, no snapshot map and no writeback entry names? One walk over the instructions from the end (an
/// instruction that is not dead marks its operands); the maps are read only when an `SLOAD` has no instruction that uses it.
fn dead_recorded(ir: &TraceIr, wb: &[SnapEntry]) -> bool {
    thread_local! {
        static USED: std::cell::RefCell<Vec<bool>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let n = ir.ins.len();
    USED.with(|cell| {
        let mut used = cell.borrow_mut();
        used.clear();
        used.resize(n, false);
        let mut loads = 0usize;
        for x in (0..n).rev() {
            let i = &ir.ins[x];
            if !used[x] && i.flags & F_GUARD == 0 {
                match i.op {
                    TOp::Fload | TOp::Aref | TOp::Uref => return true,
                    TOp::Sload => {
                        loads += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            let (ra, rb) = i.op.ref_operands();
            if ra && i.a >= REF_BIAS {
                used[usize::from(i.a - REF_BIAS)] = true;
            }
            if rb && i.b >= REF_BIAS {
                used[usize::from(i.b - REF_BIAS)] = true;
            }
            if let Some(t) = i.third() {
                if t >= REF_BIAS && usize::from(t - REF_BIAS) < n {
                    used[usize::from(t - REF_BIAS)] = true;
                }
            }
        }
        if loads == 0 {
            return false;
        }
        // (the unused `SLOAD`s are the unmarked ones: each one a map names is no candidate any more)
        for e in wb.iter().chain(&ir.snapmap) {
            if e.r >= REF_BIAS {
                let x = usize::from(e.r - REF_BIAS);
                if x < n && !used[x] {
                    used[x] = true;
                    let i = &ir.ins[x];
                    if i.op == TOp::Sload && i.flags & F_GUARD == 0 {
                        loads -= 1;
                        if loads == 0 {
                            return false;
                        }
                    }
                }
            }
        }
        true
    })
}

/// Section 113C: the constants of a trace whose shape hash is read (Q3: every trace but a side trace), numbered by first use (the
/// operands of the instructions in order, the writeback, the snapshot maps) and without the ones nothing names: the recorder interns a
/// constant before it knows whether its instruction is emitted (a table size of a guard that forwarding covers), so two recordings of
/// one shape would differ in a constant that no code reads.
fn canon_consts(ir: &mut TraceIr, wb: &mut [SnapEntry]) {
    let mut s = take_cleanup_scratch();
    s.canon_map.clear();
    s.canon_map.resize(ir.k.len() + 1, NOREF);
    s.canon_k.clear();
    let old = std::mem::take(&mut ir.k);
    let map = &mut s.canon_map;
    let k = &mut s.canon_k;
    let mut m = |r: Ref| -> Ref {
        if r == NOREF || r >= REF_BIAS {
            return r;
        }
        let x = usize::from(r);
        if map[x] == NOREF {
            k.push(old[x - 1]);
            map[x] = k.len() as Ref;
        }
        map[x]
    };
    for i in &mut ir.ins {
        let (ra, rb) = i.op.ref_operands();
        if ra {
            i.a = m(i.a);
        }
        if rb {
            i.b = m(i.b);
        }
        if let Some(t) = i.third() {
            i.aux = i.aux_with_third(m(t));
        }
    }
    for e in wb.iter_mut() {
        e.r = m(e.r);
    }
    for e in &mut ir.snapmap {
        e.r = m(e.r);
    }
    ir.k = old;
    ir.k.clear();
    ir.k.extend_from_slice(k);
    ir.kidx.clear();
    ir.kidx_n = 0;
    put_cleanup_scratch(s);
}

/// H1: forwarding and load CSE on a side or stitched trace (a rolled, loop-free segment): the rolled layout of [`run`] without the
/// peel. A trace that ends at a stitching exit has the always-false guard `EQ #0 #1` at its end, which [`Em::copy_one`] copies as is.
pub fn run_fwd(rec: &mut Recorded, opts: &TraceOpts) -> Result<(), String> {
    run_fwd_ex(rec, opts, true)
}

/// [`run_fwd`]; `hashed`: the shape hash of the trace is read (Q3: every trace but a side trace), so the constants must be numbered as the copy
/// numbers them (section 111B-P, `nofwd`).
pub fn run_fwd_ex(rec: &mut Recorded, opts: &TraceOpts, hashed: bool) -> Result<(), String> {
    // N3a: a trace with `RETF`s is rolled and loop-free, so forwarding / load CSE apply (a `RETF` touches no heap memory; it cuts the `UVREL` chain)
    if rec.ir.loop_at.is_some() || !opts.fwd || mutants::active("sidefwd_off") {
        return Ok(());
    }
    // Section 113C: the recorder forwarded while it recorded: nothing is left to replace — unless guarded table
    // alias disambiguation (`tabsep`) can forward across distinct array tables after an `ASTORE`.
    if rec.ir.rfwd && opts.nofwd != 0 {
        let mut want_tabsep = false;
        if opts.uvsep & 1 != 0 {
            let ir = &rec.ir;
            let ins = &ir.ins;
            let arr_info = |r: Ref| -> Option<(u32, Ref, Ref, i64)> {
                if !TraceIr::is_ins(r) {
                    return None;
                }
                let ar = &ins[usize::from(r - REF_BIAS)];
                if ar.op != TOp::Aref || !TraceIr::is_ins(ar.a) {
                    return None;
                }
                let fl = &ins[usize::from(ar.a - REF_BIAS)];
                if fl.op == TOp::Fload && fl.b == super::ir::Field::Array as Ref && fl.aux != 0 {
                    let (base, off) = opt_mem::canon(ir, ar.b);
                    Some((fl.aux, ar.a, base, off))
                } else {
                    None
                }
            };
            let hash_info = |r: Ref| -> Option<(u32, Ref, Ref, bool)> {
                if !TraceIr::is_ins(r) {
                    return None;
                }
                let hr = &ins[usize::from(r - REF_BIAS)];
                if !matches!(hr.op, TOp::Hrefk | TOp::Hrefv) || !TraceIr::is_ins(hr.a) {
                    return None;
                }
                let fl = &ins[usize::from(hr.a - REF_BIAS)];
                if fl.op == TOp::Fload && fl.b == super::ir::Field::Node as Ref && fl.aux != 0 {
                    Some((fl.aux, hr.a, hr.b, hr.op == TOp::Hrefv))
                } else {
                    None
                }
            };
            // Exact necessary condition for `tabsep` (`opt_mem::find_sep`) to forward a load:
            // an earlier access of the exact same `(fload_ref, key)` must precede a store to a
            // different known `tid` whose key can alias the load's key.
            #[derive(Default)]
            struct TabsepWs {
                arr_seen: Vec<(u16, u16, i64, u32)>,
                arr_st: Vec<(u32, u16, i64, u32)>,
                hash_seen: Vec<(u16, u16, u32)>,
                hash_st: Vec<(u32, u16, bool, u32)>,
            }
            thread_local! {
                static TS_WS: std::cell::RefCell<TabsepWs> = std::cell::RefCell::new(TabsepWs::default());
            }
            want_tabsep = TS_WS.with(|cell| {
                let mut ws = cell.borrow_mut();
                ws.arr_seen.clear();
                ws.arr_st.clear();
                ws.hash_seen.clear();
                ws.hash_st.clear();
                let mut arr_seq = 0u32;
                let mut hash_seq = 0u32;

                for x in ins {
                    match x.op {
                        TOp::Astore => {
                            if let Some((tid, fl, base, off)) = arr_info(x.a) {
                                if !ws
                                    .arr_seen
                                    .iter()
                                    .any(|&(f, b, o, _)| f == fl && b == base && o == off)
                                {
                                    ws.arr_seen.push((fl, base, off, arr_seq));
                                }
                                arr_seq += 1;
                                ws.arr_st.push((tid, base, off, arr_seq));
                            }
                        }
                        TOp::Aload => {
                            if let Some((tid, fl, base, off)) = arr_info(x.a) {
                                let prev_seq = ws
                                    .arr_seen
                                    .iter()
                                    .find(|&&(f, b, o, _)| f == fl && b == base && o == off)
                                    .map(|e| e.3);
                                if x.flags & F_GUARD != 0 {
                                    if let Some(s0) = prev_seq {
                                        if ws.arr_st.iter().any(|&(st_tid, sb, so, sq)| {
                                            sq > s0
                                                && st_tid != tid
                                                && !(sb == base && so != off)
                                                && !(sb == NOREF && base == NOREF && so != off)
                                        }) {
                                            return true;
                                        }
                                    }
                                }
                                if prev_seq.is_none() {
                                    ws.arr_seen.push((fl, base, off, arr_seq));
                                }
                            }
                        }
                        TOp::Hstore => {
                            if let Some((tid, fl, key, dyn_k)) = hash_info(x.a) {
                                if !ws.hash_seen.iter().any(|&(f, k, _)| f == fl && k == key) {
                                    ws.hash_seen.push((fl, key, hash_seq));
                                }
                                hash_seq += 1;
                                ws.hash_st.push((tid, key, dyn_k, hash_seq));
                            }
                        }
                        TOp::Hload => {
                            if let Some((tid, fl, key, dyn_k)) = hash_info(x.a) {
                                let prev_seq = ws
                                    .hash_seen
                                    .iter()
                                    .find(|&&(f, k, _)| f == fl && k == key)
                                    .map(|e| e.2);
                                if x.flags & F_GUARD != 0 {
                                    if let Some(s0) = prev_seq {
                                        let is_const = !dyn_k && TraceIr::is_const(key);
                                        if ws.hash_st.iter().any(|&(st_tid, sk, sdyn, sq)| {
                                            sq > s0
                                                && st_tid != tid
                                                && !(!sdyn
                                                    && is_const
                                                    && TraceIr::is_const(sk)
                                                    && sk != key)
                                        }) {
                                            return true;
                                        }
                                    }
                                }
                                if prev_seq.is_none() {
                                    ws.hash_seen.push((fl, key, hash_seq));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                false
            });
        }
        if !want_tabsep {
            fwd_post(rec, opts, hashed);
            return Ok(());
        }
    }
    match transform(rec, opts, false, true) {
        Ok(()) => Ok(()),
        Err(Gave::Up(why)) => {
            NOTE_STATS.with(|c| c.set(None));
            NOTE.with(|n| *n.borrow_mut() = format!("fwd: gave up: {why}"));
            Ok(())
        }
    }
}

/// Section 113C: side / stitched recordings that forwarded while recording (`[0]`), and those of them that were swept for a dead header
/// load, address or `SLOAD` (`[1]`).
pub static INPLACE: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

thread_local! {
    /// The summary of the last [`run`] on this thread (tests and `VERBOSE=2`).
    static NOTE: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// Section 80.2 (`M1`): the statistics of the last successful run, formatted only when [`last_note`] asks (`NOTE` is then
    /// stale).
    static NOTE_STATS: std::cell::Cell<Option<(bool, Stats)>> = const { std::cell::Cell::new(None) };
}

fn note_text(peel: bool, stats: &Stats) -> String {
    format!(
        "{}: {} phis, {} hoisted, {} forwarded, {} loads cse'd",
        if peel { "peeled" } else { "rolled+fwd" },
        stats.phis,
        stats.hoisted,
        stats.forwarded,
        stats.load_cse
    )
}

/// The one-line summary of the last [`run`] of this thread (`peeled: 4 phis, 12 hoisted, 3 forwarded ...`).
pub fn last_note() -> String {
    if let Some((peel, st)) = NOTE_STATS.with(std::cell::Cell::get) {
        return note_text(peel, &st);
    }
    NOTE.with(|n| n.borrow().clone())
}

/// Section 92.1: would [`run`] peel this recorded iteration (shaped for peeling, no header-mutating instruction at `hdrlib`)? The `reroot` re-record of a
/// peeled root that would come out rolled is dropped (`cache::reroot_rolled_drop`).
pub fn peelable(ir: &TraceIr, hdrlib: u32) -> bool {
    shaped_for_peeling(ir) && ir.ins.iter().all(|i| opt_mem::header_safe_ins(i, hdrlib))
}

/// A recorded iteration starts with `POLL, BUDGET` on snapshot 0 (the loop-top charge); anything else is not peeled.
fn shaped_for_peeling(ir: &TraceIr) -> bool {
    ir.ins.len() >= 2 && ir.ins[0].op == TOp::Poll && ir.ins[1].op == TOp::Budget
}

#[derive(Debug)]
enum Gave {
    Up(String),
}

impl From<IrAbort> for Gave {
    fn from(a: IrAbort) -> Gave {
        Gave::Up(format!("{a:?}"))
    }
}

fn up<T>(s: impl Into<String>) -> Result<T, Gave> {
    Err(Gave::Up(s.into()))
}

/// Statistics of one run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// PHIs emitted (slot and non-slot).
    pub phis: usize,
    /// Pre-roll instructions the body reuses unchanged (loop invariant).
    pub hoisted: usize,
    /// Loads replaced by a stored value.
    pub forwarded: usize,
    /// Loads replaced by an earlier load.
    pub load_cse: usize,
    /// P2 bundle 2: `NE` upvalue-separation guards emitted (`uvsep`).
    pub uvsep_guards: usize,
    /// Section 79.11 (`selfst`): array stores of the value the element already holds, dropped.
    pub self_stores: usize,
    /// Section 111A.4 (`hdrbar`): ops that are not header-safe passed as barriers.
    pub barriers: usize,
    /// Section 154G (`ivreduce`): a snapshot entry names the carried negated index (flagged `SNAP_NEG`).
    pub ivr: bool,
}

/// Section 151B.1 (`tbardedupe`): `TBAR`s dropped as repeats within a region (process-wide, statistics).
pub static TBAR_DEDUPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 111A.4 (`hdrbar`): traces the forward / loop pass optimised across at least one barrier op (process-wide, statistics).
pub static HDRBAR_TRACES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 124B.3 (`hdrbar` bit 3): peels across barriers declined as not worth it (process-wide, statistics).
pub static HDRBAR_DECLINED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 131B.2 (`hdrbar` bit 4): of those, the peels declined before they were built (process-wide, statistics).
pub static HDRBAR_PREDICTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 131B.2 (`hdrbar` bit 4): of those, the ones declined because the head had declined before (process-wide, statistics).
pub static HDRBAR_REMEMBERED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 131B.2 (`hdrbar` bit 4): the longest recorded iteration (IR instructions) whose peel across barriers is built: a longer one doubles
/// a large body for a loop that is rarely entered often enough to pay for it (raytrace's lights loop root: 518 instructions, 34 entries).
pub const HDRBAR_PEEL_MAX: usize = 400;

/// Section 221 (`hdrbar` bit 5): a recorded iteration of at most this many IR instructions keeps its peel across barriers whatever its body reuses:
/// in a tight loop the fixed work of the rolled layout (poll, budget, the entry loads and their type checks) and the allocations that only the
/// peeled layout sinks matter more than the reuse count (`micro/newtable` 9.5x, `lib/len_tbl` 1.6x fewer instructions).
pub const HDRBAR_SMALL: usize = 48;

/// Section 221 (`hdrbar` bit 5): may the bit keep a peel of this recording at all? Not one with presized insertions (the peel's copy drops the
/// notes: a loop that fills a fresh table field by field would rehash it at every insertion), and not one of a head whose trace was flushed
/// before (its types do not hold still: the rolled root grows side traces from its type guards, a peeled one is flushed again).
fn hdrbar_may(rec: &Recorded, opts: &TraceOpts) -> bool {
    opts.hdrbar & 32 != 0
        // (MUTANT `hdrbar_small_presize`: presized insertions do not stop the exemption)
        && (rec.ir.presize.is_empty() || mutants::active("hdrbar_small_presize"))
        // (MUTANT `hdrbar_small_reflush`: a flushed head is exempted again)
        && (!opts.reflushed || mutants::active("hdrbar_small_reflush"))
}

/// Section 221 (`hdrbar` bit 5): is the recorded iteration small enough to keep its peel without asking the worth rule? A loop over a `gmatch`
/// iterator is not: it runs a few times per entry (the words of one line), so the pre-roll is what runs.
fn hdrbar_small(rec: &Recorded, opts: &TraceOpts) -> bool {
    hdrbar_may(rec, opts)
        && rec.ir.ins.len() <= HDRBAR_SMALL
        // (MUTANT `hdrbar_small_never`: the exemption is inert)
        && !mutants::active("hdrbar_small_never")
        // (MUTANT `hdrbar_small_gmatch`: a `gmatch` loop is exempted like any other)
        && (mutants::active("hdrbar_small_gmatch")
            || !rec
                .ir
                .ins
                .iter()
                .any(|i| i.op == TOp::Lib && i.aux & 0xFF == super::ir::lib::GMATCH))
}
/// Section 131B.2: the log entries [`predict_reuse`] looks back over per load (a bound on the walk; the optimiser's own lookup has none).
const PREDICT_SCAN: usize = 32;
thread_local! {
    /// Section 131B.2: the last [`run`] of this thread declined a peel across barriers (read and cleared by the driver: [`take_declined`]).
    static DECLINED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Section 131B.2 (`hdrbar` bit 4): did the loop pass decline a peel across barriers since the last call? (and clears the flag)
pub fn take_declined() -> bool {
    DECLINED.with(|c| c.replace(false))
}

#[derive(Clone)]
struct Em<'a> {
    src: &'a TraceIr,
    rec: &'a Recorded,
    b: Builder,
    /// (Section 113C: with an index per key: a lookup does not walk the log.)
    log: opt_mem::MemIdx,
    fwd: bool,
    /// H1: `snap_of` is the identity (the snapshots are copied at the end, in order): [`run_fwd`].
    keep_snaps: bool,
    body: bool,
    /// `src` instruction index -> output ref of the copy being emitted.
    sub: Vec<Ref>,
    /// The pre-roll copy's `sub`, kept for the body.
    pre_sub: Vec<Ref>,
    /// Section 85.2 (`FWDK`): the output constant of each source constant, indexed by the source constant ref (`NOREF`: not copied yet).
    kmap_d: Vec<Ref>,
    /// Section 113C (`LOOP3`): `loop_state` in slot order (made when the body's first snapshot is copied). (A guard's snapshot is copied
    /// when the guard is emitted; section 115C deleted the eager copy.)
    state_vec: Vec<SnapEntry>,
    /// Section 184AS (`snaplive`): the caller frames of the last snapshot the frame liveness looked at.
    dmemo: super::sink::LiveMemo,
    /// Section 112 (`LOOP2`): the copies of the source snapshots, indexed by the source snapshot (`u32::MAX`: not copied in this copy).
    /// (Section 115C deleted the `HashMap` of the old path.)
    snap_memo_d: Vec<u32>,
    /// Section 112 (`LOOP2`): per source snapshot, where its frame links start in `src.frames` (one more entry than snapshots).
    frame_off: Vec<u32>,
    /// Section 112 (`LOOP2`): the entries of the snapshot being copied (reused).
    ebuf: Vec<SnapEntry>,
    /// Reusable buffer for pruned snapshot entries in [`Em::new_snap`].
    snap_kept: Vec<SnapEntry>,
    /// Section 112 (`LOOP2`): per stack slot, the stamp of the last body snapshot whose recorded map names it (`body_snap`).
    seen: Vec<u32>,
    stamp: u32,
    snap_step: Vec<u32>,
    entry_snap_out: Option<u32>,
    /// Snapshots created while emitting the body (their maps hold previous-iteration refs).
    body_snaps: Vec<u32>,
    s_h: Option<u32>,
    s_h_charged: Option<u32>,
    /// Final value of every slot the iteration writes: `(slot, pre-roll ref, flags)`, by slot.
    loop_state: BTreeMap<u16, (Ref, u16)>,
    /// Pre-roll output ref -> the `src` instruction that created it.
    /// (Section 113C: a table by the output instruction; `u32::MAX`: none.)
    creator: Vec<u32>,
    /// `ULT idx, bound` guards emitted so far, as `(canon(idx), bound)`: a later guard of the same value is redundant.
    bounds: Vec<((Ref, i64), Ref)>,
    /// BUNDLE-1: `TrLimits::hdrlib` (see `opt_mem::header_safe_ins`).
    hdrlib: u32,
    /// P2 bundle 2: `TrLimits::uvsep` (see `opt_mem::MemLog::find_sep`).
    uvsep: bool,
    /// `(min(a, b), max(a, b))` pointer-disjointness guards (`TOp::Ne`) already emitted in the pre-roll (or current body iteration).
    sep_done: Vec<(Ref, Ref)>,
    /// Section 79.11: `TrLimits::selfst`.
    selfst: bool,
    /// Section 151A.1: `TrLimits::fwdnil`.
    fwdnil: bool,
    /// Section 151B.1 (`tbardedupe` bit 0): drop a `TBAR` of a (table, value, kind) already barriered since the last collector-step point.
    tbardedupe: bool,
    /// Wave 16 (`tbardedupe` bit 1): hoist invariant table barriers out of GC-free loop bodies.
    tbarhoist: bool,
    /// Section 151B.2 (`arefhoist`).
    arefhoist: bool,
    /// `tbardedupe`: the output `(table, value, aux)` triples barriered in the current region (cleared at every instruction that can run a
    /// collector step or helper: anything but the `farr_safe` set, `POLL`, `BUDGET`, `LOOP`, `PHI`).
    tbar_seen: Vec<(Ref, Ref, u32)>,
    /// Pre-roll refs of loop-invariant tables whose backward barrier was hoisted out of a GC-free loop body (`aux = 2`).
    hoisted_tbars: Vec<Ref>,
    /// The `LOOP` marker (body copy only).
    loop_ref: Ref,
    stats: Stats,
    /// BUNDLE-L A (`aidx`): peeled layout only; `aref_loaded[n]`: the `src` instruction `n` is an `AREF` with an `ALOAD` user.
    aidx: bool,
    /// Section 154G stage 2 (`ivreduce2`): the register slack the policy keeps (`-1`: `aidx` is not under the policy).
    aidx2: i64,
    /// Section 154G stage 2: an `AREF` of the body got a complemented index from `aidx_aux`.
    aidx_used: bool,
    /// Section 154G stage 2: the body accesses per complemented index ref (an invariant one, or one that two accesses share, saves the `mov; neg` / `mov; not`).
    aidx_uses: HashMap<Ref, u32>,
    peeling: bool,
    aref_loaded: Vec<bool>,
    /// BUNDLE-L B (`bhoist`): the `src` bounds guards (`ULT k + c, asize`) whose check the pre-roll guards of `plan_bhoist` cover, as
    /// `src index -> (bound src ref, k0, c)`.
    bhoist: bool,
    hoisted_ult: HashMap<usize, (Ref, Ref, i64)>,
    /// Source indices of `GE iv #0` guards hoisted into the pre-roll for `+1` counted `FORLOOP` IVs.
    hoisted_ge: HashSet<usize>,
    aidx_memo: HashMap<usize, u32>,
    /// N1b (`nidx`): the induction values of the loop: pre-roll ref `e` (the loop-carried value of an induction slot, `ADD x, #s` of the entry `SLOAD`
    /// `x`) -> (the pre-roll `NEG e`, `s`). `nidx_used`: the `e` whose negation an access of the body used (they get the back-edge update).
    nidx: bool,
    nidx_plan: BTreeMap<Ref, (Ref, i64)>,
    nidx_used: HashSet<Ref>,
    /// Section 154G (`ivreduce`).
    ivreduce: bool,
    /// N1b: pre-roll `NEG e` -> the body's `ADD ne, #-s` (the value its PHI takes from the body).
    nidx_back: HashMap<Ref, Ref>,
    /// 5.4 (peeled layout): two entry `SLOAD`s whose slots hold the same final value at the end of the iteration (the control variable
    /// `R[A+3]` and the internal index `R[A]` of a numeric `for`, see [`ctl_pairs`]), keyed by the index of the later one:
    /// `src index -> (alias, canonical)`. The pre-roll guards that the two values are equal and the alias stands for the canonical one.
    ctl_pair: HashMap<usize, (usize, usize)>,
    /// The equality guards of `ctl_pair` not yet emitted (they follow the entry `SLOAD`s): `(alias, canonical, aux)`.
    ctl_eq: Vec<(Ref, Ref, u32)>,
    /// Section 111A.4 (`TrLimits::hdrbar`): an op that is not header-safe is a barrier of the header facts and the memory log at its position
    /// instead of the end of the pass.
    hdrbar: bool,
    /// `hdrbar`: no `FLOAD` emitted below this ref may stand for a later one (the last barrier that can touch any table).
    hdr_cut: Ref,
    /// `hdrbar`: per table ref, the same for the barriers that touch only that table (an insertion into / `setmetatable` of a table the trace
    /// allocated and that has not escaped).
    tab_cut: Vec<(Ref, Ref)>,
    /// On Lua 5.4, table `TLEN` (`aux == 0`) updates `BITRAS` in `Table::flags` only; cuts `Field::Flags` for that table without cutting other fields.
    flags_cut: Vec<(Ref, Ref)>,
    /// Whether the source iteration contains any table element/hash mutation or global barrier (guards table `TLEN` hoisting across iterations).
    src_mut_tab: bool,
    /// Whether the source iteration contains any hash/metatable mutation or global barrier (guards `STRMETH` / `TOSTR` / `FMT` hoisting across iterations).
    src_mut_mt: bool,
    /// Running cut for table element/hash mutations (`Astore`, `Hstore`, `Newref`, `Tset`, or global barrier).
    mut_tab_cut: Ref,
    /// Running cut for metatable/hash mutations (`Hstore`, `Newref`, `Tset`, `SETMT`, or global barrier).
    mut_mt_cut: Ref,
    /// Maps an emitted `TOp::Strto` ref to its immediately emitted `TOp::Hload` ref so CSE'd `STRTO` never reads shared scratch `exit_area`.
    strto_hload: HashMap<Ref, Ref>,
    /// `hdrbar`: the `TNEW`s (output refs) no instruction has passed on yet (stored, handed to a helper).
    fresh: Vec<Ref>,
    /// `hdrbar` 2 (bits 0..1): also the traces that are not peeled (side and stitched traces, rolled roots); 1: the peeled layout only.
    hdrbar_all: bool,
    /// Section 135C.1 (`LOOP4`): the pre-roll adopted the recording's constants, snapshots and frame links ([`Em::adopt_src`]):
    /// a constant operand is its own copy, a snapshot whose values all kept their refs is its own copy.
    adopt: bool,
    /// `adopt`: the output snapshots in the order the copies made them (the adopted ones at their first use, the new ones when made); the
    /// layout keeps the used ones in this order.
    snap_order: Vec<u32>,
}

struct EmScratch {
    log: opt_mem::MemIdx,
    sub: Vec<Ref>,
    pre_sub: Vec<Ref>,
    kmap_d: Vec<Ref>,
    state_vec: Vec<SnapEntry>,
    snap_memo_d: Vec<u32>,
    frame_off: Vec<u32>,
    ebuf: Vec<SnapEntry>,
    snap_kept: Vec<SnapEntry>,
    seen: Vec<u32>,
    snap_step: Vec<u32>,
    body_snaps: Vec<u32>,
    creator: Vec<u32>,
    bounds: Vec<((Ref, i64), Ref)>,
    sep_done: Vec<(Ref, Ref)>,
    tbar_seen: Vec<(Ref, Ref, u32)>,
    hoisted_tbars: Vec<Ref>,
    aref_loaded: Vec<bool>,
    aidx_uses: HashMap<Ref, u32>,
    hoisted_ult: HashMap<usize, (Ref, Ref, i64)>,
    hoisted_ge: HashSet<usize>,
    aidx_memo: HashMap<usize, u32>,
    nidx_back: HashMap<Ref, Ref>,
    ctl_pair: HashMap<usize, (usize, usize)>,
    ctl_eq: Vec<(Ref, Ref, u32)>,
    strto_hload: HashMap<Ref, Ref>,
    fresh: Vec<Ref>,
    snap_order: Vec<u32>,
    loop_state: BTreeMap<u16, (Ref, u16)>,
    nidx_plan: BTreeMap<Ref, (Ref, i64)>,
    nidx_used: HashSet<u16>,
    tab_cut: Vec<(Ref, Ref)>,
    flags_cut: Vec<(Ref, Ref)>,
}

thread_local! {
    static EM_POOL: std::cell::Cell<Option<EmScratch>> = const { std::cell::Cell::new(None) };
}

impl<'a> Em<'a> {
    fn recycle(mut self) {
        if self.sub.capacity() > 32768 || self.creator.capacity() > 65536 {
            return;
        }
        self.log.clear();
        self.sub.clear();
        self.pre_sub.clear();
        self.kmap_d.clear();
        self.state_vec.clear();
        self.snap_memo_d.clear();
        self.frame_off.clear();
        self.ebuf.clear();
        self.snap_kept.clear();
        self.seen.clear();
        self.snap_step.clear();
        self.body_snaps.clear();
        self.creator.clear();
        self.bounds.clear();
        self.sep_done.clear();
        self.tbar_seen.clear();
        self.hoisted_tbars.clear();
        self.aref_loaded.clear();
        self.aidx_uses.clear();
        self.hoisted_ult.clear();
        self.hoisted_ge.clear();
        self.aidx_memo.clear();
        self.nidx_back.clear();
        self.ctl_pair.clear();
        self.ctl_eq.clear();
        self.strto_hload.clear();
        self.fresh.clear();
        self.snap_order.clear();
        self.loop_state.clear();
        self.nidx_plan.clear();
        self.nidx_used.clear();
        self.tab_cut.clear();
        self.flags_cut.clear();
        EM_POOL.with(|p| {
            p.set(Some(EmScratch {
                log: self.log,
                sub: self.sub,
                pre_sub: self.pre_sub,
                kmap_d: self.kmap_d,
                state_vec: self.state_vec,
                snap_memo_d: self.snap_memo_d,
                frame_off: self.frame_off,
                ebuf: self.ebuf,
                snap_kept: self.snap_kept,
                seen: self.seen,
                snap_step: self.snap_step,
                body_snaps: self.body_snaps,
                creator: self.creator,
                bounds: self.bounds,
                sep_done: self.sep_done,
                tbar_seen: self.tbar_seen,
                hoisted_tbars: self.hoisted_tbars,
                aref_loaded: self.aref_loaded,
                aidx_uses: self.aidx_uses,
                hoisted_ult: self.hoisted_ult,
                hoisted_ge: self.hoisted_ge,
                aidx_memo: self.aidx_memo,
                nidx_back: self.nidx_back,
                ctl_pair: self.ctl_pair,
                ctl_eq: self.ctl_eq,
                strto_hload: self.strto_hload,
                fresh: self.fresh,
                snap_order: self.snap_order,
                loop_state: self.loop_state,
                nidx_plan: self.nidx_plan,
                nidx_used: self.nidx_used,
                tab_cut: self.tab_cut,
                flags_cut: self.flags_cut,
            }));
        });
    }

    fn new(rec: &'a Recorded, opts: &TraceOpts) -> Em<'a> {
        let mut pooled = EM_POOL.with(|p| p.take());
        let mut b = Builder::new(opts.fold, opts.cse);
        // Section 49 (`PASSES`): the output holds about two copies of the input (pre-roll and body)
        b.ir.ins.reserve(2 * rec.ir.ins.len() + 8);
        b.ir.snaps.reserve(2 * rec.ir.snaps.len() + 4);
        b.ir.snapmap.reserve(2 * rec.ir.snapmap.len() + 16);
        b.ir.k.reserve(rec.ir.k.len() + 8);
        // DYNMASK: every op that can rehash a table makes `copy_one` give up, so a dynamic-mask `HREFV` is stable across the trace
        b.cse_dyn_href = true;
        b.ir.head = rec.ir.head;
        b.ir.extent = rec.ir.extent;
        b.ir.depth = rec.ir.depth;
        b.ir.deps = rec.ir.deps.clone();
        b.ir.segs = rec.ir.segs.clone();
        b.ir.seg_refund = rec.ir.seg_refund.clone();
        // H1: the flags of a function-entry / recursion root (`run_fwd` is the first pass that sees them)
        b.ir.fn_root = rec.ir.fn_root;
        b.ir.entry_top = rec.ir.entry_top;
        b.ir.rec_call = rec.ir.rec_call;
        b.ir.rec_ret = rec.ir.rec_ret;
        b.ir.idfold = rec.ir.idfold;
        b.ir.rec_trip = rec.ir.rec_trip;
        b.ir.lib_site = rec.ir.lib_site;
        b.ir.midfold = rec.ir.midfold;
        b.ir.dyn_sites = rec.ir.dyn_sites.clone();
        // R1: the carried loads of a side trace and where the parent's exit has their values; the pruning info of the recording
        b.ir.carry_in = rec.ir.carry_in.clone();
        b.ir.carry_store = rec.ir.carry_store.clone();
        b.ir.carry_link = rec.ir.carry_link;
        // Section 52: the side trace keeps its replayed tables sunk (the parent's exit enters it without materialising them)
        b.ir.resink = rec.ir.resink;
        b.ir.prune = rec.ir.prune.clone();
        // Section 111A.4 (`hdrbar`): with a barrier op in the trace the header facts are no longer trace-wide: a dynamic-mask `HREFV` is not
        // merged, and (below) the bounds hoist and the negated index, which assume array sizes that hold for the whole loop, are left out
        let has_bar = opts.hdrbar != 0
            && !mutants::active("hdrbar_never")
            && rec
                .ir
                .ins
                .iter()
                .any(|i| i.op != TOp::Tnew && !opt_mem::header_safe_ins(i, opts.hdrlib));
        if has_bar {
            b.cse_dyn_href = false;
        }
        let mut em = Em {
            src: &rec.ir,
            rec,
            b,
            log: match pooled.as_mut() {
                Some(s) => {
                    let mut l = std::mem::take(&mut s.log);
                    l.reset_for_reuse();
                    l
                }
                None => opt_mem::MemIdx::new(),
            },
            fwd: opts.fwd,
            keep_snaps: false,
            hdrlib: opts.hdrlib,
            uvsep: opts.uvsep & 1 != 0,
            sep_done: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.sep_done)),
            selfst: opts.selfst != 0,
            fwdnil: opts.fwdnil != 0,
            tbardedupe: opts.tbardedupe & 1 != 0,
            tbarhoist: opts.tbardedupe & 2 != 0,
            arefhoist: opts.arefhoist != 0,
            tbar_seen: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.tbar_seen)),
            hoisted_tbars: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.hoisted_tbars)),
            body: false,
            sub: {
                let mut v = pooled
                    .as_mut()
                    .map_or_else(Vec::new, |s| std::mem::take(&mut s.sub));
                v.resize(rec.ir.ins.len(), NOREF);
                v
            },
            pre_sub: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.pre_sub)),
            kmap_d: {
                let mut v = pooled
                    .as_mut()
                    .map_or_else(Vec::new, |s| std::mem::take(&mut s.kmap_d));
                v.resize(rec.ir.k.len() + 1, NOREF);
                v
            },
            state_vec: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.state_vec)),
            dmemo: Default::default(),
            snap_memo_d: {
                let mut v = pooled
                    .as_mut()
                    .map_or_else(Vec::new, |s| std::mem::take(&mut s.snap_memo_d));
                v.resize(rec.ir.snaps.len(), u32::MAX);
                v
            },
            frame_off: {
                let mut v = pooled
                    .as_mut()
                    .map_or_else(Vec::new, |s| std::mem::take(&mut s.frame_off));
                v.reserve(rec.ir.snaps.len() + 1);
                let mut at = 0u32;
                v.push(0);
                for s in &rec.ir.snaps {
                    at += u32::from(s.nframes);
                    v.push(at);
                }
                v
            },
            ebuf: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.ebuf)),
            snap_kept: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.snap_kept)),
            seen: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.seen)),
            stamp: 0,
            snap_step: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.snap_step)),
            entry_snap_out: None,
            body_snaps: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.body_snaps)),
            s_h: None,
            s_h_charged: None,
            loop_state: pooled
                .as_mut()
                .map_or_else(BTreeMap::new, |s| std::mem::take(&mut s.loop_state)),
            creator: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.creator)),
            bounds: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.bounds)),
            loop_ref: NOREF,
            stats: Stats::default(),
            aidx: opts.aidx != 0 || opts.ivreduce2 != 0,
            aidx2: if opts.aidx == 0 && opts.ivreduce2 != 0 {
                i64::from(opts.ivreduce2) - 1
            } else {
                -1
            },
            aidx_used: false,
            aidx_uses: pooled
                .as_mut()
                .map_or_else(HashMap::default, |s| std::mem::take(&mut s.aidx_uses)),
            bhoist: opts.bhoist != 0,
            hoisted_ult: pooled
                .as_mut()
                .map_or_else(HashMap::default, |s| std::mem::take(&mut s.hoisted_ult)),
            hoisted_ge: pooled
                .as_mut()
                .map_or_else(HashSet::default, |s| std::mem::take(&mut s.hoisted_ge)),
            aidx_memo: pooled
                .as_mut()
                .map_or_else(HashMap::default, |s| std::mem::take(&mut s.aidx_memo)),
            nidx: opts.nidx != 0,
            nidx_plan: pooled
                .as_mut()
                .map_or_else(BTreeMap::new, |s| std::mem::take(&mut s.nidx_plan)),
            nidx_used: pooled
                .as_mut()
                .map_or_else(HashSet::default, |s| std::mem::take(&mut s.nidx_used)),
            ivreduce: opts.ivreduce != 0,
            nidx_back: pooled
                .as_mut()
                .map_or_else(HashMap::default, |s| std::mem::take(&mut s.nidx_back)),
            ctl_pair: pooled
                .as_mut()
                .map_or_else(HashMap::default, |s| std::mem::take(&mut s.ctl_pair)),
            ctl_eq: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.ctl_eq)),
            // (MUTANT `hdrbar_never`: the knob is inert)
            hdrbar: opts.hdrbar != 0 && !mutants::active("hdrbar_never"),
            hdr_cut: 0,
            tab_cut: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.tab_cut)),
            flags_cut: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.flags_cut)),
            src_mut_tab: rec.ir.ins.iter().any(|i| {
                matches!(i.op, TOp::Astore | TOp::Hstore | TOp::Newref | TOp::Tset)
                    || (i.op != TOp::Tnew
                        && !(i.op == TOp::Tlen && i.aux == 0)
                        && !opt_mem::header_safe_ins(i, opts.hdrlib))
            }),
            src_mut_mt: rec.ir.ins.iter().any(|i| {
                matches!(i.op, TOp::Hstore | TOp::Newref | TOp::Tset)
                    || (i.op == TOp::Lib && i.aux & 0xFF == lib::SETMT)
                    || (i.op != TOp::Tnew
                        && !(i.op == TOp::Tlen && i.aux == 0)
                        && !opt_mem::header_safe_ins(i, opts.hdrlib))
            }),
            mut_tab_cut: 0,
            mut_mt_cut: 0,
            strto_hload: pooled
                .as_mut()
                .map_or_else(HashMap::default, |s| std::mem::take(&mut s.strto_hload)),
            fresh: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.fresh)),
            hdrbar_all: opts.hdrbar & 3 >= 2,
            adopt: false,
            snap_order: pooled
                .as_mut()
                .map_or_else(Vec::new, |s| std::mem::take(&mut s.snap_order)),
            peeling: false,
            aref_loaded: if opts.aidx != 0 || opts.nidx != 0 || opts.ivreduce2 != 0 {
                let mut v = pooled
                    .as_mut()
                    .map_or_else(Vec::new, |s| std::mem::take(&mut s.aref_loaded));
                v.resize(rec.ir.ins.len(), false);
                for i in &rec.ir.ins {
                    // (an `ALOAD`/`ASTORE` of nil / false / true reads/writes no payload: nothing to address by the complemented index)
                    let payload_user = (i.op == TOp::Aload
                        && !matches!(i.t, Ty::Nil | Ty::False | Ty::True))
                        || (i.op == TOp::Astore
                            && !matches!(rec.ir.ty_of(i.b), Ty::Nil | Ty::False | Ty::True));
                    if payload_user && TraceIr::is_ins(i.a) {
                        v[usize::from(i.a - REF_BIAS)] = true;
                    }
                }
                v
            } else {
                pooled
                    .as_mut()
                    .map_or_else(Vec::new, |s| std::mem::take(&mut s.aref_loaded))
            },
        };
        if has_bar {
            em.bhoist = false;
            em.nidx = false;
        }
        // Section 117: `hdrbar` logs the accesses through a `NEWREF` as `(table, key)` cells (`locate_ex`), which the index of section 113C
        // does not key: the log walks, as the `MemLog` of section 111A.4 did
        if em.hdrbar {
            em.log.set_linear();
        }
        em
    }

    /// Section 111A.4 (`hdrbar`): may the `FLOAD` `r` found by CSE stand for a load of table `t`, field `field` emitted now (no barrier since `r`)?
    fn hdr_valid(&self, t: Ref, field: Ref, r: Ref) -> bool {
        r >= self.hdr_cut
            && self.tab_cut.iter().all(|&(x, pos)| x != t || r >= pos)
            && (!cfg!(rustynail_lua54)
                || field != Field::Flags as Ref
                || self.flags_cut.iter().all(|&(x, pos)| x != t || r >= pos))
    }

    /// Section 111A.4 (`hdrbar`): the instruction `i` (source form) is not header-safe: what it invalidates, at the position it is emitted at.
    /// `TNEW` allocates without a collector step and changes no existing table: nothing. A `NEWREF` into, or the `setmetatable` of, a table this
    /// trace allocated and has not passed on changes that table only: its header loads are cut. Everything else (an insertion into any other
    /// table, `TSET`, `TLEN`, the string makers, the other `LIB` kinds, `TNEXT`) is a barrier for every header fact, the bounds facts and the
    /// memory log.
    fn barrier(&mut self, i: &Ins) {
        self.stats.barriers += 1;
        let pos = REF_BIAS + self.b.ir.ins.len() as Ref;
        match i.op {
            TOp::Tnew => {}
            // Section 124B.3: a table's `#` changes only `BITRAS` in `Table::flags` on Lua 5.4 (and no header field on Lua 5.5).
            TOp::Tlen if i.aux == 0 => {
                if cfg!(rustynail_lua54) {
                    let t = self.operand(i.a);
                    match self.flags_cut.iter_mut().find(|e| e.0 == t) {
                        Some(e) => e.1 = pos,
                        None => self.flags_cut.push((t, pos)),
                    }
                }
            }
            TOp::Newref | TOp::Lib
                if (i.op == TOp::Newref || i.aux & 0xFF == lib::SETMT) && {
                    let t = self.operand(i.a);
                    // (MUTANT `hdrbar_fresh_any`: every table counts as allocated here and not passed on)
                    self.fresh.contains(&t) || mutants::active("hdrbar_fresh_any")
                } =>
            {
                let t = self.operand(i.a);
                // (MUTANT `hdrbar_tab_no_cut`: the header loads of the table survive the insertion)
                if !mutants::active("hdrbar_tab_no_cut") {
                    match self.tab_cut.iter_mut().find(|e| e.0 == t) {
                        Some(e) => e.1 = pos,
                        None => self.tab_cut.push((t, pos)),
                    }
                }
            }
            _ => {
                // (MUTANT `hdrbar_no_cut`: the barrier forgets nothing)
                if !mutants::active("hdrbar_no_cut") {
                    self.hdr_cut = pos;
                    self.tab_cut.clear();
                    self.flags_cut.clear();
                    self.log.clear();
                    self.bounds.clear();
                }
            }
        }
    }

    /// Section 111A.4 (`hdrbar`): a `TNEW` of [`Em::fresh`] used by `i` in any other way than as the table of a header load, an insertion, a
    /// barrier, its allocation guard or its own `setmetatable` has been passed on: it is no longer known to be unaliased.
    fn note_escapes(&mut self, i: &Ins) {
        if self.fresh.is_empty() {
            return;
        }
        let (ra, rb) = i.op.ref_operands();
        let a = if ra { self.operand(i.a) } else { NOREF };
        let bb = if rb { self.operand(i.b) } else { NOREF };
        let c = match i.third() {
            Some(r) => self.operand(r),
            None => NOREF,
        };
        let own = matches!(
            i.op,
            TOp::Fload | TOp::Newref | TOp::Tbar | TOp::Ne | TOp::Eq
        ) || (i.op == TOp::Lib && i.aux & 0xFF == lib::SETMT);
        self.fresh.retain(|&f| {
            let used = a == f || bb == f || c == f;
            let ok = a == f && own && bb != f && c != f;
            !used || ok
        });
    }

    /// BUNDLE-L A: the `aux` of an `AREF` at the (output) index `u`: the complemented index as an IR value. `u = k + c` (or `k - c`) gives `NEG k`
    /// with the displacement `-c - 1` (`~(k + c) == -k + (-c - 1)`, wrapping), so the loads of one `k` with different `c` share one `NEG`; any other
    /// index gives `BNOT u`. 0 when the index is a constant (the assembler addresses a constant index directly).
    fn aidx_aux(&mut self, u: Ref, n_src: usize) -> Result<u32, Gave> {
        if !TraceIr::is_ins(u) {
            return Ok(0);
        }
        let ui = *self.b.ir.at(u);
        let split = match ui.op {
            // (a body copy may split only an index made in the body: a pre-roll ref used by the body is renamed to its PHI as a whole, its operands are the
            // pre-roll iteration's values, not the previous iteration's)
            TOp::Add | TOp::Sub
                if ui.t == Ty::Int
                    && TraceIr::is_ins(ui.a)
                    && (!self.body || u > self.loop_ref) =>
            {
                self.b.ir.as_int(ui.b).and_then(|c| {
                    let d = if ui.op == TOp::Add {
                        c.wrapping_neg().wrapping_sub(1)
                    } else {
                        c.wrapping_sub(1)
                    };
                    i16::try_from(d).ok().map(|d| (ui.a, d))
                })
            }
            _ => None,
        };
        if mutants::active("aidx_body_reuse") && self.body {
            if let Some(&x) = self.aidx_memo.get(&n_src) {
                return Ok(x);
            }
        }
        let (op, x, d) = match split {
            Some((k, d)) => (TOp::Neg, k, d),
            _ => (TOp::Bnot, u, 0),
        };
        // Section 154G stage 2: a body copy never merges with the pre-roll's complement of the same operand: the operand is a pre-roll ref that becomes a PHI
        // when it is loop variant (`child` of a heap sift), and the complement has no creator for the PHI pass to find a body counterpart (heapsort /
        // `nest_frame` under `-fold`: the first iteration's complement served every iteration). Complements of one operand within the body still share.
        let n = if self.body && !mutants::active("aidx2_pre_cse") {
            let probe = Ins {
                op,
                t: Ty::Int,
                flags: 0,
                a: x,
                b: NOREF,
                prev: NOREF,
                aux: 0,
            };
            match self.b.find_from(&probe, self.loop_ref) {
                Some(r) => r,
                None => self.b.emit_raw(probe)?,
            }
        } else {
            self.b.emit_flags(op, Ty::Int, 0, x, NOREF, 0)?
        };
        if !TraceIr::is_ins(n) {
            return Ok(0);
        }
        let x = aref_aux(n, d);
        if self.body {
            self.aidx_used = true;
            *self.aidx_uses.entry(n).or_insert(0) += 1;
        }
        if mutants::active("aidx_body_reuse") {
            // MUTANT: the complemented index of the first copy (the pre-roll's) serves every later copy of the same source index
            if !self.body {
                self.aidx_memo.insert(n_src, x);
            }
        }
        Ok(x)
    }

    /// N1b (`nidx`): after the pre-roll copy, finds the induction values of the loop (a slot whose loop-carried value `e` is `ADD x, #s` of the entry `SLOAD`
    /// `x` of a slot that carries `e` itself) and emits `NEG e` for each at the end of the pre-roll: the value the negated index starts from in the body's first
    /// iteration. The body's accesses use it (through a PHI that the back-edge updates with `ADD #-s`) when they are indexed by `e + c`.
    fn plan_nidx(&mut self) -> Result<(), Gave> {
        // (a loop with a helper call: the extra carried value costs a spill and a reload per iteration, `lib/byte` +10 % cycles)
        if super::ra::has_call(self.src) {
            return Ok(());
        }
        let mut cands: Vec<Ref> = self.loop_state.values().map(|&(e, _)| e).collect();
        cands.sort_unstable();
        cands.dedup();
        for e in cands {
            if !TraceIr::is_ins(e) || e >= REF_BIAS + self.b.ir.ins.len() as Ref {
                continue;
            }
            let f = *self.b.ir.at(e);
            if f.op != TOp::Add || f.t != Ty::Int || !TraceIr::is_ins(f.a) {
                continue;
            }
            let Some(s) = self.b.ir.as_int(f.b) else {
                continue;
            };
            if s == 0 || s.unsigned_abs() > 1 << 20 {
                continue;
            }
            let x = *self.b.ir.at(f.a);
            if x.op != TOp::Sload || x.t != Ty::Int {
                continue;
            }
            if !self.loop_state.get(&x.a).is_some_and(|&(e2, _)| e2 == e) {
                continue;
            }
            // (appended without the CSE chain: a `-e` of the program, in the body, is the NEXT iteration's value, never this pre-roll one)
            if self.b.ir.ins.len() + 8 >= MAX_INS {
                return up("too long");
            }
            let ne = self.b.ir.emit(Ins {
                op: if mutants::active("nidx_entry_off1") {
                    TOp::Bnot
                } else {
                    TOp::Neg
                },
                t: Ty::Int,
                flags: 0,
                a: e,
                b: NOREF,
                prev: NOREF,
                aux: 0,
            });
            self.nidx_plan.insert(e, (ne, s));
        }
        Ok(())
    }

    /// N1b: the `aux` of an `AREF` (in the body) at the output index `u` when `u` is `e` or `e + c` of a planned induction value `e`: the carried negated
    /// index `ne` (`~(e + c) == ne - c - 1`, wrapping) with the displacement `-c - 1`.
    fn nidx_aux(&mut self, u: Ref) -> Option<u32> {
        if !self.nidx || !self.body || !TraceIr::is_ins(u) || self.nidx_plan.is_empty() {
            return None;
        }
        let (e, c) = if self.nidx_plan.contains_key(&u) {
            (u, 0i64)
        } else {
            let ui = *self.b.ir.at(u);
            if ui.op != TOp::Add || ui.t != Ty::Int || u <= self.loop_ref {
                return None;
            }
            (ui.a, self.b.ir.as_int(ui.b)?)
        };
        let &(ne, _) = self.nidx_plan.get(&e)?;
        let d = if mutants::active("nidx_disp_off1") {
            c.wrapping_neg()
        } else {
            c.wrapping_neg().wrapping_sub(1)
        };
        let d = i16::try_from(d).ok()?;
        self.nidx_used.insert(e);
        Some(aref_aux(ne, d))
    }

    /// N1b: at the end of the body copy, the update of every carried negated index an access used: `ne' = ne - s`. The planned induction value must really be
    /// updated by `e + s` in the body (the check that makes `ne == -e` an invariant of the loop); anything else gives the loop up to the plain layout of the
    /// accesses (`Gave::Up("nidx ...")`, retried without `nidx`).
    fn emit_nidx_updates(&mut self) -> Result<(), Gave> {
        let used: Vec<Ref> = self
            .nidx_plan
            .keys()
            .copied()
            .filter(|e| self.nidx_used.contains(e))
            .collect();
        for e in used {
            let (ne, s) = self.nidx_plan[&e];
            let Some(n) = self.creator_of(e) else {
                return up("nidx: no creator");
            };
            let back = self.sub[n];
            let ok = TraceIr::is_ins(back) && {
                let bi = self.b.ir.at(back);
                bi.op == TOp::Add && bi.a == e && self.b.ir.as_int(bi.b) == Some(s)
            };
            if !ok {
                return up("nidx: the induction value is not updated by `+ step`");
            }
            let step = if mutants::active("nidx_step_sign") {
                s
            } else {
                s.wrapping_neg()
            };
            let k = self.b.ir.kint(step);
            if self.b.ir.ins.len() + 8 >= MAX_INS {
                return up("too long");
            }
            let r = self.b.ir.emit(Ins {
                op: TOp::Add,
                t: Ty::Int,
                flags: 0,
                a: ne,
                b: k,
                prev: NOREF,
                aux: 0,
            });
            self.nidx_back.insert(ne, r);
        }
        Ok(())
    }

    /// Section 154G (`ivreduce`): after the body copy and the carried negated indexes' updates, a body snapshot entry that names a planned induction value
    /// `e` (the loop variable: the PHI of the body, `ne == -e` at every point of the body before the back-edge update) names `ne` instead, flagged
    /// `SNAP_NEG`: the exit restores `0 - ne`. The PHI of `e` and its `ADD e, #s` disappear when nothing else of the body reads them.
    fn reduce_iv_snaps(&mut self) {
        if !self.ivreduce || self.nidx_back.is_empty() {
            return;
        }
        let maps: Vec<(u32, u16)> = self
            .body_snaps
            .iter()
            .map(|&s| self.b.ir.snaps[s as usize].map)
            .collect();
        for (st, n) in maps {
            for k in st as usize..st as usize + usize::from(n) {
                let e = self.b.ir.snapmap[k];
                if e.flags != 0 || e.slot >= SNAP_PSEUDO || !TraceIr::is_ins(e.r) {
                    continue;
                }
                let Some(&(ne, _)) = self.nidx_plan.get(&e.r) else {
                    continue;
                };
                if !self.nidx_back.contains_key(&ne) {
                    continue;
                }
                self.b.ir.snapmap[k].r = ne;
                self.b.ir.snapmap[k].flags = if mutants::active("ivr_flag_dropped") {
                    0
                } else {
                    SNAP_NEG
                };
                self.stats.ivr = true;
            }
        }
    }

    /// Section 154G (`ivreduce`): flags ([`F_NOIDX`]) the `AREF`s of the body whose index operand nothing reads: an address with a carried negated index
    /// (third operand) whose users are all `ALOAD`s of a float array (`ALOAD_FARR`, typed `num`, checked): the assembler's float-array load addresses the
    /// payload through the negated index and rebuilds the index in its cold path from it. Their index operand `b` (the `ADD j, #c` and the PHI of `j`) is then
    /// not a use: the relayout leaves it out (and `j` has no register).
    fn mark_noidx(&mut self) {
        if !self.ivreduce || self.nidx_back.is_empty() || self.loop_ref == NOREF {
            return;
        }
        let ir = &mut self.b.ir;
        let l = usize::from(self.loop_ref - REF_BIAS);
        let n = ir.ins.len();
        let mut ok = vec![false; n];
        let mut any = false;
        for x in l + 1..n {
            let i = ir.ins[x];
            if i.op == TOp::Aref && i.third().is_some_and(TraceIr::is_ins) {
                ok[x] = true;
                any = true;
            }
        }
        if !any {
            return;
        }
        let mut users = vec![0u32; n];
        for (y, i) in ir.ins.iter().enumerate() {
            let (ra, rb) = i.op.ref_operands();
            let farr_load = i.op == TOp::Aload
                && i.t == Ty::Num
                && aux_bits(i.aux) & 1 != 0
                && aux_bits(i.aux) & ALOAD_FARR != 0;
            let mut chk = |r: Ref, is_a: bool| {
                if TraceIr::is_ins(r) && usize::from(r - REF_BIAS) < n {
                    let x = usize::from(r - REF_BIAS);
                    if ok[x] && !(is_a && farr_load && y > l) {
                        ok[x] = false;
                    }
                    users[x] += 1;
                }
            };
            if ra {
                chk(i.a, true);
            }
            if rb {
                chk(i.b, false);
            }
            if let Some(t) = i.third() {
                chk(t, false);
            }
        }
        for e in &ir.snapmap {
            if TraceIr::is_ins(e.r) && usize::from(e.r - REF_BIAS) < n {
                ok[usize::from(e.r - REF_BIAS)] = false;
            }
        }
        for x in l + 1..n {
            if ok[x] && users[x] > 0 {
                ir.ins[x].flags |= F_NOIDX;
            }
        }
    }

    /// BUNDLE-L B (`bhoist`): after the pre-roll copy of a counted `for` loop, emits the guards that make the body's bounds checks of the
    /// induction index redundant, and remembers which `src` checks they cover (`hoisted_ult`).
    ///
    /// A loop qualifies when the iteration has the guard `NE count, 0` of slot `cs` (the loop continues) and the pre-roll left `count - 1` as the
    /// final value of `cs`, and a bounds guard `ULT k + c, bound` of a slot `s` whose final value is `k + 1`. Body iteration `i` (0-based) then
    /// reads index `k0 + i + c` and runs only if `i <= count0` (`count0` = the final value of `cs`; the guard of iteration `j` saw
    /// `count0 - j != 0` for every `j < i`), so `count0 ULT bound` (no wrap: `bound < 2^32`), `k0 + c ULT bound` and
    /// `k0 + count0 + c ULT bound` cover every index of every body iteration. The bound must be the same SSA value in the body (checked at the copy).
    /// The three guards exit on a snapshot of the state at the loop top (the `S_H` shape, not renamed to the PHIs).
    fn plan_bhoist(&mut self) -> Result<(), Gave> {
        let src = self.src;
        // the loop-continue guard
        let mut cnt0: Option<Ref> = None;
        for i in src.ins.iter() {
            if i.op != TOp::Ne
                || i.flags & F_GUARD == 0
                || src.as_int(i.b) != Some(0)
                || !TraceIr::is_ins(i.a)
            {
                continue;
            }
            let sl = src.ins[usize::from(i.a - REF_BIAS)];
            if sl.op != TOp::Sload || sl.t != Ty::Int {
                continue;
            }
            let Some(&(r0, _)) = self.loop_state.get(&sl.a) else {
                continue;
            };
            if !TraceIr::is_ins(r0) {
                continue;
            }
            let f = *self.b.ir.at(r0);
            let pre = self.sub[usize::from(i.a - REF_BIAS)];
            if f.op == TOp::Add && f.a == pre && self.b.ir.as_int(f.b) == Some(-1) {
                cnt0 = Some(r0);
                break;
            }
        }
        let Some(cnt0) = cnt0 else { return Ok(()) };
        // the bounds guards
        let mut found: Vec<(usize, Ref, Ref, i64)> = Vec::new();
        for (n, i) in src.ins.iter().enumerate() {
            if i.op != TOp::Ult
                || i.flags & F_GUARD == 0
                || !TraceIr::is_ins(i.a)
                || !TraceIr::is_ins(i.b)
            {
                continue;
            }
            let bd = src.ins[usize::from(i.b - REF_BIAS)];
            if bd.op != TOp::Fload || bd.b != Field::Asize as Ref {
                continue;
            }
            // `a = Sload s` or `Add(Sload s, #c)`
            let ai = src.ins[usize::from(i.a - REF_BIAS)];
            let (sref, c) = match ai.op {
                TOp::Sload => (i.a, 0),
                TOp::Add if ai.t == Ty::Int && TraceIr::is_ins(ai.a) => match src.as_int(ai.b) {
                    Some(c) => (ai.a, c),
                    None => continue,
                },
                _ => continue,
            };
            let sl = src.ins[usize::from(sref - REF_BIAS)];
            if sl.op != TOp::Sload || sl.t != Ty::Int {
                continue;
            }
            let Some(&(k0, _)) = self.loop_state.get(&sl.a) else {
                continue;
            };
            if !TraceIr::is_ins(k0) {
                continue;
            }
            let f = *self.b.ir.at(k0);
            if f.op == TOp::Add
                && f.a == self.sub[usize::from(sref - REF_BIAS)]
                && (self.b.ir.as_int(f.b) == Some(1)
                    || (mutants::active("bhoist_step_any")
                        && self.b.ir.as_int(f.b).is_some_and(|x| x > 1)))
                && i16::try_from(c).is_ok()
            {
                found.push((n, i.b, k0, c));
            }
        }
        // (One covered check is enough on both versions. 5.4 once asked for two: loops that leave the trace after one or two iterations
        // (`lib/type_call`, `lib/tsort_int`) cost 2-3 % more instructions with the pre-roll guards. But a check left in the body keeps the
        // float reduction loops out of the vectorised pre-loop, which cost 2-2.5x.)
        if !found.is_empty() {
            // one snapshot at the loop top for all the guards of this loop
            let sn = Snap {
                pc: self.src.head.1,
                frame: 0,
                nframes: 0,
                refund: 0,
                land: Land::Pre,
                ..Snap::default()
            };
            let ents = self.state_entries();
            let hs = self.new_snap(sn, &ents, &[], 0)?;
            let aux = guard_aux(hs, 0);
            let mut done_cnt: Vec<Ref> = Vec::new();
            let mut done_ult: Vec<(Ref, Ref, i64)> = Vec::new();
            for &(n, bsrc, k0, c) in &found {
                let bound = self.sub[usize::from(bsrc - REF_BIAS)];
                if bound == NOREF || !TraceIr::is_ins(bound) {
                    continue;
                }
                if !done_cnt.contains(&bound) {
                    done_cnt.push(bound);
                    if !mutants::active("bhoist_no_count_guard") {
                        self.b
                            .emit_flags(TOp::Ult, Ty::I64, F_GUARD, cnt0, bound, aux)?;
                    }
                }
                if !done_ult.contains(&(bound, k0, c)) {
                    done_ult.push((bound, k0, c));
                    let kc = self.b.ir.kint(c);
                    let first = self.b.emit_flags(TOp::Add, Ty::Int, 0, k0, kc, 0)?;
                    if !mutants::active("bhoist_no_first_guard") {
                        self.b
                            .emit_flags(TOp::Ult, Ty::I64, F_GUARD, first, bound, aux)?;
                    }
                    let sum = self.b.emit_flags(TOp::Add, Ty::Int, 0, k0, cnt0, 0)?;
                    let c2 = if mutants::active("bhoist_last_c_off") {
                        c - 1
                    } else {
                        c
                    };
                    let kc2 = self.b.ir.kint(c2);
                    let last = self.b.emit_flags(TOp::Add, Ty::Int, 0, sum, kc2, 0)?;
                    if !mutants::active("bhoist_no_last_guard") {
                        self.b
                            .emit_flags(TOp::Ult, Ty::I64, F_GUARD, last, bound, aux)?;
                    }
                }
                self.hoisted_ult.insert(n, (bsrc, k0, c));
            }
        }
        // Also hoist redundant `GE iv #0` guards on `+1` counted `FORLOOP` IVs:
        // `cnt0 >= 0`, `k0 >= 0`, and signed `k0 + cnt0 >= 0` prove `0 <= k0 + t <= i64::MAX` for all `0 <= t <= cnt0`.
        let mut ge_found: Vec<(usize, Ref)> = Vec::new();
        for (n, i) in src.ins.iter().enumerate() {
            if i.op != TOp::Ge
                || i.flags & F_GUARD == 0
                || src.as_int(i.b) != Some(0)
                || !TraceIr::is_ins(i.a)
            {
                continue;
            }
            let sl = src.ins[usize::from(i.a - REF_BIAS)];
            if sl.op != TOp::Sload || sl.t != Ty::Int {
                continue;
            }
            let Some(&(k0, _)) = self.loop_state.get(&sl.a) else {
                continue;
            };
            if !TraceIr::is_ins(k0) {
                continue;
            }
            let f = *self.b.ir.at(k0);
            if f.op == TOp::Add
                && f.a == self.sub[usize::from(i.a - REF_BIAS)]
                && self.b.ir.as_int(f.b) == Some(1)
            {
                ge_found.push((n, k0));
            }
        }
        if !ge_found.is_empty() {
            let sn = Snap {
                pc: self.src.head.1,
                frame: 0,
                nframes: 0,
                refund: 0,
                land: Land::Pre,
                ..Snap::default()
            };
            let ents = self.state_entries();
            let hs = self.new_snap(sn, &ents, &[], 0)?;
            let aux = guard_aux(hs, 0);
            let z = self.b.ir.kint(0);
            self.b.emit_flags(TOp::Ge, Ty::I64, F_GUARD, cnt0, z, aux)?;
            let mut done_ge: Vec<Ref> = Vec::new();
            for &(n, k0) in &ge_found {
                if !done_ge.contains(&k0) {
                    done_ge.push(k0);
                    self.b.emit_flags(TOp::Ge, Ty::I64, F_GUARD, k0, z, aux)?;
                    let end = self.b.emit_flags(TOp::Add, Ty::Int, 0, k0, cnt0, 0)?;
                    self.b.emit_flags(TOp::Ge, Ty::I64, F_GUARD, end, z, aux)?;
                }
                self.hoisted_ge.insert(n);
            }
        }
        Ok(())
    }

    /// True when a pre-roll ref `r` is provably loop-invariant (`bval(r) == r`), so a guard on `r`
    /// emitted in the pre-roll covers every body iteration.
    fn is_pre_invariant(&self, r: Ref) -> bool {
        self.is_pre_invariant_d(r, 6)
    }

    fn is_pre_invariant_d(&self, r: Ref, depth: u8) -> bool {
        if !TraceIr::is_ins(r) {
            return true;
        }
        if depth == 0 {
            return false;
        }
        let ins = *self.b.ir.at(r);
        match ins.op {
            TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr => true,
            TOp::Sload => self.loop_state.get(&ins.a).is_none_or(|&(v, _)| v == r),
            TOp::Add
            | TOp::Sub
            | TOp::Mul
            | TOp::Band
            | TOp::Bor
            | TOp::Bxor
            | TOp::Shl
            | TOp::Shr => {
                self.is_pre_invariant_d(ins.a, depth - 1)
                    && self.is_pre_invariant_d(ins.b, depth - 1)
            }
            TOp::Neg | TOp::Bnot => self.is_pre_invariant_d(ins.a, depth - 1),
            TOp::Fload | TOp::Hrefk | TOp::Aref | TOp::Uref if self.stats.barriers == 0 => {
                self.is_pre_invariant_d(ins.a, depth - 1)
                    && self.is_pre_invariant_d(ins.b, depth - 1)
            }
            TOp::Aload | TOp::Hload | TOp::Uload if self.stats.barriers == 0 => {
                if !self.is_pre_invariant_d(ins.a, depth - 1) {
                    return false;
                }
                let Some(loc) = opt_mem::locate_ex(&self.b.ir, &ins, self.hdrbar) else {
                    return false;
                };
                self.log
                    .ops()
                    .iter()
                    .filter(|o| o.store)
                    .all(|s| opt_mem::alias(&self.b.ir, &loc, s) == opt_mem::Alias::No)
            }
            _ => false,
        }
    }

    /// Hoists `TOp::Ne` table-disjointness guards for loop-invariant `(store_tab, load_tab)` pairs recorded on distinct tables
    /// into the end of the pre-roll (just before `LOOP`), so body array loads CSE against pre-roll loads with zero in-loop guards.
    fn plan_tabsep(&mut self) -> Result<(), Gave> {
        if !self.uvsep || !self.fwd || mutants::active("uvsep_no_guard") {
            return Ok(());
        }
        let mut pairs: Vec<(Ref, Ref)> = Vec::new();
        let ops = self.log.ops();
        for s in ops
            .iter()
            .filter(|o| o.store && matches!(o.class, opt_mem::Class::Array | opt_mem::Class::Hash))
        {
            for l in ops.iter().filter(|o| !o.store && o.class == s.class) {
                let pair = if s.class == opt_mem::Class::Array {
                    if opt_mem::tab_distinct(&self.b.ir, s, l)
                        && self.is_pre_invariant(s.a)
                        && self.is_pre_invariant(l.a)
                        && opt_mem::alias(&self.b.ir, s, l) == opt_mem::Alias::May
                    {
                        Some(if s.a < l.a { (s.a, l.a) } else { (l.a, s.a) })
                    } else {
                        None
                    }
                } else if opt_mem::alias(&self.b.ir, s, l) == opt_mem::Alias::May {
                    opt_mem::hash_tab_distinct(&self.b.ir, s, l)
                        .filter(|&(a, b)| self.is_pre_invariant(a) && self.is_pre_invariant(b))
                } else {
                    None
                };
                if let Some(pair) = pair {
                    if !self.sep_done.contains(&pair) && !pairs.contains(&pair) {
                        pairs.push(pair);
                        if pairs.len() >= 8 {
                            break;
                        }
                    }
                }
            }
            if pairs.len() >= 8 {
                break;
            }
        }
        if pairs.is_empty() {
            return Ok(());
        }
        let sn = Snap {
            pc: self.rec.ir.head.1,
            land: Land::Pre,
            ..Snap::default()
        };
        let ents = self.state_entries();
        let hs = self.new_snap(sn, &ents, &[], 0)?;
        let aux = guard_aux(hs, 0);
        for (a, b) in pairs {
            self.b.emit_flags(TOp::Ne, Ty::I64, F_GUARD, a, b, aux)?;
            self.sep_done.push((a, b));
            self.stats.uvsep_guards += 1;
        }
        Ok(())
    }

    /// BUNDLE-L B: is the body copy of the `src` bounds guard `n` (`ULT a, bb` in the output) covered by the guards of [`Em::plan_bhoist`]? The index must be
    /// `k0 + c` as planned (`k0` the pre-roll's final value of the induction slot, the same ref the body's `SLOAD` stands for) and the bound the very
    /// SSA value of the pre-roll (loop invariant).
    fn bhoist_covers(&self, n: usize, a: Ref, bb: Ref) -> bool {
        let Some(&(bsrc, k0, c)) = self.hoisted_ult.get(&n) else {
            return false;
        };
        if !self.body || !TraceIr::is_ins(bb) {
            return false;
        }
        // MUTANT `bhoist_bound_variant`: the bound need not be the pre-roll's SSA value (a table loaded in the loop is covered by guards on another table)
        if mutants::active("bhoist_bound_variant") {
            return true;
        }
        if bb != self.pre_sub[usize::from(bsrc - REF_BIAS)] || bb >= self.loop_ref {
            return false;
        }
        if c == 0 {
            return a == k0;
        }
        TraceIr::is_ins(a) && {
            let x = self.b.ir.at(a);
            x.op == TOp::Add && x.a == k0 && self.b.ir.as_int(x.b) == Some(c)
        }
    }

    /// A `src` operand as an output ref (constants are re-interned).
    fn operand(&mut self, r: Ref) -> Ref {
        if r == NOREF {
            NOREF
        } else if r < REF_BIAS {
            if self.adopt {
                // (section 135C.1: the constants are the recording's)
                return r;
            }
            let k = self.kmap_d[usize::from(r)];
            if k != NOREF {
                return k;
            }
            let k = self.b.ir.konst(self.src.k[usize::from(r) - 1]);
            // (MUTANT `fwdk_key_shift`: the copy is memoised under the next constant too, which then maps to this one's copy)
            if mutants::active("fwdk_key_shift") && usize::from(r) + 1 < self.kmap_d.len() {
                self.kmap_d[usize::from(r) + 1] = k;
            }
            self.kmap_d[usize::from(r)] = k;
            k
        } else {
            self.sub[usize::from(r - REF_BIAS)]
        }
    }

    fn new_snap(
        &mut self,
        s: Snap,
        entries: &[SnapEntry],
        links: &[FrameLink],
        step: u32,
    ) -> Result<u32, Gave> {
        if self.made_snaps() >= MAX_SNAPS - 2 {
            return up("too many snapshots");
        }
        // F4: the entries the loop state adds (the slots earlier iterations wrote) are pruned like the recorded ones
        let n = match &self.src.prune {
            Some(p) => {
                self.snap_kept.clear();
                self.snap_kept.extend_from_slice(entries);
                let nil = snap::prune_nil().then(|| self.b.ir.konst(KVal::Pri(Ty::Nil)));
                let ir = &self.b.ir;
                let d = snap::live_oracle(self.src.head.0, &s, links, &mut self.dmemo);
                snap::prune_entries(p, &s, &mut self.snap_kept, |r| ir.ty_of(r), nil, d.as_ref());
                if !self.adopt {
                    self.b.ir.snapshot(s, &self.snap_kept)
                } else {
                    let mut s = s;
                    s.map = (self.b.ir.snapmap.len() as u32, self.snap_kept.len() as u16);
                    self.b.ir.snapmap.extend_from_slice(&self.snap_kept);
                    self.b.ir.snaps.push(s);
                    let id = (self.b.ir.snaps.len() - 1) as u32;
                    self.snap_order.push(id);
                    id
                }
            }
            None => self.push_snap(s, entries),
        };
        self.b.ir.frames.extend_from_slice(links);
        self.snap_step.push(step);
        Ok(n)
    }

    /// Section 135C.1: the snapshots the copies made so far (with `adopt`, the adopted ones count from their first use: the snapshot table also
    /// holds the recording's unused ones).
    #[inline]
    fn made_snaps(&self) -> usize {
        if self.adopt {
            self.snap_order.len()
        } else {
            self.b.ir.snaps.len()
        }
    }

    /// [`TraceIr::snapshot`], and with `adopt` the order of the made snapshots (the table may grow past `MAX_SNAPS` with the recording's
    /// unused snapshots in it: the layout drops them).
    #[inline]
    fn push_snap(&mut self, mut s: Snap, entries: &[SnapEntry]) -> u32 {
        if !self.adopt {
            return self.b.ir.snapshot(s, entries);
        }
        let ir = &mut self.b.ir;
        s.map = (ir.snapmap.len() as u32, entries.len() as u16);
        ir.snapmap.extend_from_slice(entries);
        ir.snaps.push(s);
        let n = (ir.snaps.len() - 1) as u32;
        self.snap_order.push(n);
        n
    }

    /// Section 135C.1 (`LOOP4`): the pre-roll takes the recording's constants, snapshots and frame links as they are (an output constant ref is
    /// the recording's, an output snapshot whose values kept their refs is the recording's).
    fn adopt_src(&mut self) {
        let src = self.src;
        self.adopt = true;
        self.b.ir.k.extend_from_slice(&src.k);
        // (the recording's constants are many more than the copies' first few: the flat intern table, not the scan / hash index)
        self.b.ir.kmemo_set(true);
        self.b.ir.snaps.extend_from_slice(&src.snaps);
        self.b.ir.snapmap.extend_from_slice(&src.snapmap);
        self.b.ir.frames.extend_from_slice(&src.frames);
        self.snap_step.extend_from_slice(&self.rec.snap_step);
        self.snap_order.reserve(2 * src.snaps.len() + 4);
    }

    /// Section 135C.1: does every value the recorded snapshot `old` names have its own ref in the pre-roll (the snapshot is its own copy)?
    #[inline]
    fn snap_ident(&self, old: u32) -> bool {
        // (MUTANT `loop4_snap_moved`: every recorded snapshot is its own copy)
        mutants::active("loop4_snap_moved")
            || self.src.snap_entries(old).iter().all(|e| {
                e.r < REF_BIAS
                    || self
                        .sub
                        .get(usize::from(e.r - REF_BIAS))
                        .is_some_and(|&r| r == e.r)
            })
    }

    /// Section 53 (`FWDSNAP`): [`Em::new_snap`] on entries the caller renamed into `buf`, pruned in place (the same
    /// entries in the same order as the filter of `new_snap`).
    fn new_snap_buf(
        &mut self,
        s: Snap,
        buf: &mut Vec<SnapEntry>,
        links: &[FrameLink],
        step: u32,
    ) -> Result<u32, Gave> {
        self.new_snap_buf_ex(s, buf, links, step, true)
    }

    /// [`Em::new_snap_buf`]; `prune` false: the entries are the recorded map's with the values they had (section 113C, `LOOP3`: the
    /// recorder pruned that map, and nothing the pre-roll copy of a forwarded recording does changes a type).
    fn new_snap_buf_ex(
        &mut self,
        s: Snap,
        buf: &mut Vec<SnapEntry>,
        links: &[FrameLink],
        step: u32,
        prune: bool,
    ) -> Result<u32, Gave> {
        if self.made_snaps() >= MAX_SNAPS - 2 {
            return up("too many snapshots");
        }
        if let (Some(p), true) = (&self.src.prune, prune) {
            let nil = snap::prune_nil().then(|| self.b.ir.konst(KVal::Pri(Ty::Nil)));
            let ir = &self.b.ir;
            let d = snap::live_oracle(self.src.head.0, &s, links, &mut self.dmemo);
            snap::prune_entries(p, &s, buf, |r| ir.ty_of(r), nil, d.as_ref());
        }
        let n = self.push_snap(s, buf);
        self.b.ir.frames.extend_from_slice(links);
        self.snap_step.push(step);
        Ok(n)
    }

    /// The output snapshot for the `src` snapshot `old` in the current copy (memoised per copy).
    fn snap_of(&mut self, old: u32) -> Result<u32, Gave> {
        if self.keep_snaps {
            return Ok(old);
        }
        // Section 112 (`LOOP2`)
        let m = self.snap_memo_d[old as usize];
        if m != u32::MAX {
            return Ok(m);
        }
        let s = if self.body {
            self.body_snap2(old)?
        } else if self.adopt && self.snap_ident(old) {
            // (section 135C.1: the recorded snapshot is its own copy)
            if self.made_snaps() >= MAX_SNAPS - 2 {
                return up("too many snapshots");
            }
            self.snap_order.push(old);
            if Some(old) == self.rec.entry_snap {
                self.entry_snap_out = Some(old);
            }
            old
        } else {
            let src = self.src;
            let sn = src.snaps[old as usize];
            let mut buf = std::mem::take(&mut self.ebuf);
            buf.clear();
            for e in src.snap_entries(old) {
                buf.push(SnapEntry {
                    r: self.operand(e.r),
                    ..*e
                });
            }
            let links = &src.frames
                [self.frame_off[old as usize] as usize..self.frame_off[old as usize + 1] as usize];
            // (section 113C: a recording forwarded while recording was pruned by the recorder)
            let prune = !self.rec.ir.rfwd;
            let n =
                self.new_snap_buf_ex(sn, &mut buf, links, self.rec.snap_step[old as usize], prune);
            self.ebuf = buf;
            let n = n?;
            if Some(old) == self.rec.entry_snap {
                self.entry_snap_out = Some(n);
            }
            n
        };
        // (MUTANT `loop2_memo_shift`: the copy is memoised under the next snapshot, which then takes this one's copy)
        let at =
            if mutants::active("loop2_memo_shift") && (old as usize) + 1 < self.snap_memo_d.len() {
                old as usize + 1
            } else {
                old as usize
            };
        self.snap_memo_d[at] = s;
        Ok(s)
    }

    /// The state at `H` at the top of the next iteration: every slot the iteration writes, from its pre-roll value
    /// (which names the PHI after the relayout).
    fn state_entries(&self) -> Vec<SnapEntry> {
        self.loop_state
            .iter()
            .map(|(&slot, &(r, flags))| SnapEntry { slot, r, flags })
            .collect()
    }

    /// `S_H`: `POLL` / `BUDGET` of the loop top (uncharged), or with `charged` the body copy of an entry guard
    /// (the charge `n` of this iteration taken, `refund = n`).
    fn s_h(&mut self, charged: bool) -> Result<u32, Gave> {
        let cached = if charged { self.s_h_charged } else { self.s_h };
        if let Some(s) = cached {
            return Ok(s);
        }
        let sn = Snap {
            pc: self.src.head.1,
            frame: 0,
            nframes: 0,
            refund: if charged { self.rec.n as i32 } else { 0 },
            land: Land::Pre,
            ..Snap::default()
        };
        let ents = self.state_entries();
        let n = self.new_snap(sn, &ents, &[], 0)?;
        self.body_snaps.push(n);
        if charged {
            self.s_h_charged = Some(n);
        } else {
            self.s_h = Some(n);
        }
        Ok(n)
    }

    /// The body copy of snapshot `old`: the slots of the pre-roll map with substituted values, plus every slot the previous iterations wrote
    /// and this one has not written yet (the stack is stale for them, no writeback stores). Section 112 (`LOOP2`): the recorded map renamed,
    /// then the loop state of the slots it does not name, in slot order, written into the reused buffer, pruned in place.
    fn body_snap2(&mut self, old: u32) -> Result<u32, Gave> {
        if Some(old) == self.rec.entry_snap {
            return self.s_h(true);
        }
        let src = self.src;
        let sn = src.snaps[old as usize];
        let mut buf = std::mem::take(&mut self.ebuf);
        buf.clear();
        // the slots of the loop state are stack slots: the stamp table covers them (a slot outside it is in no loop state)
        // (section 113C, `LOOP3`: the loop state as a vector in slot order, made once: it does not change while the body is copied)
        if self.state_vec.len() != self.loop_state.len() {
            self.state_vec = self
                .loop_state
                .iter()
                .map(|(&slot, &(r, flags))| SnapEntry { slot, r, flags })
                .collect();
        }
        let top = self
            .loop_state
            .keys()
            .next_back()
            .map_or(0, |&s| usize::from(s) + 1);
        if self.seen.len() < top {
            self.seen.resize(top, 0);
        }
        self.stamp += 1;
        let stamp = self.stamp;
        for e in src.snap_entries(old) {
            if let Some(x) = self.seen.get_mut(usize::from(e.slot)) {
                *x = stamp;
            }
            buf.push(SnapEntry {
                r: self.operand(e.r),
                ..*e
            });
        }
        // (section 113C, `LOOP3`: the recorded entries were pruned by the recorder, and a body value has the type of the pre-roll value
        // it stands for (a PHI of two types gives the loop up): only the entries the loop state adds are looked at)
        let lazy = self.rec.ir.rfwd;
        if lazy {
            // Section 167Z (`prunenil`): a dead collectable temporary the loop state adds is renamed to nil here too (the recorder's own pruning
            // did not see it: it is the state of the earlier iterations)
            let nil = (snap::prune_nil() && src.prune.is_some())
                .then(|| self.b.ir.konst(KVal::Pri(Ty::Nil)));
            let ir = &self.b.ir;
            let links0 = &src.frames
                [self.frame_off[old as usize] as usize..self.frame_off[old as usize + 1] as usize];
            let d = (src.prune.is_some() && !self.state_vec.is_empty())
                .then(|| snap::live_oracle(src.head.0, &sn, links0, &mut self.dmemo))
                .flatten();
            for e in &self.state_vec {
                // (MUTANT `loop2_seen_stale`: a slot the recorded map names is taken from the loop state as well)
                if (self.seen[usize::from(e.slot)] != stamp || mutants::active("loop2_seen_stale"))
                    && !src
                        .prune
                        .as_ref()
                        .is_some_and(|p| snap::may_drop(p, &sn, e, ir.ty_of(e.r), d.as_ref()))
                {
                    let mut e = *e;
                    if let (Some(n), Some(p)) = (nil, src.prune.as_ref()) {
                        // (MUTANT `prunenil_lazy_skip`: the loop state's dead collectable entries keep their values)
                        if snap::nil_instead(p, &sn, &e, ir.ty_of(e.r), d.as_ref())
                            && !mutants::active("prunenil_lazy_skip")
                            // (a long string stays: with its entry gone the allocation around the fused long-string compare (`streqx`) changes and
                            // `g1_streq +exitstorm=61` loops forever in side traces; the recorder-time pruning does rename them, as before)
                            && ir.ty_of(e.r) != Ty::LngStr
                        {
                            e.r = n;
                            PRUNE_NILS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    buf.push(e);
                }
            }
        } else {
            for e in &self.state_vec {
                if self.seen[usize::from(e.slot)] != stamp || mutants::active("loop2_seen_stale") {
                    buf.push(*e);
                }
            }
        }
        let links = &src.frames
            [self.frame_off[old as usize] as usize..self.frame_off[old as usize + 1] as usize];
        let n = self.new_snap_buf_ex(sn, &mut buf, links, self.rec.snap_step[old as usize], !lazy);
        self.ebuf = buf;
        let n = n?;
        self.body_snaps.push(n);
        Ok(n)
    }

    /// The `src` instruction that created the pre-roll output ref `r`.
    #[inline]
    fn creator_of(&self, r: Ref) -> Option<usize> {
        if r < REF_BIAS {
            return None;
        }
        self.creator
            .get(usize::from(r - REF_BIAS))
            .filter(|&&n| n != u32::MAX)
            .map(|&n| n as usize)
    }

    fn copy_guard_aux(&mut self, i: &Ins) -> Result<u32, Gave> {
        let s = self.snap_of(aux_snap(i.aux))?;
        Ok(guard_aux(s, aux_bits(i.aux)))
    }

    /// In the body, `(pre-roll ADD x c1) + c2` is **not** reassociated to `x + (c1 + c2)`: that would make the body use
    /// `x` (an older value) next to the pre-roll's `x + c1` and double every induction variable's PHIs and moves. The
    /// alias analysis and the bounds-check elimination see through the chain by their own normal form
    /// ([`opt_mem::canon`]), which is all the folding was needed for.
    fn no_reassoc(&mut self, op: TOp, t: Ty, a: Ref, b: Ref) -> Result<Option<Ref>, Gave> {
        if !self.body || self.loop_ref == NOREF || !matches!(op, TOp::Add | TOp::Sub) {
            return Ok(None);
        }
        let (Some(c), true) = (self.b.ir.as_int(b), TraceIr::is_ins(a) && a < self.loop_ref) else {
            return Ok(None);
        };
        if !matches!(self.b.ir.at(a).op, TOp::Add | TOp::Sub) {
            return Ok(None);
        }
        let c = if op == TOp::Sub { c.wrapping_neg() } else { c };
        if c == 0 {
            return Ok(Some(a));
        }
        let k = self.b.ir.kint(c);
        let f = self.b.fold;
        self.b.fold = false;
        let r = self.b.emit_flags(TOp::Add, t, 0, a, k, 0);
        self.b.fold = f;
        Ok(Some(r?))
    }

    fn bounds_key(&self, a: Ref, b: Ref) -> ((Ref, i64), Ref) {
        // the bound (the array size of one table) is part of the key: `t1[i]` does not cover `t2[i]`
        let b = if mutants::active("bounds_key_no_bound") {
            NOREF // MUTANT: dedup against any bound
        } else {
            b
        };
        (opt_mem::canon(&self.b.ir, a), b)
    }

    fn bounds_known(&self, a: Ref, b: Ref) -> bool {
        if !self.b.cse {
            return false;
        }
        let key = self.bounds_key(a, b);
        if self.bounds.contains(&key) {
            return true;
        }
        // Constant index subsumption: if `0 <= k <= kp` and `ULT #kp b` already dominates,
        // then `ULT #k b` is guaranteed to hold.
        if key.0 .0 == NOREF && key.0 .1 >= 0 && !mutants::active("bounds_key_no_bound") {
            let k = key.0 .1;
            return self
                .bounds
                .iter()
                .any(|&((r, kp), kb)| r == NOREF && kb == key.1 && kp >= k);
        }
        false
    }

    fn note_bounds(&mut self, a: Ref, b: Ref) {
        let k = self.bounds_key(a, b);
        self.bounds.push(k);
    }

    /// Emits (or reuses) the output of `src` instruction `n` and records it in `sub`.
    /// Emits the pending `ctl_pair` equality guards.
    fn flush_ctl_eq(&mut self) -> Result<(), Gave> {
        for (a, c, aux) in std::mem::take(&mut self.ctl_eq) {
            if !mutants::active("ctl_alias_no_guard") {
                self.b.emit_flags(TOp::Eq, Ty::I64, F_GUARD, a, c, aux)?;
            }
        }
        Ok(())
    }

    fn copy_one(&mut self, n: usize) -> Result<(), Gave> {
        let i = self.src.ins[n];
        let before = self.b.ir.ins.len();
        if !self.ctl_eq.is_empty()
            && !matches!(
                i.op,
                TOp::Sload
                    | TOp::Poll
                    | TOp::Budget
                    | TOp::Kint
                    | TOp::Knum
                    | TOp::Kpri
                    | TOp::Kptr
            )
        {
            self.flush_ctl_eq()?;
        }
        // TR13.4 (header fields never change on a trace) and the bounds dedup hold only without these ops: give up
        if !opt_mem::header_safe_ins(&i, self.hdrlib) && !mutants::active("hdr_op_no_barrier") {
            // (MUTANT `hdrbar_rolled_any`: level 1 also takes the traces that are not peeled)
            if !self.hdrbar
                || !(self.hdrbar_all || self.peeling || mutants::active("hdrbar_rolled_any"))
            {
                return up(format!("header-mutating op {:?}", i.op));
            }
            self.barrier(&i);
        }
        if self.hdrbar {
            self.note_escapes(&i);
        }
        // Track table/metatable mutation cuts for pure `TLEN(0)` / `STRMETH` / `TOSTR` / `FMT` CSE & hoisting.
        {
            let pos = REF_BIAS + self.b.ir.ins.len() as Ref;
            if matches!(i.op, TOp::Astore | TOp::Hstore | TOp::Newref | TOp::Tset)
                || (i.op != TOp::Tnew
                    && !(i.op == TOp::Tlen && i.aux == 0)
                    && !opt_mem::header_safe_ins(&i, self.hdrlib))
            {
                self.mut_tab_cut = pos;
            }
            if matches!(i.op, TOp::Hstore | TOp::Newref | TOp::Tset)
                || (i.op == TOp::Lib && i.aux & 0xFF == lib::SETMT)
                || (i.op != TOp::Tnew
                    && !(i.op == TOp::Tlen && i.aux == 0)
                    && !opt_mem::header_safe_ins(&i, self.hdrlib))
            {
                self.mut_mt_cut = pos;
            }
        }
        // Section 151B.1 (`tbardedupe`): the region of the repeated-barrier facts ends at a collector-step point (MUTANT `tbardedupe_across_poll`:
        // a `POLL` / `BUDGET` does not end it)
        if self.tbardedupe
            && !self.tbar_seen.is_empty()
            && (!farr_safe(&i) && i.op != TOp::Atouch
                || (matches!(i.op, TOp::Poll | TOp::Budget | TOp::Loop | TOp::Phi)
                    && !mutants::active("tbardedupe_across_poll")))
        {
            self.tbar_seen.clear();
        }
        let r: Ref = match i.op {
            TOp::Poll | TOp::Budget => {
                if self.body {
                    return Ok(()); // the loop-top pair is emitted by `emit_body_prefix`
                }
                let aux = self.copy_guard_aux(&i)?;
                self.b.emit_raw(Ins {
                    aux,
                    prev: NOREF,
                    ..i
                })?
            }
            TOp::Sload => {
                if self.body {
                    // the live-in value of the next iteration
                    let slot = i.a;
                    if aux_bits(i.aux) & SLOAD_ANYNUM != 0 {
                        if self.loop_state.contains_key(&slot) {
                            return up("anynum-written");
                        }
                        self.sub[n] = self.pre_sub[n];
                        return Ok(());
                    }
                    let pre = self.pre_sub[n];
                    let stale = mutants::active("peel_subst_stale");
                    let r = match self.loop_state.get(&slot) {
                        Some(&(e, _)) if !stale => e,
                        _ => pre,
                    };
                    self.sub[n] = r;
                    return Ok(());
                }
                let aux = if i.flags & F_GUARD != 0 {
                    self.copy_guard_aux(&i)?
                } else {
                    i.aux
                };
                self.b.emit_raw(Ins {
                    aux,
                    prev: NOREF,
                    ..i
                })?
            }
            TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr => {
                if self.body {
                    self.sub[n] = self.pre_sub[n];
                    return Ok(());
                }
                let a = self.operand(i.a);
                self.b.emit_raw(Ins {
                    a,
                    prev: NOREF,
                    ..i
                })?
            }
            TOp::Fload => {
                let a = self.operand(i.a);
                let ins = Ins {
                    a,
                    prev: NOREF,
                    ..i
                };
                match self
                    .fwd
                    .then(|| self.b.find(&ins))
                    .flatten()
                    .filter(|&r| !self.hdrbar || self.hdr_valid(a, i.b, r))
                {
                    Some(r) => r,
                    None => self.b.emit_raw(ins)?,
                }
            }
            TOp::Retf => {
                let a = self.operand(i.a);
                let aux = self.copy_guard_aux(&i)?;
                self.b.emit_retf(a, i.b, aux)?
            }
            TOp::Aload | TOp::Uload | TOp::Hload => {
                let a = self.operand(i.a);
                let probe = Ins {
                    a,
                    prev: NOREF,
                    ..i
                };
                let mut hit = None;
                let mut sep: Vec<(Ref, Ref)> = Vec::new();
                // `STRTO` / `TONUM_BASE` writes its parsed value into shared scratch `exit_area`; reuse the already-materialized SSA `HLOAD`.
                let is_strto_hload = i.op == TOp::Hload && TraceIr::is_ins(a) && {
                    let ai = self.b.ir.at(a);
                    ai.op == TOp::Strto || (ai.op == TOp::Lib && ai.aux & 0xFF == lib::TONUM_BASE)
                };
                if is_strto_hload {
                    if let Some(&h) = self.strto_hload.get(&a) {
                        let hi = self.b.ir.at(h);
                        if hi.t == i.t && aux_bits(hi.aux) == aux_bits(i.aux) {
                            self.stats.load_cse += 1;
                            hit = Some(h);
                        }
                    }
                } else if self.fwd {
                    if let Some(key) = opt_mem::locate_ex(&self.b.ir, &probe, self.hdrbar) {
                        // P2 bundle 2 (`uvsep`) + table disambiguation: a typed (snapshot-carrying) upvalue, array, or hash load may move over stores to
                        // distinct recorded `UpVal`s / `Table`s under run-time `NE` guards (hoisted into the pre-roll when loop-invariant).
                        let found = if self.uvsep
                            && matches!(i.op, TOp::Uload | TOp::Aload | TOp::Hload)
                            && i.flags & F_GUARD != 0
                        {
                            self.log.find_sep(&self.b.ir, &key, &mut sep)
                        } else {
                            self.log.find(&self.b.ir, &key)
                        };
                        // section 108.1: a widened load takes a dynamic number or a float, a typed load never a dynamic number, a kind load nothing
                        let bits = if i.op == TOp::Hload {
                            aux_bits(i.aux)
                        } else {
                            0
                        };
                        let dynv = |ir: &TraceIr, v: Ref| {
                            TraceIr::is_ins(v) && ir.at(v).flags & F_DYN != 0
                        };
                        match found {
                            Some(Found::Store(v))
                                if bits & HLOAD_KIND != 0
                                    || (bits & HLOAD_WIDEN == 0 && dynv(&self.b.ir, v)) => {}
                            Some(Found::Store(v))
                                if bits & HLOAD_WIDEN != 0
                                    && (dynv(&self.b.ir, v) || self.b.ir.ty_of(v) == Ty::Num) =>
                            {
                                self.stats.forwarded += 1;
                                hit = Some(v);
                            }
                            Some(Found::Store(_)) if bits & HLOAD_WIDEN != 0 => {}
                            Some(Found::Store(v)) => {
                                if opt_mem::forwardable_n(self.b.ir.ty_of(v), i.t, self.fwdnil) {
                                    self.stats.forwarded += 1;
                                    if i.flags & F_OBS != 0 && TraceIr::is_ins(v) {
                                        self.b.ir.ins[usize::from(v - REF_BIAS)].flags |= F_OBS;
                                    }
                                    hit = Some(v);
                                }
                            }
                            Some(Found::Load(l)) => {
                                let li = *self.b.ir.at(l);
                                let typed = li.flags & F_GUARD != 0 && aux_bits(li.aux) & 1 != 0;
                                // (section 108.1: a widened load, a kind load and a typed one are three different loads: a kind load is CSE'd only
                                // with a kind load, a widened one with a widened one, also through the kind load the recorder puts right behind it)
                                let wk = HLOAD_WIDEN | HLOAD_KIND;
                                let lbits = if li.op == TOp::Hload {
                                    aux_bits(li.aux) & wk
                                } else {
                                    0
                                };
                                let same_w = (lbits ^ (bits & wk)) == 0;
                                let prev_w = |ir: &TraceIr| {
                                    let p = l - 1;
                                    (l > REF_BIAS
                                        && TraceIr::is_ins(p)
                                        && ir.at(p).op == TOp::Hload
                                        && ir.at(p).a == li.a
                                        && aux_bits(ir.at(p).aux) & HLOAD_WIDEN != 0)
                                        .then_some(p)
                                };
                                if bits & HLOAD_KIND != 0 && lbits == HLOAD_KIND {
                                    self.stats.load_cse += 1;
                                    hit = Some(l);
                                } else if bits & HLOAD_WIDEN != 0 && lbits == HLOAD_KIND {
                                    if let Some(p) = prev_w(&self.b.ir) {
                                        self.stats.load_cse += 1;
                                        hit = Some(p);
                                    }
                                } else if bits & HLOAD_KIND != 0 && !same_w {
                                } else if typed && li.t == i.t && same_w {
                                    self.stats.load_cse += 1;
                                    self.b.ir.ins[usize::from(l - REF_BIAS)].flags |=
                                        i.flags & F_OBS;
                                    hit = Some(l);
                                }
                            }
                            None => {}
                        }
                    }
                }
                if hit.is_some() && !sep.is_empty() {
                    for (k, (us, ul)) in sep.into_iter().enumerate() {
                        if mutants::active("uvsep_no_guard")
                            || (k > 0 && mutants::active("uvsep_first_guard_only"))
                        {
                            break;
                        }
                        if matches!(i.op, TOp::Aload | TOp::Hload) {
                            let pair = if us < ul { (us, ul) } else { (ul, us) };
                            if self.sep_done.contains(&pair) {
                                continue;
                            }
                            let aux = self.copy_guard_aux(&i)?;
                            self.b.emit_flags(TOp::Ne, Ty::I64, F_GUARD, us, ul, aux)?;
                            self.sep_done.push(pair);
                        } else {
                            let aux = self.copy_guard_aux(&i)?;
                            self.b.emit_flags(TOp::Ne, Ty::I64, F_GUARD, us, ul, aux)?;
                        }
                        self.stats.uvsep_guards += 1;
                    }
                }
                match hit {
                    Some(v) => v,
                    None => {
                        let aux = if i.flags & F_GUARD != 0 {
                            self.copy_guard_aux(&i)?
                        } else {
                            i.aux
                        };
                        let ins = Ins { aux, ..probe };
                        let r = self.b.emit_raw(ins)?;
                        if is_strto_hload {
                            self.strto_hload.entry(a).or_insert(r);
                        } else if let Some(mut key) =
                            opt_mem::locate_ex(&self.b.ir, &ins, self.hdrbar)
                        {
                            key.val = r;
                            self.log.push_at(&self.b.ir, key);
                        }
                        r
                    }
                }
            }
            TOp::Astore | TOp::Ustore => {
                let a = self.operand(i.a);
                let bb = self.operand(i.b);
                let mut ins = Ins {
                    a,
                    b: bb,
                    prev: NOREF,
                    ..i
                };
                // Section 79.11 (`selfst`): an array store of the value the element already holds (the nearest must-alias access is a load that
                // produced exactly this value, or a store of it, with no may-alias store between) changes nothing any observer sees: not the
                // heap at an exit, not reachability (no barrier is needed for a reference the table holds already). Outside a peeled loop body
                // only (the log of a body does not cover the earlier iterations). MUTANT `selfst_any_value`: the store is dropped whatever value the element holds.
                if self.fwd && self.selfst && !self.body && i.op == TOp::Astore {
                    if let Some(key) = opt_mem::locate(&self.b.ir, &ins) {
                        let same = self.log.find(&self.b.ir, &key);
                        if matches!(same, Some(Found::Load(v) | Found::Store(v)) if v == bb || mutants::active("selfst_any_value"))
                        {
                            self.stats.self_stores += 1;
                            self.sub[n] = NOREF;
                            return Ok(());
                        }
                    }
                }
                // Redundant `USTORE` tag-store elision (body only, so the surviving pre-roll `USTORE` always writes the tag before `LOOP`
                // even after `dse_dead_stores` removes overwritten stores): if the nearest must-alias access established the exact same tag,
                // there are no barriers, and every `USTORE` in the loop writes that same type, skip the redundant tag store.
                if self.fwd && self.body && i.op == TOp::Ustore {
                    if let Some(key) = opt_mem::locate(&self.b.ir, &ins) {
                        let bt = self.b.ir.ty_of(bb);
                        let same_tag = match self.log.find(&self.b.ir, &key) {
                            Some(Found::Store(v)) => self.b.ir.ty_of(v) == bt,
                            Some(Found::Load(l)) => {
                                let li = self.b.ir.at(l);
                                li.flags & F_GUARD != 0 && aux_bits(li.aux) & 1 != 0 && li.t == bt
                            }
                            None => false,
                        };
                        let body_ok = self.stats.barriers == 0
                            && self
                                .src
                                .ins
                                .iter()
                                .all(|u| u.op != TOp::Ustore || self.src.ty_of(u.b) == bt);
                        if same_tag && body_ok {
                            ins.aux |= super::ir::USTORE_SAME_TAG;
                        }
                    }
                }
                let r = self.b.emit_raw(ins)?;
                // an unlocatable store empties the log (fails closed)
                self.log.record_store(&self.b.ir, &ins, bb);
                r
            }
            TOp::Hstore => {
                let a = self.operand(i.a);
                let bb = self.operand(i.b);
                let mut ins = Ins {
                    a,
                    b: bb,
                    prev: NOREF,
                    ..i
                };
                if ins.flags & F_DYN != 0 {
                    // section 108.1: the kind of a dynamic-number store (third operand)
                    ins.aux = u32::from(self.operand(i.aux as Ref));
                }
                if ins.flags & F_GUARD != 0 {
                    ins.aux = self.copy_guard_aux(&i)?;
                    // the old-value check (bit 0) is redundant when the nearest must-alias access of the same node is a
                    // typed non-nil load or a store of a non-nil value (F1; same conditions as a forwarded load)
                    if self.fwd && aux_bits(ins.aux) & 1 != 0 {
                        if let Some(key) = opt_mem::locate_ex(&self.b.ir, &ins, self.hdrbar) {
                            let known = match self.log.find(&self.b.ir, &key) {
                                Some(Found::Store(v)) => {
                                    self.b.ir.ty_of(v) != Ty::Nil
                                        || mutants::active("hstore_known_nonnil_wrong")
                                }
                                Some(Found::Load(l)) => {
                                    let li = *self.b.ir.at(l);
                                    (li.flags & F_GUARD != 0
                                        && aux_bits(li.aux) & 1 != 0
                                        && li.t != Ty::Nil)
                                        || mutants::active("hstore_known_nonnil_wrong")
                                }
                                None => false,
                            };
                            if known || mutants::active("hstore_oldcheck_dropped") {
                                self.stats.load_cse += 1;
                                ins.flags &= !F_GUARD;
                                ins.aux = 0;
                            }
                        }
                    }
                }
                let r = self.b.emit_raw(ins)?;
                self.log.record_store_ex(&self.b.ir, &ins, bb, self.hdrbar);
                r
            }
            TOp::Tbar => {
                let a = self.operand(i.a);
                let bb = self.operand(i.b);
                if self.body && i.aux == 0 && self.hoisted_tbars.contains(&a) {
                    self.sub[n] = NOREF;
                    return Ok(());
                }
                if self.tbardedupe {
                    // the barrier depends on the colours of the table and the value only, which nothing changes between collector steps: a
                    // second barrier of the same pair finds the table gray (or the value not white) exactly as the first left it
                    // (MUTANT `tbardedupe_any_value`: any earlier barrier of the table covers a later one)
                    let key = (a, bb, i.aux);
                    if self.tbar_seen.contains(&key)
                        || (mutants::active("tbardedupe_any_value")
                            && self.tbar_seen.iter().any(|k| k.0 == a))
                    {
                        TBAR_DEDUPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        self.sub[n] = NOREF;
                        return Ok(());
                    }
                    self.tbar_seen.push(key);
                }
                self.b.emit_raw(Ins {
                    a,
                    b: bb,
                    prev: NOREF,
                    ..i
                })?
            }
            // Section 111A-L (`farr`, 5.5): `ATOUCH` is the float-array guard of a table (with `F_GUARD`) or the clear of the bit before a store
            // of a non-float. The bit is only ever cleared, so the body copy of a clear of a loop-invariant table is the pre-roll copy; the body
            // copy of a guard of an invariant table is the pre-roll copy when the trace has no clear (a peeled loop has no helper that
            // stores into an array part: `header_safe_ins`). (MUTANT `farr_chk_hoist_any`: the guard is dropped although the loop clears.)
            TOp::Atouch if !cfg!(rustynail_lua54) => {
                let a = self.operand(i.a);
                let guard = i.flags & F_GUARD != 0;
                if self.body {
                    let pre = self.pre_sub[n];
                    let inv = TraceIr::is_ins(pre) && {
                        let p = self.b.ir.at(pre);
                        p.op == TOp::Atouch && p.a == a
                    };
                    let clears = guard
                        && !mutants::active("farr_chk_hoist_any")
                        && self
                            .src
                            .ins
                            .iter()
                            .any(|x| x.op == TOp::Atouch && x.flags & F_GUARD == 0);
                    if inv && !clears {
                        self.sub[n] = pre;
                        return Ok(());
                    }
                }
                let aux = if guard {
                    self.copy_guard_aux(&i)?
                } else {
                    i.aux
                };
                let bb = self.operand(i.b);
                self.b.emit_raw(Ins {
                    a,
                    b: bb,
                    aux,
                    prev: NOREF,
                    ..i
                })?
            }
            TOp::Atouch if self.body && mutants::active("atouch_hoisted") => {
                // MUTANT (5.4): the body copy of an `ATOUCH` is dropped as if the pre-roll copy covered it (a hoist):
                // the touches of iterations 2.. are lost
                self.sub[n] = NOREF;
                return Ok(());
            }
            TOp::Loop | TOp::Phi => return up("stray loop op in a rolled trace"),
            // Pure `LIB` CSE & LICM (strictly pure kinds always; metatable-dependent kinds guarded by `mut_mt_cut`).
            // Preserves `g2_ccalls_no_hoist` for `lib::CCALLS`.
            TOp::Lib => {
                let a = self.operand(i.a);
                let bb = self.operand(i.b);
                let aux = match i.third() {
                    Some(r) if !mutants::active("hdrlib_third_stale") => {
                        i.aux_with_third(self.operand(r))
                    }
                    _ => i.aux,
                };
                let kind = i.aux & 0xFF;
                let keep = F_GUARD | super::ir::F_PUREB;
                let probe = Ins {
                    a,
                    b: bb,
                    aux,
                    flags: i.flags & keep,
                    prev: NOREF,
                    ..i
                };
                let hit = if kind == lib::CCALLS {
                    (self.body && !mutants::active("g2_ccalls_no_hoist"))
                        .then(|| self.b.find(&probe))
                        .flatten()
                } else if kind == lib::TONUM_BASE {
                    self.b
                        .find(&probe)
                        .filter(|r| self.strto_hload.contains_key(r))
                } else if lib_strictly_pure(kind) {
                    self.b.find(&probe)
                } else if lib_mt_pure(kind) {
                    let floor = if self.body && self.src_mut_mt {
                        self.mut_mt_cut.max(self.loop_ref)
                    } else {
                        self.mut_mt_cut
                    };
                    self.b.find_from(&probe, floor)
                } else {
                    None
                };
                match hit {
                    Some(r) => {
                        if kind != lib::CCALLS {
                            self.stats.load_cse += 1;
                        }
                        r
                    }
                    None => self.b.emit_flags(i.op, i.t, i.flags & keep, a, bb, aux)?,
                }
            }
            TOp::Concat => {
                let a = self.operand(i.a);
                let bb = self.operand(i.b);
                let aux = match i.third() {
                    Some(r) if !mutants::active("hdrlib_third_stale") => {
                        i.aux_with_third(self.operand(r))
                    }
                    _ => i.aux,
                };
                let probe = Ins {
                    a,
                    b: bb,
                    aux,
                    flags: i.flags & F_GUARD,
                    prev: NOREF,
                    ..i
                };
                match self.b.find(&probe) {
                    Some(r) => {
                        self.stats.load_cse += 1;
                        r
                    }
                    None => self
                        .b
                        .emit_flags(i.op, i.t, i.flags & F_GUARD, a, bb, aux)?,
                }
            }
            TOp::Tlen => {
                let a = self.operand(i.a);
                let probe = Ins {
                    a,
                    flags: i.flags & F_GUARD,
                    prev: NOREF,
                    ..i
                };
                let hit = if i.aux == 1 || i.aux == 2 {
                    self.b.find(&probe)
                } else if i.aux == 0 {
                    let floor = if self.body && self.src_mut_tab {
                        self.mut_tab_cut.max(self.loop_ref)
                    } else {
                        self.mut_tab_cut
                    };
                    self.b.find_from(&probe, floor)
                } else {
                    None
                };
                match hit {
                    Some(r) => {
                        self.stats.load_cse += 1;
                        r
                    }
                    None => self
                        .b
                        .emit_flags(i.op, i.t, i.flags & F_GUARD, a, i.b, i.aux)?,
                }
            }
            // Only reuse `STRTO` in tonumber mode when the earlier result is already materialized in an SSA `HLOAD`
            // (or this is the failure-mode `EQ 0` form), so nothing reads shared scratch `exit_area`.
            TOp::Strto if i.aux & 2 != 0 => {
                let a = self.operand(i.a);
                let probe = Ins {
                    a,
                    flags: i.flags & F_GUARD,
                    prev: NOREF,
                    ..i
                };
                let next_is_eq = self.src.ins.get(n + 1).is_some_and(|x| x.op == TOp::Eq);
                match self.b.find(&probe) {
                    Some(r) if next_is_eq || self.strto_hload.contains_key(&r) => {
                        self.stats.load_cse += 1;
                        r
                    }
                    _ => self
                        .b
                        .emit_flags(i.op, i.t, i.flags & F_GUARD, a, i.b, i.aux)?,
                }
            }
            TOp::Aref if self.body && self.loop_ref != NOREF => {
                // K7: an address (base, index) is not a value: the machine code reads it only through the memory ops that
                // use it (an `AREF` that is not fused into them is `Unsupported` in the assembler), so it can never be a
                // PHI. A body `AREF` that CSE would merge with a pre-roll `AREF` whose own body copy is another instruction
                // (the next iteration's `h[i]` is the previous iteration's `h[l]`: sift-down with `s = l`) is emitted
                // again; its operands become PHIs (integers) as usual.
                let a = self.operand(i.a);
                let u = self.operand(i.b);
                let nx = if self.nidx && self.aref_loaded[n] && !TraceIr::is_const(u) {
                    self.nidx_aux(u)
                } else {
                    None
                };
                let aux = if let Some(x) = nx {
                    x
                } else if self.aidx && self.aref_loaded[n] && !TraceIr::is_const(u) {
                    self.aidx_aux(u, n)?
                } else {
                    i.aux
                };
                let probe = Ins {
                    op: TOp::Aref,
                    t: i.t,
                    flags: 0,
                    a,
                    b: u,
                    prev: NOREF,
                    aux,
                };
                // Section 151B.2 (`arefhoist`): base and index are the very values the pre-roll copy used (loop-invariant), so the pre-roll
                // `AREF` is this address (fused into its users like any other: the users of the body read the same base register and constant)
                if self.arefhoist {
                    let pre = self.pre_sub[n];
                    if TraceIr::is_ins(pre) && pre < self.loop_ref {
                        let p = *self.b.ir.at(pre);
                        // (MUTANT `arefhoist_any_index`: the index is not compared: a variant index reads the pre-roll address)
                        if p.op == TOp::Aref
                            && p.a == a
                            && (p.b == u || mutants::active("arefhoist_any_index"))
                            && p.aux == aux
                        {
                            self.sub[n] = pre;
                            return Ok(());
                        }
                    }
                }
                let stale = self.b.find(&probe).filter(|&r| {
                    TraceIr::is_ins(r)
                        && r < self.loop_ref
                        && self.creator_of(r).is_some_and(|c| self.sub[c] != r)
                });
                match stale {
                    Some(_) if !mutants::active("aref_phi_cse") => self.b.emit_raw(probe)?,
                    _ => self.b.emit_flags(TOp::Aref, i.t, 0, a, u, aux)?,
                }
            }
            TOp::Aref
                if self.aidx
                    && self.peeling
                    && self.aref_loaded[n]
                    && !TraceIr::is_const(self.operand(i.b)) =>
            {
                let a = self.operand(i.a);
                let u = self.operand(i.b);
                let aux = self.aidx_aux(u, n)?;
                self.b.emit_flags(TOp::Aref, i.t, 0, a, u, aux)?
            }
            op if op.is_cse() || i.flags & F_GUARD != 0 || op.always_guard() => {
                let (ra, rb) = op.ref_operands();
                let a = if ra { self.operand(i.a) } else { i.a };
                let bb = if rb { self.operand(i.b) } else { i.b };
                let guard = i.flags & F_GUARD != 0 || op.always_guard();
                if op == TOp::Eq
                    && guard
                    && TraceIr::is_const(a)
                    && TraceIr::is_const(bb)
                    && a != bb
                    && !mutants::active("end_exit_folded")
                {
                    // H1: the always-taken exit that ends a side / stitched recording (`EQ #0 #1`): copied, not folded (a guard proven
                    // false is `ConstGuard`)
                    let aux = self.copy_guard_aux(&i)?;
                    self.b.emit_raw(Ins {
                        a,
                        b: bb,
                        aux,
                        prev: NOREF,
                        ..i
                    })?
                } else if let Some(r) = self.no_reassoc(op, i.t, a, bb)? {
                    r
                } else if op == TOp::Ult && guard && self.bounds_known(a, bb) {
                    // the same bounds check (of the same value) already dominates this one
                    NOREF
                } else if op == TOp::Ult && guard && self.bhoist && self.bhoist_covers(n, a, bb) {
                    // BUNDLE-L B: covered by the guards at the end of the pre-roll
                    NOREF
                } else if op == TOp::Ge && guard && self.body && self.hoisted_ge.contains(&n) {
                    // Covered by the pre-roll `GE cnt0 #0`, `GE k0 #0`, `GE (k0 + cnt0) #0` guards.
                    NOREF
                } else {
                    // Section 113C (`LOOP3`): the snapshot is copied when the guard is emitted (the fold and the CSE lookup read the bits
                    // of a guard, never its snapshot)
                    let mut a = a;
                    let mut bb = bb;
                    if op == TOp::Ult
                        && guard
                        && self.b.cse
                        && !mutants::active("bounds_key_no_bound")
                    {
                        if let Some(k0) = self.b.ir.as_int(a) {
                            if k0 >= 0 {
                                let scan_end = if !self.body {
                                    self.src.loop_at.map_or(self.src.ins.len(), usize::from)
                                } else {
                                    self.src.ins.len()
                                };
                                let mut max_k = k0;
                                for m in &self.src.ins[n + 1..scan_end] {
                                    match m.op {
                                        TOp::Ult if m.flags & F_GUARD != 0 => {
                                            if m.b == i.b {
                                                if let Some(km) = self.src.as_int(m.a) {
                                                    if km > max_k {
                                                        max_k = km;
                                                    }
                                                }
                                            }
                                        }
                                        TOp::Fload
                                        | TOp::Aref
                                        | TOp::Aload
                                        | TOp::Astore
                                        | TOp::Atouch
                                        | TOp::Sload
                                        | TOp::Kptr
                                        | TOp::Kint
                                        | TOp::Knum
                                        | TOp::Kpri
                                        | TOp::Add
                                        | TOp::Sub
                                        | TOp::Mul
                                        | TOp::Neg
                                        | TOp::Fadd
                                        | TOp::Fsub
                                        | TOp::Fmul
                                        | TOp::Fdiv
                                        | TOp::Fneg
                                        | TOp::Fabs
                                        | TOp::Fsqrt
                                        | TOp::ConvNumInt
                                        | TOp::Tbar => {}
                                        _ => break,
                                    }
                                }
                                if max_k > k0 {
                                    a = self.b.ir.kint(max_k);
                                }
                            }
                        }
                    } else if op == TOp::Eqref
                        && guard
                        && self.b.cse
                        && !TraceIr::is_ins(bb)
                        && matches!(
                            self.b.ir.kval(bb),
                            super::ir::KVal::Ptr(_, super::ir::PtrKind::Proto)
                        )
                        && !mutants::active("eqref_proto64_hi")
                    {
                        // If a straight-line `EQREF cl #LClosure` immediately follows `EQREF cl #Proto`
                        // on the same closure, strengthen to `#LClosure` here so CSE eliminates the duplicate.
                        let scan_end = if !self.body {
                            self.src.loop_at.map_or(self.src.ins.len(), usize::from)
                        } else {
                            self.src.ins.len()
                        };
                        for m in &self.src.ins[n + 1..scan_end] {
                            match m.op {
                                TOp::Eqref
                                    if m.flags & F_GUARD != 0
                                        && m.a == i.a
                                        && !TraceIr::is_ins(m.b) =>
                                {
                                    if let super::ir::KVal::Ptr(
                                        bits,
                                        super::ir::PtrKind::LClosure,
                                    ) = self.src.kval(m.b)
                                    {
                                        bb = self.b.ir.konst(super::ir::KVal::Ptr(
                                            bits,
                                            super::ir::PtrKind::LClosure,
                                        ));
                                        break;
                                    }
                                }
                                TOp::Uref
                                | TOp::Uvge
                                | TOp::Uvrel
                                | TOp::Uload
                                | TOp::Fload
                                | TOp::Sload
                                | TOp::Kptr
                                | TOp::Kint
                                | TOp::Knum
                                | TOp::Kpri => {}
                                _ => break,
                            }
                        }
                    }
                    let lazy = guard;
                    let aux = if lazy {
                        guard_aux(0, aux_bits(i.aux))
                    } else {
                        i.aux
                    };
                    let at = self.b.ir.ins.len();
                    let r = self.b.emit_flags(op, i.t, i.flags & F_GUARD, a, bb, aux)?;
                    // (MUTANT `loop3_snap_unset`: the emitted guard keeps the placeholder)
                    if lazy
                        && self.b.ir.ins.len() > at
                        && self.b.ir.ins[at].flags & F_GUARD != 0
                        && !mutants::active("loop3_snap_unset")
                    {
                        let s = self.snap_of(aux_snap(i.aux))?;
                        let bits = aux_bits(self.b.ir.ins[at].aux);
                        self.b.ir.ins[at].aux = guard_aux(s, bits);
                    }
                    if op == TOp::Ult && guard {
                        self.note_bounds(a, bb);
                    }
                    r
                }
            }
            _ => {
                let (ra, rb) = i.op.ref_operands();
                let a = if ra { self.operand(i.a) } else { i.a };
                let bb = if rb { self.operand(i.b) } else { i.b };
                // BUNDLE-1: a third operand (`CONCAT` of three, `LIB` random) is renumbered like the others
                let aux = match i.third() {
                    Some(r) if !mutants::active("hdrlib_third_stale") => {
                        i.aux_with_third(self.operand(r))
                    }
                    _ => i.aux,
                };
                // (section 110.3: a proven-in-range `BYTE` keeps its mark through the copy: its guards are copied before it)
                let keep = if i.op == TOp::Lib {
                    F_GUARD | super::ir::F_PUREB
                } else {
                    F_GUARD
                };
                self.b.emit_flags(i.op, i.t, i.flags & keep, a, bb, aux)?
            }
        };
        if !self.body
            && self.b.ir.ins.len() > before
            && TraceIr::is_ins(r)
            && r == REF_BIAS + (self.b.ir.ins.len() - 1) as Ref
        {
            let x = usize::from(r - REF_BIAS);
            if self.creator.len() <= x {
                self.creator.resize(x + 1, u32::MAX);
            }
            self.creator[x] = n as u32;
        }
        self.sub[n] = r;
        if self.hdrbar && i.op == TOp::Tnew && TraceIr::is_ins(r) {
            self.fresh.push(r);
        }
        if !self.body && i.op == TOp::Sload {
            if let Some(&(alias, canon)) = self.ctl_pair.get(&n) {
                let (ra, rc) = (self.sub[alias], self.sub[canon]);
                if TraceIr::is_ins(ra) && TraceIr::is_ins(rc) && ra != rc {
                    let aux = guard_aux(aux_snap(self.b.ir.at(r).aux), 0);
                    self.ctl_eq.push((ra, rc, aux));
                    self.sub[alias] = rc;
                }
            }
        }
        Ok(())
    }
}

/// 5.4: pairs of integer entry `SLOAD`s (`alias`, `canonical`) of a loop trace whose slots end every iteration holding the same value
/// (the same ref in the writeback), so that in every iteration but the first they are equal by construction. Numeric `for` loops of
/// 5.4 have two such slots: the visible control variable `R[A+3]` and the internal index `R[A]`, both stored by `FORLOOP`, and the body
/// reads the first one. With one guard in the pre-roll (`alias == canonical`) the alias can stand for the canonical value, so that the
/// loop's bounds-check hoisting (`plan_bhoist`) and the store-to-load forwarding see `t[i - 1]` through the same induction variable
/// as the `FORLOOP`'s. Only `SLOAD`s next to each other qualify (nothing is emitted between them).
/// Returns `src index of the later one -> (alias, canonical)`; the canonical slot is the lower one.
fn ctl_pairs(rec: &Recorded) -> HashMap<usize, (usize, usize)> {
    let mut out = HashMap::default();
    if !cfg!(rustynail_lua54) {
        return out;
    }
    let ir = &rec.ir;
    // (slot, src index) of the entry loads of integers
    let loads: Vec<(u16, usize)> = ir
        .ins
        .iter()
        .enumerate()
        .filter(|(_, i)| i.op == TOp::Sload && i.t == Ty::Int && i.flags & F_GUARD != 0)
        .map(|(n, i)| (i.a, n))
        .collect();
    for &(sa, na) in &loads {
        let Some(ea) = rec.writeback.iter().find(|e| e.slot == sa) else {
            continue;
        };
        if !TraceIr::is_ins(ea.r) {
            continue;
        }
        // the lowest other slot with the same final value
        let Some(&(sc, nc)) = loads.iter().find(|&&(s, _)| {
            s < sa
                && rec
                    .writeback
                    .iter()
                    .any(|e| e.slot == s && e.r == ea.r && e.flags == ea.flags)
        }) else {
            continue;
        };
        let _ = sc;
        let (lo, hi) = (na.min(nc), na.max(nc));
        let plain = ir.ins[lo..=hi]
            .iter()
            .all(|i| matches!(i.op, TOp::Sload | TOp::Poll | TOp::Budget));
        let same_snap = aux_snap(ir.ins[na].aux) == aux_snap(ir.ins[nc].aux);
        if plain && same_snap && !out.contains_key(&hi) {
            out.insert(hi, (na, nc));
        }
    }
    out
}

/// Strictly pure `TOp::Lib` kinds: deterministic functions of their operands with no heap/metatable/IO/RNG dependencies.
fn lib_strictly_pure(kind: u32) -> bool {
    matches!(
        kind,
        lib::SUB
            | lib::BYTE
            | lib::CHAR
            | lib::CHAR2
            | lib::CHAR3
            | lib::TYPENAME
            | lib::TYPE
            | lib::CCALLS
            | lib::STREQ
            | lib::STRLT
            | lib::STRLE
            | lib::FIND
            | lib::FINDS
            | lib::FINDP
            | lib::FINDM
            | lib::LOWER
            | lib::UPPER
            | lib::REVERSE
            | lib::REP
            | lib::REPS
    )
}

/// Pure `TOp::Lib` kinds whose result also depends on metatables / hash tables (hoistable when no hash/mt mutation occurs).
fn lib_mt_pure(kind: u32) -> bool {
    (lib::is_fmt(kind) && !lib::is_fmt_ext(kind)) || matches!(kind, lib::STRMETH | lib::TOSTR)
}

/// Section 131B.2 (`hdrbar` bit 4): the reuse of a peel across barriers predicted from the recorded (rolled) iteration, before the peel is built:
/// `(invariant values, forwarded loads, merged loads)`, the three terms of the worth rule (`hoisted`, `forwarded`, `load_cse`). One linear walk
/// over the iteration (twice, for the pre-roll and the body copy) with the barrier cuts of [`Em::barrier`]: a value is loop-invariant when its
/// operands are (an `SLOAD` of a slot the iteration does not write, a constant) and, for a load, no barrier and no may-alias store of the
/// iteration can change it; a load that is not invariant is forwarded / merged when an earlier store / load of the same cell lies in its stretch
/// between two barriers (the body's first stretch continues the pre-roll's last).
fn predict_reuse(rec: &Recorded, hdrlib: u32, opts_uvsep: bool) -> (usize, usize, usize) {
    let ir = &rec.ir;
    let n = ir.ins.len();
    let written: HashSet<u16> = rec.writeback.iter().map(|e| e.slot).collect();
    // the barriers: `Some(t)` cuts table `t` only (a table's `TLEN`, an insertion into / `setmetatable` of a table the iteration allocated)
    // (a `TNEW` stays fresh until an instruction passes it on: any use but as the table of its header loads, insertions, barrier stores, its
    // allocation guard or its `setmetatable`, as `Em::note_escapes`)
    let mut esc: HashMap<Ref, usize> = HashMap::default();
    for (k, i) in ir.ins.iter().enumerate() {
        let (ra, rb) = i.op.ref_operands();
        let own = matches!(
            i.op,
            TOp::Fload | TOp::Newref | TOp::Tbar | TOp::Ne | TOp::Eq
        ) || (i.op == TOp::Lib && i.aux & 0xFF == lib::SETMT);
        let c = i.third().unwrap_or(NOREF);
        for (on, r, first) in [(ra, i.a, true), (rb, i.b, false), (true, c, false)] {
            if on
                && r != NOREF
                && TraceIr::is_ins(r)
                && ir.at(r).op == TOp::Tnew
                && !(first && own && i.b != r && c != r)
            {
                esc.entry(r).or_insert(k);
            }
        }
    }
    let fresh_at = |t: Ref, k: usize| {
        TraceIr::is_ins(t) && ir.at(t).op == TOp::Tnew && esc.get(&t).is_none_or(|&e| k < e)
    };
    let bar: Vec<Option<Option<Ref>>> = ir
        .ins
        .iter()
        .enumerate()
        .map(|(k, i)| {
            if opt_mem::header_safe_ins(i, hdrlib) || i.op == TOp::Tnew {
                None
            } else if i.op == TOp::Tlen && i.aux == 0 {
                if cfg!(rustynail_lua54) {
                    Some(Some(i.a))
                } else {
                    None
                }
            } else if (i.op == TOp::Newref || (i.op == TOp::Lib && i.aux & 0xFF == lib::SETMT))
                && fresh_at(i.a, k)
            {
                Some(Some(i.a))
            } else {
                Some(None)
            }
        })
        .collect();
    let global = bar.contains(&Some(None));
    let src_mut_tab = ir.ins.iter().any(|i| {
        matches!(i.op, TOp::Astore | TOp::Hstore | TOp::Newref | TOp::Tset)
            || (i.op != TOp::Tnew
                && !(i.op == TOp::Tlen && i.aux == 0)
                && !opt_mem::header_safe_ins(i, hdrlib))
    });
    let src_mut_mt = ir.ins.iter().any(|i| {
        matches!(i.op, TOp::Hstore | TOp::Newref | TOp::Tset)
            || (i.op == TOp::Lib && i.aux & 0xFF == lib::SETMT)
            || (i.op != TOp::Tnew
                && !(i.op == TOp::Tlen && i.aux == 0)
                && !opt_mem::header_safe_ins(i, hdrlib))
    });
    // (`uvsep`: an upvalue/array store recorded on another real `UpVal`/`Table` than the load's does not block it, the optimiser guards the pair)
    let uvsep = |s: &opt_mem::MemOp, l: &opt_mem::MemOp| {
        opts_uvsep
            && ((s.class == opt_mem::Class::Upval
                && l.class == opt_mem::Class::Upval
                && opt_mem::uv_distinct(ir, s.a, l.a))
                || opt_mem::tab_distinct(ir, s, l)
                || opt_mem::hash_tab_distinct(ir, s, l).is_some())
    };
    // (the locations, once: the walks below ask them again and again)
    let loc: Vec<Option<opt_mem::MemOp>> = ir
        .ins
        .iter()
        .map(|i| opt_mem::locate_ex(ir, i, true))
        .collect();
    let stores: Vec<opt_mem::MemOp> = loc.iter().flatten().filter(|m| m.store).copied().collect();
    let any_store = ir
        .ins
        .iter()
        .zip(&loc)
        .any(|(i, l)| matches!(i.op, TOp::Astore | TOp::Hstore | TOp::Ustore) && l.is_none());
    let mut inv = vec![false; n];
    let mut hoisted = 0usize;
    for (k, i) in ir.ins.iter().enumerate() {
        let (ra, rb) = i.op.ref_operands();
        let ok = |r: Ref| !TraceIr::is_ins(r) || inv[usize::from(r - REF_BIAS)];
        let ops_inv = (!ra || ok(i.a)) && (!rb || ok(i.b)) && i.third().is_none_or(ok);
        inv[k] = match i.op {
            TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr => true,
            TOp::Sload => !written.contains(&i.a),
            TOp::Fload => {
                ops_inv
                    && !global
                    && (!cfg!(rustynail_lua54)
                        || i.b != Field::Flags as Ref
                        || !bar.contains(&Some(Some(i.a))))
            }
            TOp::Hload
                if TraceIr::is_ins(i.a)
                    && ((ir.at(i.a).op == TOp::Strto && ir.at(i.a).aux & 2 != 0)
                        || (ir.at(i.a).op == TOp::Lib
                            && ir.at(i.a).aux & 0xFF == lib::TONUM_BASE)) =>
            {
                ops_inv
            }
            TOp::Tlen => ops_inv && (i.aux == 1 || i.aux == 2 || (i.aux == 0 && !src_mut_tab)),
            TOp::Concat => ops_inv,
            TOp::Strto if i.aux & 2 != 0 => ops_inv,
            TOp::Lib => {
                let kind = i.aux & 0xFF;
                ops_inv
                    && (kind == lib::TONUM_BASE
                        || lib_strictly_pure(kind)
                        || (lib_mt_pure(kind) && !src_mut_mt))
            }
            TOp::Aload | TOp::Hload | TOp::Uload => {
                ops_inv
                    && !global
                    && !any_store
                    && loc[k].is_some_and(|m| {
                        stores.iter().all(|s| {
                            opt_mem::alias(ir, &m, s) == opt_mem::Alias::No || uvsep(s, &m)
                        })
                    })
            }
            TOp::Aref | TOp::Hrefk | TOp::Hrefv | TOp::Uref => ops_inv,
            op if opt_mem::header_safe(op)
                && !matches!(
                    op,
                    TOp::Astore
                        | TOp::Hstore
                        | TOp::Ustore
                        | TOp::Sstore
                        | TOp::Tbar
                        | TOp::Calln
                        | TOp::Loop
                        | TOp::Phi
                        | TOp::Poll
                        | TOp::Budget
                        | TOp::Retf
                        | TOp::Lroot
                        | TOp::Tailf
                        | TOp::Tvirt
                        | TOp::Xload
                        | TOp::Uvrel
                        | TOp::Hmiss
                        | TOp::Hshape
                        | TOp::Atouch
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
                ) =>
            {
                ops_inv
            }
            _ => false,
        };
    }
    // (an invariant value counts when an instruction of the body that is not invariant itself uses it, as `hoisted` counts the pre-roll refs the
    // body names)
    let mut used = vec![false; n];
    for (k, i) in ir.ins.iter().enumerate() {
        if inv[k] {
            continue;
        }
        let (ra, rb) = i.op.ref_operands();
        for (on, r) in [(ra, i.a), (rb, i.b), (true, i.third().unwrap_or(NOREF))] {
            if on && r != NOREF && TraceIr::is_ins(r) {
                used[usize::from(r - REF_BIAS)] = true;
            }
        }
    }
    for (k, i) in ir.ins.iter().enumerate() {
        if inv[k]
            && used[k]
            && !matches!(
                i.op,
                TOp::Sload | TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr
            )
        {
            hoisted += 1;
        }
    }
    let inv_ref = |r: Ref| r == NOREF || !TraceIr::is_ins(r) || inv[usize::from(r - REF_BIAS)];
    // forwarded / merged loads: the pre-roll copy, then the body copy (its invariant loads are hoisted, not merged)
    let (mut fwd, mut cse) = (0usize, 0usize);
    // (an entry carries the copy it was made in: a ref of the recorded iteration names the body's value in the body copy, so a pre-roll entry
    // matches a body load only when its location is invariant)
    let mut log: Vec<(opt_mem::MemOp, bool)> = Vec::new();
    let mut tlen_seen: Vec<(Ref, bool)> = Vec::new();
    for pass in 0..2 {
        for (k, i) in ir.ins.iter().enumerate() {
            if matches!(i.op, TOp::Astore | TOp::Hstore | TOp::Newref | TOp::Tset)
                || (i.op != TOp::Tnew
                    && !(i.op == TOp::Tlen && i.aux == 0)
                    && !opt_mem::header_safe_ins(i, hdrlib))
            {
                tlen_seen.clear();
            }
            if i.op == TOp::Tlen && i.aux == 0 {
                let is_dup = tlen_seen
                    .iter()
                    .any(|&(t, pre)| t == i.a && (pass == 0 || !pre || inv_ref(t)));
                if is_dup {
                    cse += 1;
                } else {
                    tlen_seen.push((i.a, pass == 0));
                }
            }
            match bar[k] {
                Some(None) => {
                    log.clear();
                    continue;
                }
                Some(Some(t)) => {
                    if i.op == TOp::Tlen && i.aux == 0 {
                        log.retain(|(m, _)| {
                            !(m.class == opt_mem::Class::Hdr
                                && m.a == t
                                && m.b == Field::Flags as Ref)
                        });
                    } else {
                        log.retain(|(m, _)| !(m.class == opt_mem::Class::Hdr && m.a == t));
                    }
                    continue;
                }
                None => {}
            }
            let Some(m) = loc[k] else {
                if matches!(i.op, TOp::Astore | TOp::Hstore | TOp::Ustore) {
                    log.clear();
                }
                continue;
            };
            if !m.store && !(pass == 1 && inv[k]) {
                for (e, pre) in log.iter().rev().take(PREDICT_SCAN) {
                    if pass == 1
                        && *pre
                        && !(inv_ref(e.a) && (e.class == opt_mem::Class::Hdr || inv_ref(e.b)))
                    {
                        continue;
                    }
                    match opt_mem::alias(ir, &m, e) {
                        opt_mem::Alias::Must => {
                            if e.store {
                                fwd += 1;
                            } else {
                                cse += 1;
                            }
                            break;
                        }
                        opt_mem::Alias::May if e.store && !uvsep(e, &m) => break,
                        _ => {}
                    }
                }
            }
            log.push((m, pass == 0));
        }
    }
    (hoisted, fwd, cse)
}

/// The generic result of both layouts.
struct Out {
    ir: TraceIr,
    snap_step: Vec<u32>,
    entry_snap: Option<u32>,
    writeback: Vec<SnapEntry>,
    stats: Stats,
    /// H1: the snapshots keep their numbers ([`run_fwd`]): [`cleanup`] drops none of them.
    keep_all: bool,
    /// Section 135C.1 (`LOOP4`): the order the copies made the snapshots in ([`Em::snap_order`]; `None`: index order); the constants are the
    /// recording's and are renumbered by first use at the end.
    snap_order: Option<Vec<u32>>,
    /// Section 151A.2 (`dse`): [`cleanup`] drops the stores [`opt_mem::dse_dead_stores`] finds.
    dse: bool,
}

fn transform(
    rec: &mut Recorded,
    opts: &TraceOpts,
    peel: bool,
    keep_snaps: bool,
) -> Result<(), Gave> {
    // Section 131B.2 (`hdrbar` bit 4): the worth rule of bit 3 decided only after the peel was built (deltablue built five peels and threw
    // them away); with bit 4 the decline is decided before, without building: the head declined before (`TraceOpts::nopeel`), the iteration is
    // longer than `HDRBAR_PEEL_MAX` (raytrace's 518-instruction peel at a head entered 34 times), or the predicted reuse is well below the
    // rule's tenth (below 7 %: the prediction is close, not exact; between 7 and 10 % the peel is built and the rule decides as before)
    if peel
        && opts.hdrbar & 24 == 24
        && rec
            .ir
            .ins
            .iter()
            .any(|i| !opt_mem::header_safe_ins(i, opts.hdrlib))
        && !mutants::active("hdrbar_predict_never")
        // (MUTANT `hdrbar_worth_any`: no peel is declined, before or after it is built)
        && !mutants::active("hdrbar_worth_any")
        && !hdrbar_small(rec, opts)
    {
        let n = rec.ir.ins.len();
        let why = if opts.nopeel {
            HDRBAR_REMEMBERED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Some("declined before at this head".to_string())
        } else if n > HDRBAR_PEEL_MAX {
            Some(format!("{n} instructions"))
        } else {
            let (h, f, c) = predict_reuse(rec, opts.hdrlib, opts.uvsep & 1 != 0);
            ((h + f + c) * 100 < n * 7).then(|| format!("predicted reuse {} of {n}", h + f + c))
        };
        if let Some(w) = why {
            HDRBAR_DECLINED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            HDRBAR_PREDICTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            DECLINED.with(|c| c.set(true));
            return up(format!("hdrbar: peel across barriers not built: {w}"));
        }
    }
    let out = if peel {
        // The retries drop one feature at a time: `nidx` (N1b: the induction value was not updated as planned, or no registers for it); with `ivreduce2` on, the
        // complemented indexes that its policy rejects (`aidx2`) go and `nidx` comes back (the loop as without `ivreduce2`).
        let mut cur = opts.clone();
        // Section 197BF (`peelshare`): the pre-roll of a build, kept for the retries that agree in `aidx` / `aidx2`
        let mut share: Option<SharedPre<'_>> = None;
        let mut retried = false;
        let o = loop {
            let r = peel_loop_c(rec, &cur, &mut share);
            #[cfg(feature = "jit-knobs")]
            if let Err(Gave::Up(m)) = &r {
                if std::env::var_os("RUSTYNAIL_JIT_PEELABORT_LOG").is_some() {
                    eprintln!(
                        "[peel] {} ins: build (nidx {}, ivreduce2 {}) failed: {m}",
                        rec.ir.ins.len(),
                        cur.nidx,
                        cur.ivreduce2
                    );
                }
            }
            match r {
                Err(Gave::Up(m)) if cur.ivreduce2 != 0 && m.starts_with("aidx2") => {
                    cur.ivreduce2 = 0;
                    cur.nidx = opts.nidx;
                    retried = true;
                }
                Err(Gave::Up(m)) if cur.nidx != 0 && m.starts_with("nidx") => {
                    cur.nidx = 0;
                    retried = true;
                }
                r => break r?,
            }
        };
        if retried {
            PEEL_AB[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // Section 154G (`ivreduce`): the loop variable's register goes only when nothing else of the body reads it; when it stays (a store through the
        // index, a body that uses it) the carried negated index is one more induction value for nothing: the loop is built again without the rewrite and
        // the one with fewer PHIs is kept (`array_rec`: +10 % instructions without this rule)
        if o.stats.ivr && !mutants::active("ivr_keep_always") {
            let mut o2 = opts.clone();
            o2.ivreduce = 0;
            let phis = |o: &Out| o.ir.ins.iter().filter(|i| i.op == TOp::Phi).count();
            match peel_loop_c(rec, &o2, &mut None) {
                Ok(o0) if phis(&o) >= phis(&o0) => o0,
                _ => o,
            }
        } else {
            o
        }
    } else {
        roll(rec, opts, keep_snaps)?
    };
    NOTE_STATS.with(|c| c.set(Some((peel, out.stats))));
    if out.stats.barriers > 0 {
        // Section 124B.3 (`hdrbar` bit 3, value 8): a peel across barriers is kept only when the body reuses at least a tenth of the recorded
        // instructions (hoisted, forwarded or merged loads); otherwise the recorded rolled trace is kept, as without the knob (the pre-roll
        // doubles the code and the compile, and its exits change the formation: deltablue's peels reuse 2.5-7.5 %, havlak's 13-14 %)
        let reused = out.stats.hoisted + out.stats.forwarded + out.stats.load_cse;
        if peel
            && opts.hdrbar & 8 != 0
            && reused * 10 < rec.ir.ins.len()
            && !hdrbar_small(rec, opts)
            && !mutants::active("hdrbar_worth_any")
        {
            HDRBAR_DECLINED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            DECLINED.with(|c| c.set(true));
            return up(format!(
                "hdrbar: peel across barriers reuses {reused} of {} instructions",
                rec.ir.ins.len()
            ));
        }
        HDRBAR_TRACES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    if peel {
        super::sink::PEELED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        super::sink::PHIS.fetch_add(out.stats.phis as u64, std::sync::atomic::Ordering::Relaxed);
    }
    rec.ir = out.ir;
    rec.snap_step = out.snap_step;
    rec.entry_snap = out.entry_snap;
    rec.writeback = out.writeback;
    Ok(())
}

/// Emits one iteration through the pre-roll machinery (shared by both layouts).
fn emit_preroll(em: &mut Em<'_>) -> Result<(), Gave> {
    // snapshot 0 first: POLL and BUDGET use it
    for n in 0..em.src.ins.len() {
        em.copy_one(n)?;
    }
    em.flush_ctl_eq()?;
    // the loop state: the final value of every slot the iteration wrote
    for e in &em.rec.writeback {
        let r = em.operand(e.r);
        em.loop_state.insert(e.slot, (r, e.flags));
    }
    Ok(())
}

/// Layout 1: the rolled trace with intra-iteration forwarding (`-loop` with `-fwd`).
fn roll(rec: &Recorded, opts: &TraceOpts, keep_snaps: bool) -> Result<Out, Gave> {
    let mut em = Em::new(rec, opts);
    em.keep_snaps = keep_snaps;
    emit_preroll(&mut em)?;
    if keep_snaps {
        // (section 53: the loop below with one buffer for the renamed entries and the frame links found by a running offset)
        let mut buf: Vec<SnapEntry> = Vec::new();
        let mut foff = 0usize;
        for old in 0..rec.ir.snaps.len() as u32 {
            let sn = rec.ir.snaps[old as usize];
            buf.clear();
            for e in rec.ir.snap_entries(old) {
                buf.push(SnapEntry {
                    r: em.operand(e.r),
                    ..*e
                });
            }
            let nf = usize::from(sn.nframes);
            let links = &rec.ir.frames[foff..foff + nf];
            // (MUTANT `fwdsnap_frame_stale`: the running offset stays: later snapshots get the frame links of an earlier one)
            if !mutants::active("fwdsnap_frame_stale") {
                foff += nf;
            }
            let n = em.new_snap_buf(sn, &mut buf, links, rec.snap_step[old as usize])?;
            if n != old {
                return up("snapshot numbering moved");
            }
        }
        em.entry_snap_out = rec.entry_snap;
    }
    let wb: Vec<SnapEntry> = em
        .loop_state
        .iter()
        .map(|(&slot, &(r, flags))| SnapEntry { slot, r, flags })
        .collect();
    let mut ir = std::mem::take(&mut em.b.ir);
    ir.counts = rec.ir.counts.clone();
    let mut o = Out {
        ir,
        snap_step: std::mem::take(&mut em.snap_step),
        entry_snap: em.entry_snap_out,
        writeback: wb,
        stats: em.stats,
        keep_all: keep_snaps,
        snap_order: None,
        dse: false,
    };
    em.recycle();
    cleanup(&mut o)?;
    Ok(o)
}

/// Section 197BF (`peelshare`): the state of a peel build right after its pre-roll, for the retries of [`transform`] whose pre-roll is the same: it
/// depends on `aidx` / `aidx2` (the pre-roll's `AREF`s) and not on `nidx` (read in the body and in `plan_nidx` only).
struct SharedPre<'a> {
    aidx: bool,
    aidx2: i64,
    /// The `nidx` option of the build that made it (a build that wants `nidx` needs one made with it: `Em::new` clears the flag under `hdrbar`).
    nidx_opt: bool,
    em: Em<'a>,
}

/// Section 197BF: loops whose recording has fewer instructions than this do not keep a pre-roll for a retry (the copy costs more than the rare retry saves).
const SHARE_MIN_INS: usize = 40;

/// Section 197BF (statistics, process wide): `[pre-rolls shared, builds stopped early, early stops verified, early stops contradicted, loops built after a retry]`.
pub static PEEL_AB: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Section 197BF (`peelabort`): the monotone lower bound of the register-pressure checks of [`peel_loop_c`], kept while the body is copied.
///
/// `U` = the pre-roll refs of general type, not constants, that an instruction of the body emitted so far takes as operand or a body snapshot names. Every one of them ends in the
/// final `used` set of the PHI analysis, and there it is a PHI (counted by `held` when general) or a loop invariant (counted when general and not a
/// constant): `held >= |U|`, and `U` only grows (the body is appended to, an emitted instruction keeps its operands). `free` is the pool minus the
/// clobbers of the instructions emitted so far: it only shrinks as instructions are appended and an emitted instruction keeps its clobbers (they read
/// the op, the `HREFV` mode bits and the constant-ness of a shift count). So `|U| + 2 > free` at any point of the copy implies `held + 2 > free_final`.
struct Probe {
    next: usize,
    snap_next: usize,
    mask: u16,
    /// `U` as a bit set over the pre-roll refs (`ref - REF_BIAS`) and its size.
    bits: Vec<u64>,
    count: usize,
    seen_len: usize,
}

impl Probe {
    fn new(em: &Em<'_>, membudget: bool) -> Probe {
        let mut mask = super::ra::gpr_pool(membudget);
        let ir = &em.b.ir;
        for i in &ir.ins {
            mask &= !super::ra::op_clobbers(i, ir).gpr;
        }
        Probe {
            next: ir.ins.len(),
            snap_next: 0,
            mask,
            bits: vec![0; ir.ins.len() / 64 + 2],
            count: 0,
            seen_len: usize::MAX,
        }
    }

    /// Looks at the instructions emitted since the last call; `Some(message)`: the pressure check of the late test is certain to fail with it.
    fn step(&mut self, em: &Em<'_>) -> Option<&'static str> {
        // (MUTANT `peelabort_never`: the bound is never tested)
        if mutants::active("peelabort_never") {
            return None;
        }
        let ir = &em.b.ir;
        let lr = em.loop_ref;
        let third_stale = mutants::active("hdrlib_third_stale");
        let (bits, count) = (&mut self.bits, &mut self.count);
        let mut take = |r: Ref| {
            if TraceIr::is_ins(r) && r < lr {
                let x = ir.at(r);
                if !matches!(x.t, Ty::Num)
                    && !matches!(x.op, TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr)
                {
                    let k = usize::from(r - REF_BIAS);
                    let (w, m) = (k >> 6, 1u64 << (k & 63));
                    if bits[w] & m == 0 {
                        bits[w] |= m;
                        *count += 1;
                    }
                }
            }
        };
        for ins in &ir.ins[self.next..] {
            self.mask &= !super::ra::op_clobbers(ins, ir).gpr;
            let (ra, rb) = ins.op.ref_operands();
            if ra {
                take(ins.a);
            }
            if rb {
                take(ins.b);
            }
            if let Some(t) = ins.third() {
                if !third_stale {
                    take(t);
                }
            }
        }
        self.next = ir.ins.len();
        // the entries of the body's snapshots are uses of the PHI analysis too; the entries naming a planned induction value are left out: `reduce_iv_snaps`
        // may rename them (the only change a snapshot map undergoes before the check)
        for &sn in &em.body_snaps[self.snap_next..] {
            for e in ir.snap_entries(sn) {
                if !em.nidx_plan.contains_key(&e.r) {
                    take(e.r);
                }
            }
        }
        self.snap_next = em.body_snaps.len();
        let key = self.count * 2 + usize::from(!em.nidx_used.is_empty());
        if key == self.seen_len && !em.aidx_used {
            return None;
        }
        self.seen_len = key;
        let free = self.mask.count_ones() as usize;
        // (MUTANT `peelabort_one_more`: the bound counts one value more than the body names)
        let held = self.count + usize::from(mutants::active("peelabort_one_more"));
        // (MUTANT `peelabort_nidx_empty`: the `nidx` check is tested before any `nidx` access: the late check does not exist then)
        let nidx_used = !em.nidx_used.is_empty() || mutants::active("peelabort_nidx_empty");
        let aidx2 = (em.aidx2 >= 0 && em.aidx_used).then_some(em.aidx2 as usize);
        let nidx_open = em.nidx && !em.nidx_plan.is_empty();
        pressure_certain(held, free, nidx_used, aidx2, nidx_open)
    }
}

/// Section 197BF (`peelabort`): the register-pressure checks of [`peel_loop_in`] on a lower bound `held` of the general values the loop holds and an upper
/// bound `free` of the registers it has: `nidx_used`: a body access used a negated index (check 1: `held + 2 > free`); `aidx2`: the slack of the complemented
/// indexes when the policy applies (check 2: `held + slack > free`), only decided early where no `nidx` access can come (`!nidx_open`): otherwise the late
/// order (`nidx` first) could name the other failure, and the retry differs.
fn pressure_certain(
    held: usize,
    free: usize,
    nidx_used: bool,
    aidx2: Option<usize>,
    nidx_open: bool,
) -> Option<&'static str> {
    if nidx_used && held + 2 > free {
        return Some("nidx: register pressure");
    }
    if let Some(slack) = aidx2 {
        if !nidx_open && held + slack > free {
            return Some("aidx2: register pressure");
        }
    }
    None
}

/// Section 197BF (`peelabort`): the recordings up to this many IR instructions / snapshots may stop a doomed build early. The copy errors that depend on the
/// feature set (`TooLong`: [`MAX_INS`] 4000 instructions, [`MAX_SNAPS`] 500 snapshots) cannot occur in a build of such a recording: a build is a pre-roll and a
/// body, each of about one instruction per source instruction (plus the few guards of the bounds hoist, the equality guards of the control variables and the
/// negated indexes) and at most one snapshot per source snapshot (a copy memoises them, `snap_memo_d`) plus a few of its own; the limits leave room for four
/// instructions per source instruction in each of the two copies and for two snapshots per source snapshot in all.
const PEELABORT_MAX_INS: usize = 700;
/// Section 197BF (`peelabort`): smaller recordings do not watch their builds (a build costs less than the watching: fmt_s 32 IR +4 K instructions for one loop).
const PEELABORT_MIN_INS: usize = 60;
const PEELABORT_MAX_SNAPS: usize = 200;

/// Section 197BF (`peelabort`): may a build of `rec` stop early? The late checks of [`peel_loop_in`] that come before the pressure check and end the whole
/// loop pass instead of asking for another feature set are the PHI count (see the section: the one condition that is not excluded), the worth rule of
/// `hdrbar` (excluded here: it only exists when the recording has an op that is not header-safe) and the copy errors of the rest of the body (excluded
/// by the size limits above).
fn probe_allowed(rec: &Recorded, opts: &TraceOpts) -> bool {
    abort_allowed(rec.ir.ins.len(), rec.ir.snaps.len(), opts.hdrbar, || {
        rec.ir
            .ins
            .iter()
            .any(|i| !opt_mem::header_safe_ins(i, opts.hdrlib))
    })
}

/// [`probe_allowed`] on the numbers: the sizes of the recording, the `hdrbar` knob and (asked only when the worth rule is on) whether the recording has an op that is
/// not header-safe.
fn abort_allowed(
    ins: usize,
    snaps: usize,
    hdrbar: u32,
    has_barrier_op: impl FnOnce() -> bool,
) -> bool {
    (PEELABORT_MIN_INS..=PEELABORT_MAX_INS).contains(&ins)
        && snaps <= PEELABORT_MAX_SNAPS
        && (hdrbar & 24 != 24 || !has_barrier_op())
}

/// Layout 2: pre-roll, `LOOP`, PHIs, body.
#[allow(dead_code)]
fn peel_loop(rec: &Recorded, opts: &TraceOpts) -> Result<Out, Gave> {
    peel_loop_c(rec, opts, &mut None)
}

/// [`peel_loop`] with the retry state of [`transform`] (section 197BF): `share` holds the pre-roll of the build before (`peelshare`), and with
/// `peelabort` a build stops as soon as its register-pressure failure is certain ([`Probe`]; `peelabort = 2`: it is finished and the late outcome is
/// checked against the prediction).
fn peel_loop_c<'a>(
    rec: &'a Recorded,
    opts: &TraceOpts,
    share: &mut Option<SharedPre<'a>>,
) -> Result<Out, Gave> {
    let mut pred: Option<&'static str> = None;
    let r = peel_loop_in(rec, opts, share, &mut pred);
    if let Some(m) = pred {
        let same = matches!(&r, Err(Gave::Up(x)) if x == m);
        PEEL_AB[if same { 2 } else { 3 }].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !same && std::env::var_os("RUSTYNAIL_JIT_PEELABORT_LOG").is_some() {
            eprintln!(
                "[peelabort] predicted `{m}`, late outcome {:?}",
                r.as_ref().err()
            );
        }
    }
    r
}

fn peel_loop_in<'a>(
    rec: &'a Recorded,
    opts: &TraceOpts,
    share: &mut Option<SharedPre<'a>>,
    pred: &mut Option<&'static str>,
) -> Result<Out, Gave> {
    let mut pt = super::phase::now();
    // (section 113C: the parts of the pass: set-up, pre-roll, body, PHIs and relayout, cleanup and check)
    let mut part = |k: usize| {
        let t = super::phase::now();
        PEEL_T[k].fetch_add(t.wrapping_sub(pt), std::sync::atomic::Ordering::Relaxed);
        pt = t;
    };
    let want_aidx = opts.aidx != 0 || opts.ivreduce2 != 0;
    let want_aidx2 = if opts.aidx == 0 && opts.ivreduce2 != 0 {
        i64::from(opts.ivreduce2) - 1
    } else {
        -1
    };
    let reuse = opts.peelshare != 0
        && share.as_ref().is_some_and(|s| {
            // (MUTANT `peelshare_aidx_any`: the pre-roll is shared across another `aidx` setting)
            (s.aidx == want_aidx && s.aidx2 == want_aidx2 || mutants::active("peelshare_aidx_any"))
                && (opts.nidx == 0 || s.nidx_opt)
        });
    let mut em;
    if reuse {
        // Section 197BF (`peelshare`): the pre-roll of the build before, which the dropped feature did not touch
        let s = share.as_ref().unwrap();
        em = s.em.clone();
        // (`Em::new` leaves `nidx` off under `hdrbar` barriers: the stored flag is that decision when the stored build wanted it)
        // (MUTANT `peelshare_nidx_leak`: the flag of the build before stays)
        if !mutants::active("peelshare_nidx_leak") {
            em.nidx = em.nidx && opts.nidx != 0;
        }
        PEEL_AB[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        part(0);
        part(1);
    } else {
        em = Em::new(rec, opts);
        em.peeling = true;
        em.ctl_pair = ctl_pairs(rec);
        // (section 135C.1: a recording whose snapshots the pre-roll would prune is copied: the recorder pruned a forwarded one)
        if rec.ir.rfwd || rec.ir.prune.is_none() {
            em.adopt_src();
        }
        part(0);
        emit_preroll(&mut em)?;
        part(1);
        // a build that may be retried keeps its pre-roll (a build without `nidx` and `ivreduce2` has no retry)
        if opts.peelshare != 0
            && (opts.nidx != 0 || opts.ivreduce2 != 0)
            && rec.ir.ins.len() >= SHARE_MIN_INS
        {
            *share = Some(SharedPre {
                aidx: want_aidx,
                aidx2: want_aidx2,
                nidx_opt: opts.nidx != 0,
                em: em.clone(),
            });
        }
    }
    // TR3b (`+wb`): a slot the iteration writes and the next one never reads (no `SLOAD` of it) is stored at the end of the
    // pre-roll and of the body instead of being carried: no PHI, no entry in `S_H` or in the body's snapshots (the stack
    // holds the value, as in the interpreter)
    let mut stored: Vec<(u16, Ref)> = Vec::new();
    if opts.wb {
        let mut loaded_mask = [0u64; 4];
        let mut loaded_hi: Vec<u16> = Vec::new();
        for i in &rec.ir.ins {
            if i.op == TOp::Sload {
                if i.a < 256 {
                    loaded_mask[(i.a >> 6) as usize] |= 1u64 << (i.a & 63);
                } else {
                    loaded_hi.push(i.a);
                }
            }
        }
        for e in &rec.writeback {
            let is_loaded = if e.slot < 256 {
                (loaded_mask[(e.slot >> 6) as usize] & (1u64 << (e.slot & 63))) != 0
            } else {
                loaded_hi.contains(&e.slot)
            };
            if !is_loaded || mutants::active("wb_loaded_slot_stored") {
                let r = em.operand(e.r);
                em.b.emit_raw(Ins {
                    op: TOp::Sstore,
                    t: Ty::Nil,
                    flags: 0,
                    a: r,
                    b: NOREF,
                    prev: NOREF,
                    aux: u32::from(e.slot),
                })?;
                em.loop_state.remove(&e.slot);
                stored.push((e.slot, e.r));
            }
        }
        super::sink::WB_STORES.fetch_add(stored.len() as u64, std::sync::atomic::Ordering::Relaxed);
    }
    if em.bhoist {
        em.plan_bhoist()?;
    }
    em.plan_tabsep()?;
    if em.nidx {
        em.plan_nidx()?;
    }
    if em.tbarhoist && !mutants::any_active() && rec.ir.ins.iter().all(|x| is_gc_free_op(x.op)) {
        for x in &rec.ir.ins {
            if x.op == TOp::Tbar && x.aux == 0 && x.a != NOREF {
                let pre_t = if x.a < REF_BIAS {
                    em.operand(x.a)
                } else {
                    em.sub[usize::from(x.a - REF_BIAS)]
                };
                if pre_t != NOREF
                    && em.is_pre_invariant(pre_t)
                    && em.b.ir.ty_of(pre_t) == Ty::Tab
                    && !em.hoisted_tbars.contains(&pre_t)
                {
                    em.b.emit_raw(Ins {
                        op: TOp::Tbar,
                        t: Ty::I64,
                        flags: 0,
                        a: pre_t,
                        b: pre_t,
                        prev: NOREF,
                        aux: 2,
                    })?;
                    em.hoisted_tbars.push(pre_t);
                }
            }
        }
    }
    let pre_end = em.b.ir.ins.len();
    std::mem::swap(&mut em.pre_sub, &mut em.sub);
    let loop_ref = em.b.loop_marker()?;
    em.loop_ref = loop_ref;
    // the body: POLL and BUDGET at the loop top on S_H, then the copy
    em.body = true;
    if !mutants::active("tbardedupe_across_poll") {
        em.tbar_seen.clear();
    }
    em.fresh.clear();
    let mut sep_done = std::mem::take(&mut em.sep_done);
    sep_done.retain(|&(a, b)| em.is_pre_invariant(a) && em.is_pre_invariant(b));
    em.sep_done = sep_done;
    em.snap_memo_d.fill(u32::MAX);
    em.sub.clear();
    em.sub.resize(rec.ir.ins.len(), NOREF);
    let sh = em.s_h(false)?;
    for k in [0usize, 1] {
        let i = rec.ir.ins[k];
        em.b.emit_raw(Ins {
            aux: guard_aux(sh, aux_bits(i.aux)),
            prev: NOREF,
            ..i
        })?;
    }
    // (a build with neither a planned induction value nor the `aidx2` policy has no pressure check to fail)
    let mut probe = (opts.peelabort != 0
        && (!em.nidx_plan.is_empty() || em.aidx2 >= 0)
        && probe_allowed(rec, opts))
    .then(|| Probe::new(&em, opts.membudget));
    for n in 0..rec.ir.ins.len() {
        em.copy_one(n)?;
        if let (Some(p), None) = (probe.as_mut(), *pred) {
            if let Some(m) = p.step(&em) {
                if opts.peelabort == 1 {
                    PEEL_AB[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return up(m);
                }
                *pred = Some(m);
            }
        }
    }
    em.emit_nidx_updates()?;
    em.mark_noidx();
    em.reduce_iv_snaps();
    for &(slot, r) in &stored {
        let a = em.operand(r);
        em.b.emit_raw(Ins {
            op: TOp::Sstore,
            t: Ty::Nil,
            flags: 0,
            a,
            b: NOREF,
            prev: NOREF,
            aux: u32::from(slot),
        })?;
    }
    let loop_idx = usize::from(loop_ref - REF_BIAS);
    debug_assert_eq!(loop_idx, pre_end);
    part(2);

    // ---- PHIs: every pre-roll ref the body uses whose body copy differs from it ----
    //
    // `bval(e)` is the body copy of the *first creator* of the pre-roll ref `e`, not of the `src` ref the body use came
    // from. They can differ only when several `src` refs share one pre-roll ref (fold, CSE, load CSE, forwarding), and
    // then the body copy of each of them is that same body ref: every such merge in the pre-roll is derived
    // symbolically from the opaque live-in `SLOAD`s (and the memory log), so it holds for *any* values of the live-ins,
    // in particular for the body copy's, where the same derivation runs again on the substituted operands and merges
    // the same refs (or gives a value that is equal by the same argument). A merge that depended on a pre-roll fact
    // that is not true of every iteration (a constant observed at record time, the identity of two live-ins) would
    // break this; the recorder turns such observations into guards on the trace (`EQ step, k`), and a guard is an
    // instruction, not a fold input. See docs/JIT_TRACE_REF.md "P7b decisions".
    let bval = |em: &Em<'_>, e: Ref| -> Ref {
        if let Some(&r) = em.nidx_back.get(&e) {
            return r;
        }
        match em.creator_of(e) {
            Some(n) => em.sub[n],
            None => e,
        }
    };
    let is_pre = |r: Ref| TraceIr::is_ins(r) && r < loop_ref;
    let mut used: Vec<Ref> = Vec::new();
    {
        let ir = &em.b.ir;
        for ins in &ir.ins[loop_idx + 1..] {
            let (ra, rb) = ins.op.ref_operands();
            if ra && is_pre(ins.a) {
                used.push(ins.a);
            }
            if rb && is_pre(ins.b) {
                used.push(ins.b);
            }
            // BUNDLE-1: the third operand (`LIB random`, a three-way `CONCAT`) is a use like the others
            if let Some(t) = ins.third() {
                if is_pre(t) && !mutants::active("hdrlib_third_stale") {
                    used.push(t);
                }
            }
        }
        for &s in &em.body_snaps {
            for e in ir.snap_entries(s) {
                if is_pre(e.r) {
                    used.push(e.r);
                }
            }
        }
    }
    let mut seen_state = vec![0u8; loop_idx];
    let mut phis: Vec<Ref> = Vec::new();
    let mut invariant_used: HashSet<Ref> = HashSet::default();
    let skip_nonslot = mutants::active("nonslot_phi_skip");
    let slot_vals: HashSet<Ref> = if skip_nonslot {
        em.loop_state.values().map(|&(r, _)| r).collect()
    } else {
        HashSet::default()
    };
    let mut work = used;
    while let Some(e) = work.pop() {
        let idx = usize::from(e - REF_BIAS);
        if seen_state[idx] != 0 {
            continue;
        }
        let be = bval(&em, e);
        if be == e {
            seen_state[idx] = 2;
            invariant_used.insert(e);
            continue;
        }
        if skip_nonslot
            && !slot_vals.contains(&e)
            && em
                .creator_of(e)
                .is_some_and(|n| em.src.ins[n].op != TOp::Sload)
        {
            // MUTANT: no PHI for a forwarded / CSE'd value that is not a slot
            seen_state[idx] = 2;
            invariant_used.insert(e);
            continue;
        }
        seen_state[idx] = 1;
        phis.push(e);
        if is_pre(be) {
            work.push(be);
        }
    }
    if phis.len() > MAX_PHI {
        return up("more than 64 phis");
    }
    // Section 131B.2 (`hdrbar` bit 4): the worth rule of `transform` (bit 3) as soon as its three terms are known, before the relayout, the PHIs
    // and the cleanup (about a third of the peel's cost): the same decision, the same counts
    if opts.hdrbar & 24 == 24 && em.stats.barriers > 0 && !mutants::active("hdrbar_predict_never") {
        let hoisted = invariant_used
            .iter()
            .filter(|&&e| {
                TraceIr::is_ins(e)
                    && !matches!(
                        em.b.ir.at(e).op,
                        TOp::Sload | TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr
                    )
            })
            .count();
        let reused = hoisted + em.stats.forwarded + em.stats.load_cse;
        if reused * 10 < rec.ir.ins.len()
            && !hdrbar_small(rec, opts)
            && !mutants::active("hdrbar_worth_any")
        {
            HDRBAR_DECLINED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            DECLINED.with(|c| c.set(true));
            return up(format!(
                "hdrbar: peel across barriers reuses {reused} of {} instructions (before the relayout)",
                rec.ir.ins.len()
            ));
        }
    }
    // N1b: one more carried general value only where the allocator has a register for it (spills cost a store and a load per iteration: 5.4 `awfy/bounce`
    // +2.7 % instructions, `spectral_norm` (an integer division takes `V8`) +4.7 %): the PHIs and the loop-invariant values of the body that live in general
    // registers, with the carried negated index among them, and two registers of slack (5.4 `spectral_norm`: 6 held of 7 lose, `matmul`'s 6 would win but is not worth the risk)
    let aidx_policy = em.aidx2 >= 0 && em.aidx_used;
    if !em.nidx_used.is_empty() || aidx_policy {
        let ir = &em.b.ir;
        let general = |r: &Ref| !matches!(ir.at(*r).t, Ty::Num);
        let held = phis.iter().filter(|r| general(r)).count()
            + invariant_used
                .iter()
                .filter(|&&r| {
                    TraceIr::is_ins(r)
                        && general(&r)
                        && !matches!(ir.at(r).op, TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr)
                })
                .count();
        let free = super::ra::free_gprs(ir, opts.membudget) as usize;
        if !em.nidx_used.is_empty() && held + 2 > free {
            return up("nidx: register pressure");
        }
        // Section 154G stage 2: the complemented indexes are carried / hoisted values: `ivreduce2 - 1` registers of slack
        if aidx_policy && held + em.aidx2 as usize > free {
            return up("aidx2: register pressure");
        }
        // (a complemented index used once in the body and made there costs what the `mov; neg` of the access did: no gain, and the extra value
        // can cost a move: `spectral_norm` +2 %)
        if aidx_policy
            && !em
                .aidx_uses
                .iter()
                .any(|(&n, &k)| n < em.loop_ref || k >= 2)
            && !mutants::active("ivr2_single_ok")
        {
            return up("aidx2: no sharing");
        }
    }
    // deterministic order: by pre-roll ref
    let mut order: Vec<Ref> = phis;
    order.sort_unstable();
    let nphi = order.len();

    // Section 135C.1 (`LOOP4`): the relayout, the dead snapshots and instructions and the renumbering in one pass ([`layout_once`]); a loop
    // that may carry a sunk table (a table `PHI` of two `TNEW`s: [`sink_phi`]) is laid out by the steps below
    if em.adopt {
        let sinkable = opts.sinkphi != 0
            && opts.hdrbar != 0
            && order.iter().any(|&e| {
                let be = bval(&em, e);
                TraceIr::is_ins(be)
                    && em.b.ir.at(e).op == TOp::Tnew
                    && em.b.ir.at(be).op == TOp::Tnew
            });
        if !sinkable {
            let bvs: Vec<Ref> = order.iter().map(|&e| bval(&em, e)).collect();
            for (&e, &be) in order.iter().zip(&bvs) {
                let t = em.b.ir.ty_of(e);
                let tb = em.b.ir.ty_of(be);
                if t != tb {
                    return up(format!("phi type mismatch {t:?} / {tb:?}"));
                }
            }
            if em.b.ir.ins.len() + nphi > MAX_INS {
                return up("too long");
            }
            part(3);
            let mut o = layout_once(&mut em, rec, loop_ref, &order, &bvs, &invariant_used, true)?;
            // Section 151A.2 (`dse`): the relayout kept every store; the ones a later store overwrites unobserved go (and what only they used)
            if opts.dse != 0 {
                if let Some(dead) = opt_mem::dse_dead_stores_opt(&o.ir) {
                    o.dse = true;
                    cleanup_dead_ir_with(&mut o.ir, &mut o.writeback, &dead)?;
                }
            }
            if let Some(dead_y) = sr_neg_phi(&mut o.ir, &mut o.writeback) {
                let mut dead = vec![false; o.ir.ins.len()];
                dead[dead_y] = true;
                cleanup_dead_ir_with(&mut o.ir, &mut o.writeback, &dead)?;
            }
            part(4);
            if cfg!(debug_assertions) || opts.verify {
                check(&o.ir).map_err(|e| Gave::Up(format!("internal: {e}")))?;
            }
            part(5);
            em.recycle();
            PEEL_T[6].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Ok(o);
        }
    }
    let phi_ix: HashMap<Ref, usize> = order.iter().enumerate().map(|(i, &e)| (e, i)).collect();
    // ---- relayout: pre-roll, LOOP, PHIs, body (refs above LOOP shift by nphi; body uses of PHI'd refs name the PHI) ----
    let rename = |r: Ref| -> Ref {
        if r < REF_BIAS {
            return r;
        }
        if r < loop_ref {
            match phi_ix.get(&r) {
                Some(&p) => loop_ref + 1 + p as Ref,
                None => r,
            }
        } else if r == loop_ref {
            r
        } else {
            r + nphi as Ref
        }
    };
    let src_ins = std::mem::take(&mut em.b.ir.ins);
    let mut ins: Vec<Ins> = Vec::with_capacity(src_ins.len() + nphi);
    ins.extend_from_slice(&src_ins[..=loop_idx]);
    for &e in &order {
        let be = bval(&em, e);
        let t = em.b.ir.ty_of_with(&src_ins, e);
        let tb = ty_with(&em.b.ir, &src_ins, be);
        if t != tb {
            return up(format!("phi type mismatch {t:?} / {tb:?}"));
        }
        // MUTANT `hdrlib_sub_phi_stale`: the PHI of a string made by an allocating `LIB` takes the pre-loop value (not the body's)
        let stale = mutants::active("hdrlib_sub_phi_stale")
            && src_ins[usize::from(e - REF_BIAS)].op == TOp::Lib;
        ins.push(Ins {
            op: TOp::Phi,
            t,
            flags: F_PHI,
            a: e,
            b: if stale { e } else { rename(be) },
            prev: NOREF,
            aux: 0,
        });
    }
    for x in &src_ins[loop_idx + 1..] {
        let mut y = *x;
        let (ra, rb) = y.op.ref_operands();
        if ra {
            y.a = rename(y.a);
        }
        if rb {
            y.b = rename(y.b);
        }
        if let Some(t) = y.third() {
            if !mutants::active("hdrlib_third_stale") {
                y.aux = y.aux_with_third(rename(t));
            }
        }
        ins.push(y);
    }
    if ins.len() > MAX_INS {
        return up("too long");
    }
    // flags for the dump: invariant pre-roll refs the body uses, and the refs that carry PHIs
    let mut hoisted = 0;
    for &e in &invariant_used {
        let ix = usize::from(e - REF_BIAS);
        if !matches!(
            ins[ix].op,
            TOp::Sload | TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr
        ) {
            ins[ix].flags |= F_LOOPINV;
            hoisted += 1;
        }
    }
    for &e in &order {
        ins[usize::from(e - REF_BIAS)].flags |= F_PHI;
    }
    for &s in &em.body_snaps {
        let (st, n) = em.b.ir.snaps[s as usize].map;
        for k in st as usize..st as usize + usize::from(n) {
            let r = em.b.ir.snapmap[k].r;
            em.b.ir.snapmap[k].r = rename(r);
        }
    }
    let mut ir = std::mem::take(&mut em.b.ir);
    ir.ins = ins;
    ir.loop_at = Some(loop_ref);
    ir.hoisted = !em.hoisted_ult.is_empty();
    ir.counts = vec![rec.n, rec.n];
    let wb: Vec<SnapEntry> = em
        .loop_state
        .iter()
        .map(|(&slot, &(r, flags))| SnapEntry { slot, r, flags })
        .collect();
    let mut stats = em.stats;
    stats.phis = nphi;
    stats.hoisted = hoisted;
    let mut o = Out {
        ir,
        snap_step: std::mem::take(&mut em.snap_step),
        entry_snap: em.entry_snap_out,
        writeback: wb,
        stats,
        keep_all: false,
        snap_order: em.adopt.then(|| std::mem::take(&mut em.snap_order)),
        dse: opts.dse != 0,
    };
    em.recycle();
    // Section 111A.5 (`sinkphi`; MUTANT `sinkphi_never`: the knob is inert)
    if opts.sinkphi != 0 && opts.hdrbar != 0 && !mutants::active("sinkphi_never") {
        sink_phi(&mut o);
    }
    part(3);
    let adopted = o.snap_order.is_some();
    cleanup(&mut o)?;
    if adopted {
        // (section 135C.1: the constants of the recording that a copy no longer names are dropped, the others numbered by first use)
        canon_consts(&mut o.ir, &mut o.writeback);
        o.ir.kmemo_set(false);
    }
    part(4);
    // (section 113C, `LOOP3`: the well-formedness walk is a check of this pass, not a step of it: 0.3 M instructions per loop on cd
    // and nbody. It runs in debug builds and under `+verify`.)
    if cfg!(debug_assertions) || opts.verify {
        check(&o.ir).map_err(|e| Gave::Up(format!("internal: {e}")))?;
    }
    part(5);
    PEEL_T[6].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(o)
}

/// Section 135C.1: per-op facts of the layout loops in one table (one load where `ref_operands`, `third`, `is_root` and the constant ops
/// each matched on the op): `a` / `b` are refs, the op may have a third operand, the op is a root of [`cleanup`] (with `F_GUARD`, and but
/// for a pure `BYTE`), the op is a constant.
const OF_A: u8 = 1;
const OF_B: u8 = 2;
const OF_T: u8 = 4;
const OF_ROOT: u8 = 8;
const OF_K: u8 = 16;

const fn op_facts() -> [u8; TOp::COUNT] {
    let mut t = [0u8; TOp::COUNT];
    let mut i = 0;
    while i < TOp::COUNT {
        // SAFETY: `TOp` is `repr(u8)` with the discriminants `0..COUNT` (no explicit values).
        let op: TOp = unsafe { core::mem::transmute::<u8, TOp>(i as u8) };
        let (ra, rb) = op.ref_operands();
        let mut f = 0u8;
        if ra {
            f |= OF_A;
        }
        if rb {
            f |= OF_B;
        }
        if matches!(
            op,
            TOp::Tset | TOp::Concat | TOp::Lib | TOp::Aref | TOp::Hstore
        ) {
            f |= OF_T;
        }
        if matches!(
            op,
            TOp::Astore
                | TOp::Ustore
                | TOp::Hstore
                | TOp::Tbar
                | TOp::Atouch
                | TOp::Newref
                | TOp::Tnew
                | TOp::Tlen
                | TOp::Tset
                | TOp::Tvirt
                | TOp::Sstore
                | TOp::Tnext
                | TOp::Snew
                | TOp::Strto
                | TOp::Concat
                | TOp::Lib
                | TOp::Loop
                | TOp::Poll
                | TOp::Budget
                | TOp::Tailf
        ) {
            f |= OF_ROOT;
        }
        if matches!(op, TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr) {
            f |= OF_K;
        }
        t[i] = f;
        i += 1;
    }
    t
}

static OPF: [u8; TOp::COUNT] = op_facts();

/// Section 135C.1 (`LOOP4`): the reused arrays of [`layout_once`].
#[derive(Default)]
struct LoWs {
    rins: Vec<Ins>,
    live: Vec<u8>,
    newidx: Vec<Ref>,
    phi_of: Vec<u32>,
    inv: Vec<bool>,
    snapk: Vec<u8>,
    foff: Vec<u32>,
    new_of: Vec<u32>,
    kmap: Vec<Ref>,
}

thread_local! {
    static LO_WS: std::cell::RefCell<LoWs> = std::cell::RefCell::new(LoWs::default());
}

/// Section 135C.1 (`LOOP4`): the end of [`peel_loop`] in one pass: the trace laid out as pre-roll, `LOOP`, PHIs, body (the relayout of the old
/// steps), the snapshots no guard uses dropped (in the order the copies made them), the instructions nothing live uses dropped, every ref
/// numbered once and, with `canon`, the constants numbered by first use ([`canon_consts`]). The result is the old steps' (relayout,
/// [`cleanup`], `canon_consts`) exactly, also the CSE chains (`prev`): renumbered when an instruction was dropped, else as the relayout left
/// them. The relayout's numbering (`0..=l` the pre-roll and `LOOP`, `l + 1 + p` the PHI `p`, `x + nphi` the body instruction `x`) is written
/// once into a reused array; the dead instructions are found by backward sweeps over it (an operand precedes its user but for a PHI's body
/// value: a sweep that marks a later instruction is followed by another), which finds the same set as the old work list (what the roots
/// reach).
/// Strength-reduces `NEG(iv_phi)` inside a peeled loop body (where `iv_phi` is an integer `PHI`
/// stepped by a constant `ADD(iv_phi, c)`) into a parallel `PHI(NEG(init), ADD(neg_phi, -c))`.
/// Because `-(x + c) == (-x) + (-c)` in two's complement for all `i64`, this is exact and turns
/// `mov reg, iv; neg reg` on every iteration into a single independent `add/sub reg, -c`.
fn sr_neg_phi(ir: &mut TraceIr, wb: &mut [SnapEntry]) -> Option<usize> {
    let loop_ref = ir.loop_at?;
    let lp = usize::from(loop_ref - REF_BIAS);
    if lp >= ir.ins.len() || ir.ins[lp].op != TOp::Loop {
        return None;
    }
    let mut phi_end = lp + 1;
    while phi_end < ir.ins.len() && ir.ins[phi_end].op == TOp::Phi {
        phi_end += 1;
    }
    let nphi = phi_end - (lp + 1);
    if nphi == 0 || nphi > 3 || ir.ins.len() + 4 > MAX_INS {
        return None;
    }
    // Skip loops with helper calls or extra pointer/table-reloading pressure in the body
    // (an extra PHI can spill the loop counter on tight-GPR kernels like `matmul`).
    if ir.ins[phi_end..].iter().any(|i| {
        matches!(
            i.op,
            TOp::Tnew
                | TOp::Tset
                | TOp::Concat
                | TOp::Lib
                | TOp::Snew
                | TOp::Strto
                | TOp::Tnext
                | TOp::Fload
                | TOp::Atouch
                | TOp::Uload
                | TOp::Hload
                | TOp::Hstore
                | TOp::Bnot
        )
    }) {
        return None;
    }
    // Find first `NEG(phi)` in the body where `phi` is stepped by `ADD(phi, c)`.
    let mut cand: Option<(usize, Ref, Ref, i64)> = None;
    for y in phi_end..ir.ins.len() {
        let ins = ir.ins[y];
        if ins.op != TOp::Neg || ins.t != Ty::Int || ins.flags & F_GUARD != 0 {
            continue;
        }
        if !TraceIr::is_ins(ins.a) {
            continue;
        }
        let pi = usize::from(ins.a - REF_BIAS);
        if !(lp + 1..phi_end).contains(&pi) {
            continue;
        }
        let phi = ir.ins[pi];
        if phi.t != Ty::Int || !TraceIr::is_ins(phi.a) || !TraceIr::is_ins(phi.b) {
            continue;
        }
        let bi = usize::from(phi.b - REF_BIAS);
        if bi < phi_end || bi >= ir.ins.len() {
            continue;
        }
        let step = ir.ins[bi];
        if step.op != TOp::Add || step.t != Ty::Int || step.a != ins.a {
            continue;
        }
        let Some(c) = ir.as_int(step.b) else {
            continue;
        };
        if c == 0 {
            continue;
        }
        // Only apply when `NEG(phi)` is reused inside the body (e.g. `ALOAD` + `ASTORE` sharing
        // the same negated index), keeping single-use `ASTORE`-only loops untouched.
        let neg_ref = REF_BIAS + y as Ref;
        let uses_in_body = ir.ins[y + 1..]
            .iter()
            .filter(|x| {
                let (ra, rb) = x.op.ref_operands();
                (ra && x.a == neg_ref) || (rb && x.b == neg_ref) || x.third() == Some(neg_ref)
            })
            .count();
        if uses_in_body < 2 {
            continue;
        }
        cand = Some((y, phi.a, ins.a, c.wrapping_neg()));
        break;
    }
    let (neg_y, phi_init, _phi_ref, neg_step) = cand?;
    let old_neg_ref = REF_BIAS + neg_y as Ref;
    // Do not shift if any snapshot or writeback entry references `old_neg_ref`? Actually rewriting
    // them to the new `neg_phi` ref is exact because `neg_phi` holds the same `-iv` value at every
    // body snapshot! Still, skip if `old_neg_ref` is referenced in `pre-roll` (impossible since neg_y >= phi_end).
    let k_step = ir.konst(KVal::Int(neg_step));
    let ins_pre = 1usize;
    let new_lp = lp + ins_pre;
    let new_phi_pos = phi_end + ins_pre;
    let new_phi_ref = REF_BIAS + new_phi_pos as Ref;
    let shift = |r: Ref| -> Ref {
        if r == old_neg_ref {
            return new_phi_ref;
        }
        if !TraceIr::is_ins(r) {
            return r;
        }
        let x = usize::from(r - REF_BIAS);
        if x < lp {
            r
        } else if x < phi_end {
            r + ins_pre as Ref
        } else {
            r + (ins_pre + 1) as Ref
        }
    };
    // Build new instruction list: [0..lp], [NEG(phi_init)], [LOOP], [old phis], [new PHI], [body], [ADD(new_phi, -c)]
    let old_ins = std::mem::take(&mut ir.ins);
    let mut new_ins = Vec::with_capacity(old_ins.len() + ins_pre + 2);
    new_ins.extend_from_slice(&old_ins[..lp]);
    let neg_init_ref = REF_BIAS + new_ins.len() as Ref;
    new_ins.push(Ins {
        op: TOp::Neg,
        t: Ty::Int,
        flags: F_PHI,
        a: shift(phi_init),
        b: NOREF,
        prev: NOREF,
        aux: 0,
    });
    // LOOP
    new_ins.push(old_ins[lp]);
    // Existing PHIs (shifted; body value `b` shifts by `ins_pre + 1`).
    for mut p in old_ins[lp + 1..phi_end].iter().copied() {
        p.a = shift(p.a);
        p.b = shift(p.b);
        new_ins.push(p);
    }
    let neg_next_ref = REF_BIAS + (old_ins.len() + ins_pre + 1) as Ref;
    // New PHI for `-iv`.
    debug_assert_eq!(REF_BIAS + new_ins.len() as Ref, new_phi_ref);
    new_ins.push(Ins {
        op: TOp::Phi,
        t: Ty::Int,
        flags: F_PHI,
        a: neg_init_ref,
        b: neg_next_ref,
        prev: NOREF,
        aux: 0,
    });
    // Body instructions (shifted; `old_neg_ref` becomes `new_phi_ref`).
    for mut x in old_ins[phi_end..].iter().copied() {
        let (ra, rb) = x.op.ref_operands();
        if ra {
            x.a = shift(x.a);
        }
        if rb {
            x.b = shift(x.b);
        }
        if let Some(t) = x.third() {
            x.aux = x.aux_with_third(shift(t));
        }
        x.prev = NOREF;
        new_ins.push(x);
    }
    // Step for `-iv`: `ADD(new_phi_ref, -c)`.
    debug_assert_eq!(REF_BIAS + new_ins.len() as Ref, neg_next_ref);
    new_ins.push(Ins {
        op: TOp::Add,
        t: Ty::Int,
        flags: 0,
        a: new_phi_ref,
        b: k_step,
        prev: NOREF,
        aux: 0,
    });
    // Turn the dead `NEG` slot into a harmless `NOP` (actually `ADD` isn't a dead op — check `ir`
    // has no `prev` chains needed after `layout_once`; `new_neg_y` is unreferenced so `cleanup` or
    // `ra` skips it — wait: let's make sure `new_ins[new_neg_y]` is NOT a guard and `ra` ignores
    // dead pure ops).
    ir.ins = new_ins;
    ir.loop_at = Some(REF_BIAS + new_lp as Ref);
    for e in wb.iter_mut() {
        e.r = shift(e.r);
    }
    for e in &mut ir.snapmap {
        e.r = shift(e.r);
    }
    Some(neg_y + ins_pre + 1)
}

fn layout_once(
    em: &mut Em<'_>,
    rec: &Recorded,
    loop_ref: Ref,
    order: &[Ref],
    bvs: &[Ref],
    invariant_used: &HashSet<Ref>,
    canon: bool,
) -> Result<Out, Gave> {
    LO_WS.with(|w| {
        let mut w = w.borrow_mut();
        layout_once_in(&mut w, em, rec, loop_ref, order, bvs, invariant_used, canon)
    })
}

/// Section 135C.1: unchecked indexing of the arrays of [`layout_once_in`] (debug-asserted: every index is an instruction of the relayout,
/// a snapshot or a constant of the trace being laid out, below the length the set-up sized the array to).
macro_rules! lx {
    ($v:expr, $i:expr) => {{
        let i: usize = $i;
        debug_assert!(i < $v.len());
        // SAFETY: `i < len` (debug-asserted, see the macro).
        unsafe { *$v.get_unchecked(i) }
    }};
}
macro_rules! lx_mut {
    ($v:expr, $i:expr) => {{
        let i: usize = $i;
        debug_assert!(i < $v.len());
        // SAFETY: as `lx!`.
        unsafe { $v.get_unchecked_mut(i) }
    }};
}

#[allow(clippy::too_many_arguments)]
fn layout_once_in(
    w: &mut LoWs,
    em: &mut Em<'_>,
    rec: &Recorded,
    loop_ref: Ref,
    order: &[Ref],
    bvs: &[Ref],
    invariant_used: &HashSet<Ref>,
    canon: bool,
) -> Result<Out, Gave> {
    let l = usize::from(loop_ref - REF_BIAS);
    let nphi = order.len();
    let ir = &em.b.ir;
    let n = ir.ins.len();
    let m = n + nphi;
    let nsn = ir.snaps.len();
    let LoWs {
        rins,
        live,
        newidx,
        phi_of,
        inv,
        snapk,
        foff,
        new_of,
        kmap,
    } = w;
    phi_of.clear();
    phi_of.resize(l, u32::MAX);
    for (p, &e) in order.iter().enumerate() {
        *lx_mut!(phi_of, usize::from(e - REF_BIAS)) = p as u32;
    }
    let phi_of = &phi_of[..];
    let rl = |r: Ref| -> Ref {
        if r < REF_BIAS {
            return r;
        }
        let x = usize::from(r - REF_BIAS);
        if x < l {
            match lx!(phi_of, x) {
                u32::MAX => r,
                p => REF_BIAS + (l + 1 + p as usize) as Ref,
            }
        } else if x == l {
            r
        } else {
            r + nphi as Ref
        }
    };
    // snapshots: 1 = a pre-roll snapshot, 2 = a body snapshot (renamed), | 4 = used by a guard
    snapk.clear();
    snapk.resize(nsn, 1);
    for &s in &em.body_snaps {
        *lx_mut!(snapk, s as usize) = 2;
    }
    // ---- the relayout ----
    rins.clear();
    rins.reserve(m);
    rins.extend_from_slice(&ir.ins[..=l]);
    let stale_phi = mutants::active("hdrlib_sub_phi_stale");
    for (p, &e) in order.iter().enumerate() {
        let ei = lx!(ir.ins, usize::from(e - REF_BIAS));
        // MUTANT `hdrlib_sub_phi_stale`: the PHI of a string made by an allocating `LIB` takes the pre-loop value (not the body's)
        let stale = stale_phi && ei.op == TOp::Lib;
        rins.push(Ins {
            op: TOp::Phi,
            t: ei.t,
            flags: F_PHI,
            a: e,
            b: if stale { e } else { rl(bvs[p]) },
            prev: NOREF,
            aux: 0,
        });
    }
    let ren_third = !mutants::active("hdrlib_third_stale");
    for x in l + 1..n {
        let mut i = lx!(ir.ins, x);
        let f = lx!(OPF, i.op as usize);
        if f & OF_A != 0 {
            i.a = rl(i.a);
        }
        if f & OF_B != 0 {
            i.b = rl(i.b);
        }
        if f & OF_T != 0 && ren_third {
            if let Some(t) = i.third() {
                i.aux = i.aux_with_third(rl(t));
            }
        }
        rins.push(i);
    }
    // ---- the roots and the maps of the used snapshots (liveness: 0 dead, 1 live, 2 live with its operands marked) ----
    live.clear();
    live.resize(m, 0);
    for y in 0..m {
        let i = lx!(rins, y);
        let f = lx!(OPF, i.op as usize);
        if i.flags & F_GUARD == 0 {
            if f & OF_ROOT != 0 && !(i.op == TOp::Lib && i.flags & super::ir::F_PUREB != 0) {
                *lx_mut!(live, y) = 1;
            }
            continue;
        }
        if i.op == TOp::Lib && i.flags & super::ir::F_PUREB != 0 {
            continue;
        }
        *lx_mut!(live, y) = 1;
        let s = aux_snap(i.aux) as usize;
        if s >= nsn {
            return up("guard snapshot out of range");
        }
        // (every guard is a root: the old work list marked the map of every used snapshot)
        let k = lx!(snapk, s);
        if k & 4 == 0 {
            *lx_mut!(snapk, s) = k | 4;
            let (st, cnt) = ir.snaps[s].map;
            let es = &ir.snapmap[st as usize..st as usize + usize::from(cnt)];
            if k & 2 != 0 {
                for e in es {
                    let r = rl(e.r);
                    if r >= REF_BIAS && usize::from(r - REF_BIAS) < m {
                        *lx_mut!(live, usize::from(r - REF_BIAS)) |= 1;
                    }
                }
            } else {
                for e in es {
                    if e.r >= REF_BIAS && usize::from(e.r - REF_BIAS) < m {
                        *lx_mut!(live, usize::from(e.r - REF_BIAS)) |= 1;
                    }
                }
            }
        }
    }
    // the writeback: pre-roll refs (the relayout does not rename it)
    for &(r, _) in em.loop_state.values() {
        if r >= REF_BIAS && usize::from(r - REF_BIAS) < m {
            *lx_mut!(live, usize::from(r - REF_BIAS)) |= 1;
        }
    }
    let third_dead = mutants::active("cleanup_third_dead");
    loop {
        let mut again = false;
        for y in (0..m).rev() {
            if lx!(live, y) != 1 {
                continue;
            }
            *lx_mut!(live, y) = 2;
            let i = lx!(rins, y);
            let f = lx!(OPF, i.op as usize);
            if f & OF_K != 0 {
                continue;
            }
            let mut mk = |r: Ref| {
                if r >= REF_BIAS {
                    let z = usize::from(r - REF_BIAS);
                    if z < m && lx!(live, z) == 0 {
                        *lx_mut!(live, z) = 1;
                        again |= z > y;
                    }
                }
            };
            if f & OF_A != 0 {
                mk(i.a);
            }
            // (section 154G: the index operand of an `AREF` flagged `F_NOIDX` is not read)
            if f & OF_B != 0 && !(i.op == TOp::Aref && i.flags & F_NOIDX != 0) {
                mk(i.b);
            }
            if f & OF_T != 0 {
                if i.op != TOp::Aref && !third_dead {
                    if let Some(t) = i.third() {
                        mk(t);
                    }
                }
            } else if i.a >= REF_BIAS
                && (i.op == TOp::Aload
                    || (i.op == TOp::Astore && {
                        let vt = if TraceIr::is_ins(i.b) {
                            lx!(rins, usize::from(i.b - REF_BIAS)).t
                        } else {
                            ir.ty_of(i.b)
                        };
                        !matches!(vt, Ty::Nil | Ty::False | Ty::True)
                    }))
            {
                if let Some(t) = lx!(rins, usize::from(i.a - REF_BIAS)).third() {
                    mk(t);
                }
            }
        }
        if !again {
            break;
        }
    }
    // ---- the output: final numbers (assigned as the instructions are written: an operand precedes its user, a PHI's body value is
    // patched behind), flags, CSE chains, constants by first use ----
    inv.clear();
    inv.resize(l, false);
    let mut hoisted = 0;
    for &e in invariant_used {
        let x = usize::from(e - REF_BIAS);
        if !matches!(
            ir.ins[x].op,
            TOp::Sload | TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr
        ) {
            *lx_mut!(inv, x) = true;
            hoisted += 1;
        }
    }
    let all = !live.contains(&0);
    newidx.clear();
    newidx.resize(m, NOREF);
    kmap.clear();
    kmap.resize(if canon { ir.k.len() + 1 } else { 0 }, NOREF);
    let mut k: Vec<KVal> = Vec::with_capacity(if canon { ir.k.len() } else { 0 });
    // (canon_consts: a constant by its first use)
    let mut kc = |r: Ref, kmap: &mut Vec<Ref>| -> Ref {
        if r == NOREF || r >= REF_BIAS {
            return r;
        }
        let x = usize::from(r);
        let v = lx!(kmap, x);
        if v != NOREF {
            return v;
        }
        k.push(lx!(ir.k, x - 1));
        let v = k.len() as Ref;
        *lx_mut!(kmap, x) = v;
        v
    };
    let third_stale = mutants::active("cleanup_third_stale");
    let mut out: Vec<Ins> = Vec::with_capacity(m);
    let mut heads = [NOREF; TOp::COUNT];
    let mut phi_at: Vec<u16> = Vec::new();
    for y in 0..m {
        if lx!(live, y) == 0 {
            continue;
        }
        let mut i = lx!(rins, y);
        if y < l {
            if lx!(inv, y) {
                i.flags |= F_LOOPINV;
            }
            if lx!(phi_of, y) != u32::MAX {
                i.flags |= F_PHI;
            }
        }
        let f = lx!(OPF, i.op as usize);
        let r = REF_BIAS + out.len() as Ref;
        *lx_mut!(newidx, y) = r;
        if f & OF_T != 0 {
            // BUNDLE-L A: an `AREF` whose complemented index nobody reads any more drops it
            if i.op == TOp::Aref {
                if let Some(t) = i.third() {
                    if t >= REF_BIAS && lx!(live, usize::from(t - REF_BIAS)) == 0 {
                        i.aux = 0;
                    }
                }
            }
            if !all && !third_stale {
                if let Some(t) = i.third() {
                    let t2 = if t >= REF_BIAS {
                        lx!(newidx, usize::from(t - REF_BIAS))
                    } else {
                        t
                    };
                    i.aux = i.aux_with_third(t2);
                }
            }
        }
        if f & OF_A != 0 {
            if i.a >= REF_BIAS {
                if !all {
                    i.a = lx!(newidx, usize::from(i.a - REF_BIAS));
                }
            } else if canon {
                i.a = kc(i.a, kmap);
            }
        }
        if f & OF_B != 0 && i.op == TOp::Aref && i.flags & F_NOIDX != 0 {
            // section 154G: nothing reads the index operand: the array base (renamed above) is a valid ref
            i.b = i.a;
        } else if f & OF_B != 0 {
            if i.b >= REF_BIAS {
                if !all {
                    if i.op == TOp::Phi && usize::from(i.b - REF_BIAS) > y {
                        phi_at.push(out.len() as u16);
                    } else {
                        i.b = lx!(newidx, usize::from(i.b - REF_BIAS));
                    }
                }
            } else if canon {
                i.b = kc(i.b, kmap);
            }
        }
        if canon && f & OF_T != 0 {
            if let Some(t) = i.third() {
                i.aux = i.aux_with_third(kc(t, kmap));
            }
        }
        if !all {
            i.prev = heads[i.op as usize];
            heads[i.op as usize] = r;
        }
        out.push(i);
    }
    for &x in &phi_at {
        let x = usize::from(x);
        let b = out[x].b;
        out[x].b = lx!(newidx, usize::from(b - REF_BIAS));
    }
    let fin = |x: Ref| -> Ref {
        if x >= REF_BIAS && !all {
            lx!(newidx, usize::from(x - REF_BIAS))
        } else {
            x
        }
    };
    let mut wb: Vec<SnapEntry> = Vec::with_capacity(em.loop_state.len());
    for (&slot, &(r, flags)) in &em.loop_state {
        let r = fin(r);
        wb.push(SnapEntry {
            slot,
            r: if canon { kc(r, kmap) } else { r },
            flags,
        });
    }
    // ---- snapshots: the used ones, in the order they were made, entries renamed (relayout, then final) ----
    foff.clear();
    foff.reserve(nsn + 1);
    let mut at = 0u32;
    for s in &ir.snaps {
        foff.push(at);
        at += u32::from(s.nframes);
    }
    foff.push(at);
    new_of.clear();
    new_of.resize(nsn, u32::MAX);
    let nord = if em.adopt { em.snap_order.len() } else { nsn };
    let mut snaps: Vec<Snap> = Vec::with_capacity(nord);
    let mut map: Vec<SnapEntry> = Vec::with_capacity(ir.snapmap.len());
    let mut frames: Vec<FrameLink> = Vec::with_capacity(ir.frames.len());
    let mut step: Vec<u32> = Vec::with_capacity(nord);
    for o in 0..nord {
        let s = if em.adopt {
            lx!(em.snap_order, o) as usize
        } else {
            o
        };
        let sk = lx!(snapk, s);
        if sk & 4 == 0 || lx!(new_of, s) != u32::MAX {
            continue;
        }
        *lx_mut!(new_of, s) = snaps.len() as u32;
        let mut sn = lx!(ir.snaps, s);
        let (st, cnt) = sn.map;
        sn.map = (map.len() as u32, cnt);
        let es = &ir.snapmap[st as usize..st as usize + usize::from(cnt)];
        for e in es {
            let r = if sk & 2 != 0 { rl(e.r) } else { e.r };
            let r = if r >= REF_BIAS {
                fin(r)
            } else if canon {
                kc(r, kmap)
            } else {
                r
            };
            map.push(SnapEntry { r, ..*e });
        }
        if sn.nframes != 0 {
            frames.extend_from_slice(&ir.frames[lx!(foff, s) as usize..lx!(foff, s + 1) as usize]);
        }
        snaps.push(sn);
        step.push(lx!(em.snap_step, s));
    }
    for i in &mut out {
        if i.flags & F_GUARD != 0 {
            let s = lx!(new_of, aux_snap(i.aux) as usize);
            i.aux = guard_aux(s, aux_bits(i.aux));
        }
    }
    let entry_snap = em.entry_snap_out.and_then(|e| {
        let n = new_of[e as usize];
        (n != u32::MAX).then_some(n)
    });
    let loop_at = fin(loop_ref);
    let mut nir = std::mem::take(&mut em.b.ir);
    nir.ins = out;
    nir.snaps = snaps;
    nir.snapmap = map;
    nir.frames = frames;
    if canon {
        nir.k = k;
        nir.kidx.clear();
        nir.kidx_n = 0;
        nir.kmemo_set(false);
    }
    nir.loop_at = Some(loop_at);
    nir.hoisted = !em.hoisted_ult.is_empty();
    nir.counts = vec![rec.n, rec.n];
    let mut stats = em.stats;
    stats.phis = nphi;
    stats.hoisted = hoisted;
    Ok(Out {
        ir: nir,
        snap_step: step,
        entry_snap,
        writeback: wb,
        stats,
        keep_all: false,
        snap_order: None,
        dse: false,
    })
}

/// Section 113C (diagnostics of `RUSTYNAIL_JIT_PHASECTR`): the parts of [`peel_loop`] (set-up, pre-roll, body, PHIs and relayout,
/// cleanup, check: phase units) and the loops peeled.
pub static PEEL_T: [std::sync::atomic::AtomicU64; 7] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 7];

fn ty_with(ir: &TraceIr, ins: &[Ins], r: Ref) -> Ty {
    if TraceIr::is_ins(r) {
        ins[usize::from(r - REF_BIAS)].t
    } else {
        ir.kval(r).ty()
    }
}

trait TyWith {
    fn ty_of_with(&self, ins: &[Ins], r: Ref) -> Ty;
}

impl TyWith for TraceIr {
    fn ty_of_with(&self, ins: &[Ins], r: Ref) -> Ty {
        ty_with(self, ins, r)
    }
}

// ---- cleanup: dead snapshots and dead pure instructions ---------------------------------------------------------------

fn is_root(i: &Ins) -> bool {
    // B1 (`pureb`): a proven-in-range `BYTE` is a pure load of the string
    if i.op == TOp::Lib && i.flags & super::ir::F_PUREB != 0 {
        return false;
    }
    i.flags & F_GUARD != 0
        || matches!(
            i.op,
            TOp::Astore
                | TOp::Ustore
                | TOp::Hstore
                | TOp::Tbar
                | TOp::Atouch
                | TOp::Newref
                | TOp::Tnew
                | TOp::Tlen
                | TOp::Tset
                | TOp::Tvirt
                | TOp::Sstore
                | TOp::Tnext
                | TOp::Snew
                | TOp::Strto
                | TOp::Concat
                | TOp::Lib
                | TOp::Loop
                | TOp::Poll
                | TOp::Budget
                | TOp::Tailf
        )
}

#[derive(Default)]
struct CleanupScratch {
    used: Vec<bool>,
    new_of: Vec<u32>,
    foff: Vec<u32>,
    live: Vec<bool>,
    work: Vec<usize>,
    newidx: Vec<usize>,
    canon_map: Vec<Ref>,
    canon_k: Vec<KVal>,
}

/// Returns `true` only for IR ops that can never allocate or step the GC while staying on-trace.
fn is_gc_free_op(op: TOp) -> bool {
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
            | TOp::Astore
            | TOp::Uref
            | TOp::Uvrel
            | TOp::Uvge
            | TOp::Uload
            | TOp::Ustore
            | TOp::Tbar
            | TOp::Tlen
            | TOp::Hrefk
            | TOp::Hrefv
            | TOp::Hload
            | TOp::Hstore
            | TOp::Hmiss
            | TOp::Hshape
            | TOp::Atouch
            | TOp::Poll
            | TOp::Budget
            | TOp::Loop
            | TOp::Phi
    )
}

thread_local! {
    static CLEANUP_POOL: std::cell::Cell<Option<Box<CleanupScratch>>> = const { std::cell::Cell::new(None) };
}

fn take_cleanup_scratch() -> Box<CleanupScratch> {
    CLEANUP_POOL.with(|c| c.take()).unwrap_or_default()
}

fn put_cleanup_scratch(s: Box<CleanupScratch>) {
    if s.live.capacity() <= 65536 {
        CLEANUP_POOL.with(|c| c.set(Some(s)));
    }
}

/// Drops the snapshots no guard uses and the instructions nothing live uses (an unfused `AREF` is unsupported by the
/// assembler, and a dead load is a wasted load), and renumbers everything.
fn cleanup(o: &mut Out) -> Result<(), Gave> {
    let ir = &mut o.ir;
    // ---- snapshots ----
    let nsn = ir.snaps.len();

    let mut s = take_cleanup_scratch();
    s.used.clear();
    s.used.resize(nsn, o.keep_all);
    for i in &ir.ins {
        if i.flags & F_GUARD != 0 {
            let sn = aux_snap(i.aux) as usize;
            if sn >= nsn {
                put_cleanup_scratch(s);
                return up("guard snapshot out of range");
            }
            s.used[sn] = true;
        }
    }
    // Section 53 (`FWDSNAP`): with every snapshot kept, the snapshots were built in order by `roll` (contiguous maps, frames in snapshot order):
    // the rebuild below would copy them unchanged
    if o.keep_all {
        put_cleanup_scratch(s);
        return cleanup_dead(o);
    }
    if let Some(order) = o.snap_order.take() {
        let r = cleanup_ordered(o, &mut s, &order);
        put_cleanup_scratch(s);
        return r;
    }
    // (section 113C, `LOOP3`: every snapshot is used, as it is when the copies make one only for an emitted guard: the tables stay)
    if s.used.iter().all(|&u| u) {
        put_cleanup_scratch(s);
        return cleanup_dead(o);
    }
    s.new_of.clear();
    s.new_of.resize(nsn, u32::MAX);
    let mut snaps: Vec<Snap> = Vec::new();
    let mut map: Vec<SnapEntry> = Vec::new();
    let mut frames: Vec<FrameLink> = Vec::new();
    let mut step: Vec<u32> = Vec::new();
    let mut foff = 0usize;
    for sn_i in 0..nsn {
        let nf = usize::from(ir.snaps[sn_i].nframes);
        if s.used[sn_i] {
            s.new_of[sn_i] = snaps.len() as u32;
            let (st, n) = ir.snaps[sn_i].map;
            let mut sn = ir.snaps[sn_i];
            sn.map = (map.len() as u32, n);
            map.extend_from_slice(&ir.snapmap[st as usize..st as usize + usize::from(n)]);
            frames.extend_from_slice(&ir.frames[foff..foff + nf]);
            snaps.push(sn);
            step.push(o.snap_step[sn_i]);
        }
        foff += nf;
    }
    for i in &mut ir.ins {
        if i.flags & F_GUARD != 0 {
            let sn = s.new_of[aux_snap(i.aux) as usize];
            i.aux = guard_aux(sn, aux_bits(i.aux));
        }
    }
    o.entry_snap = o.entry_snap.and_then(|e| {
        let n = s.new_of[e as usize];
        (n != u32::MAX).then_some(n)
    });
    ir.snaps = snaps;
    ir.snapmap = map;
    ir.frames = frames;
    o.snap_step = step;
    put_cleanup_scratch(s);
    cleanup_dead(o)
}

/// Section 135C.1 (`LOOP4`): the snapshot part of [`cleanup`] when the snapshot table holds the recording's (adopted) snapshots: the used
/// ones in the order the copies made them (`order`), with their frame links.
fn cleanup_ordered(o: &mut Out, s: &mut CleanupScratch, order: &[u32]) -> Result<(), Gave> {
    let ir = &mut o.ir;
    let nsn = ir.snaps.len();
    s.foff.clear();
    s.foff.reserve(nsn + 1);
    let mut at = 0u32;
    for sn in &ir.snaps {
        s.foff.push(at);
        at += u32::from(sn.nframes);
    }
    s.foff.push(at);
    s.new_of.clear();
    s.new_of.resize(nsn, u32::MAX);
    let mut snaps: Vec<Snap> = Vec::with_capacity(order.len());
    let mut map: Vec<SnapEntry> = Vec::with_capacity(ir.snapmap.len());
    let mut frames: Vec<FrameLink> = Vec::new();
    let mut step: Vec<u32> = Vec::with_capacity(order.len());
    for &sn_u in order {
        let sn_i = sn_u as usize;
        if !s.used[sn_i] || s.new_of[sn_i] != u32::MAX {
            continue;
        }
        s.new_of[sn_i] = snaps.len() as u32;
        let (st, n) = ir.snaps[sn_i].map;
        let mut sn = ir.snaps[sn_i];
        sn.map = (map.len() as u32, n);
        map.extend_from_slice(&ir.snapmap[st as usize..st as usize + usize::from(n)]);
        frames.extend_from_slice(&ir.frames[s.foff[sn_i] as usize..s.foff[sn_i + 1] as usize]);
        snaps.push(sn);
        step.push(o.snap_step[sn_i]);
    }
    for i in &mut ir.ins {
        if i.flags & F_GUARD != 0 {
            let sn = s.new_of[aux_snap(i.aux) as usize];
            if sn == u32::MAX {
                return up("guard snapshot not made");
            }
            i.aux = guard_aux(sn, aux_bits(i.aux));
        }
    }
    o.entry_snap = o.entry_snap.and_then(|e| {
        let n = s.new_of[e as usize];
        (n != u32::MAX).then_some(n)
    });
    ir.snaps = snaps;
    ir.snapmap = map;
    ir.frames = frames;
    o.snap_step = step;
    cleanup_dead(o)
}

/// The dead-instruction part of [`cleanup`].
fn cleanup_dead(o: &mut Out) -> Result<(), Gave> {
    cleanup_dead_ir(&mut o.ir, &mut o.writeback, o.dse)
}

/// [`cleanup_dead`] on a trace and its writeback.
fn cleanup_dead_ir(ir: &mut TraceIr, writeback: &mut [SnapEntry], dse: bool) -> Result<(), Gave> {
    if dse {
        if let Some(dead) = opt_mem::dse_dead_stores_opt(ir) {
            return cleanup_dead_ir_with(ir, writeback, &dead);
        }
    }
    cleanup_dead_ir_with(ir, writeback, &[])
}

fn cleanup_dead_ir_with(
    ir: &mut TraceIr,
    writeback: &mut [SnapEntry],
    dead_store: &[bool],
) -> Result<(), Gave> {
    // ---- dead instructions ----
    let n = ir.ins.len();
    let mut s = take_cleanup_scratch();
    s.live.clear();
    s.live.resize(n, false);
    s.work.clear();
    if s.work.capacity() < n {
        s.work.reserve(n - s.work.capacity());
    }
    let live = &mut s.live;
    let work = &mut s.work;
    let mut marked = 0usize;
    let mark = |r: Ref, live: &mut Vec<bool>, work: &mut Vec<usize>, marked: &mut usize| {
        if TraceIr::is_ins(r) {
            let x = usize::from(r - REF_BIAS);
            if x < live.len() && !live[x] {
                live[x] = true;
                *marked += 1;
                work.push(x);
            }
        }
    };
    for (x, i) in ir.ins.iter().enumerate() {
        if is_root(i) && !live[x] && !dead_store.get(x).copied().unwrap_or(false) {
            live[x] = true;
            marked += 1;
            work.push(x);
        }
    }
    for e in writeback.iter() {
        mark(e.r, live, work, &mut marked);
    }
    // Every snapshot of the trace keeps its values, whether or not a guard names it: the exits are built for all of them, and the renumbering below
    // rewrites all of them (a dead ref would turn into the next live instruction). The in-place cleanup of a side trace (`fwd_post`) keeps the
    // snapshots of guards the recorder forwarded away.
    for sn in &ir.snaps {
        let (st, nn) = sn.map;
        for e in &ir.snapmap[st as usize..st as usize + usize::from(nn)] {
            mark(e.r, live, work, &mut marked);
        }
    }
    while let Some(x) = work.pop() {
        let i = ir.ins[x];
        let (ra, rb) = i.op.ref_operands();
        if matches!(i.op, TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr) {
            continue;
        }
        if ra {
            mark(i.a, live, work, &mut marked);
        }
        if rb && !(i.op == TOp::Aref && i.flags & F_NOIDX != 0) {
            mark(i.b, live, work, &mut marked);
        }
        // the third operand (`TSET` value, `CONCAT` / `LIB` third) keeps its producer alive (and is renumbered below)
        if let Some(t) = i.third() {
            // BUNDLE-L A: the complemented index of an `AREF` is used by its `ALOAD` users only (an `ASTORE` addresses the element itself)
            if i.op != TOp::Aref && !mutants::active("cleanup_third_dead") {
                mark(t, live, work, &mut marked);
            }
        }
        if i.op == TOp::Aload && TraceIr::is_ins(i.a) {
            if let Some(t) = ir.at(i.a).third() {
                mark(t, live, work, &mut marked);
            }
        }
    }
    // BUNDLE-L A: an `AREF` whose complemented index nobody reads any more (its `ALOAD` was forwarded away) drops it
    let mut dropped = false;
    for x in 0..n {
        if live[x] && ir.ins[x].op == TOp::Aref {
            if let Some(t) = ir.ins[x].third() {
                if TraceIr::is_ins(t) && !live[usize::from(t - REF_BIAS)] {
                    ir.ins[x].aux = 0;
                    dropped = true;
                }
            }
        }
    }
    let _ = dropped;
    if marked == n {
        put_cleanup_scratch(s);
        return Ok(());
    }
    s.newidx.clear();
    s.newidx.resize(n, 0);
    let mut k = 0;
    for x in 0..n {
        s.newidx[x] = k;
        if s.live[x] {
            k += 1;
        }
    }
    let live = &s.live;
    let newidx = &s.newidx;
    let map_ref = |r: Ref| -> Ref {
        if r >= REF_BIAS {
            REF_BIAS + newidx[usize::from(r - REF_BIAS)] as Ref
        } else {
            r
        }
    };
    // Wave 39: compact `ir.ins` in place (zero allocation/free per cleanup).
    let mut w = 0usize;
    let mut heads = [NOREF; TOp::COUNT];
    for x in 0..n {
        if !live[x] {
            continue;
        }
        let mut i = ir.ins[x];
        let (ra, rb) = i.op.ref_operands();
        if ra {
            i.a = map_ref(i.a);
        }
        if rb {
            // (section 154G: the index operand of an `AREF` flagged `F_NOIDX` is not a use: the array base is a valid ref)
            i.b = if i.op == TOp::Aref && i.flags & F_NOIDX != 0 {
                i.a
            } else {
                map_ref(i.b)
            };
        }
        if let Some(t) = i.third() {
            if !mutants::active("cleanup_third_stale") {
                i.aux = i.aux_with_third(map_ref(t));
            }
        }
        let r = REF_BIAS + w as Ref;
        i.prev = heads[i.op as usize];
        heads[i.op as usize] = r;
        ir.ins[w] = i;
        w += 1;
    }
    ir.ins.truncate(w);
    for e in &mut ir.snapmap {
        e.r = map_ref(e.r);
    }
    for e in writeback.iter_mut() {
        e.r = map_ref(e.r);
    }
    if let Some(l) = ir.loop_at.as_mut() {
        *l = map_ref(*l);
    }
    put_cleanup_scratch(s);
    Ok(())
}

// ---- section 111A.5 (`sinkphi`): loop-carried sunk tables ----------------------------------------------------------------

/// Section 111A.5 (`sinkphi`): loop-carried tables sunk by [`sink_phi`] (process-wide, statistics).
pub static SINKPHI_TABLES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What [`phi_scan`] found for one table value (the pre-roll `TNEW`, the body `TNEW`, or the `PHI` of the two).
#[derive(Default)]
struct PhiTab {
    /// Instructions that disappear.
    removes: Vec<usize>,
    /// Constructor stores in order: key, value, index of the `HSTORE`.
    stores: Vec<(Ref, Ref, usize)>,
    /// `setmetatable`: the metatable ref, the `LIB` index, the index of its `NE` guard.
    setmt: Option<(Ref, usize, usize)>,
    /// Value aliases: instruction index -> the ref its users take (`FLOAD metatable` behind the `setmetatable`).
    alias: Vec<(usize, Ref)>,
    /// Field loads that were not forwarded: instruction index, key.
    loads: Vec<(usize, Ref)>,
    /// The header loads of the table (`PM_META` / `PM_LS` / `PM_NODE` / `PM_MTF`), by instruction index.
    marks: Vec<(usize, u8)>,
}

const PM_META: u8 = 1;
const PM_LS: u8 = 2;
const PM_NODE: u8 = 4;
const PM_INT: u8 = 8;
const PM_MTF: u8 = 16;

/// The uses of the table value `x` in `ins[lo..hi]`: `None` when one of them needs the real table. `keys`: for the `PHI` (the table of the previous
/// iteration, complete): its keys; `mt`: its metatable.
fn phi_scan(
    ir: &TraceIr,
    x: Ref,
    lo: usize,
    hi: usize,
    keys: Option<&[Ref]>,
    mt: Option<Ref>,
    seed: &[(usize, u8)],
) -> Option<PhiTab> {
    let ins = &ir.ins;
    let mut out = PhiTab::default();
    let mut mark = vec![0u8; hi];
    // (the `PHI`s of the header loads of the pre-roll's and the body's table are the header loads of the previous iteration's table)
    for &(q, mk) in seed {
        if q < hi {
            mark[q] |= mk;
            out.removes.push(q);
            if mk == PM_MTF {
                out.alias.push((q, mt?));
            }
        }
    }
    let mut hrefk: Vec<(usize, Ref)> = Vec::new();
    let is0 = |r: Ref| ir.as_int(r) == Some(0);
    let m = |mark: &[u8], r: Ref| -> u8 {
        if TraceIr::is_ins(r) {
            mark.get(usize::from(r - REF_BIAS)).copied().unwrap_or(0)
        } else {
            0
        }
    };
    let mut cur_mt = mt;
    let mut j = lo;
    while j < hi {
        let i = ins[j];
        if mark[j] & PM_INT != 0 {
            j += 1;
            continue;
        }
        if i.op == TOp::Phi {
            j += 1;
            continue;
        }
        let (ra, rb) = i.op.ref_operands();
        let a = if ra { i.a } else { NOREF };
        let b = if rb { i.b } else { NOREF };
        let c = i.third().unwrap_or(NOREF);
        let uses_x = a == x || b == x || c == x;
        let poison = PM_META | PM_LS | PM_NODE | PM_INT;
        let (ma, mb, mc) = (m(&mark, a), m(&mark, b), m(&mark, c));
        let is_hk =
            |r: Ref| TraceIr::is_ins(r) && hrefk.iter().any(|h| h.0 == usize::from(r - REF_BIAS));
        let uses_d = (ma | mb | mc) & poison != 0 || is_hk(a) || is_hk(b) || is_hk(c);
        if !uses_x && !uses_d {
            // (a guard on the aliased metatable load: true by construction)
            if i.op == TOp::Ne && ma & PM_MTF != 0 && is0(i.b) && i.flags & F_GUARD != 0 {
                out.removes.push(j);
            }
            j += 1;
            continue;
        }
        match i.op {
            TOp::Ne if a == x && is0(i.b) => out.removes.push(j),
            TOp::Fload if a == x => {
                if i.b == Field::Metatable as Ref {
                    match cur_mt {
                        Some(mtr) => {
                            mark[j] |= PM_MTF;
                            out.alias.push((j, mtr));
                        }
                        None => mark[j] |= PM_META,
                    }
                } else if i.b == Field::Lsizenode as Ref {
                    mark[j] |= PM_LS;
                } else if i.b == Field::Node as Ref {
                    mark[j] |= PM_NODE;
                } else {
                    return None;
                }
                out.removes.push(j);
            }
            TOp::Eq if ma & PM_META != 0 && is0(i.b) && i.flags & F_GUARD != 0 => {
                out.removes.push(j)
            }
            TOp::Eq if ma & PM_LS != 0 && TraceIr::is_const(i.b) && i.flags & F_GUARD != 0 => {
                out.removes.push(j)
            }
            TOp::Hmiss if ma & PM_NODE != 0 && TraceIr::is_const(i.b) => {
                let known = match keys {
                    Some(k) => k.contains(&i.b),
                    None => out.stores.iter().any(|s| s.0 == i.b),
                };
                if known {
                    return None;
                }
                out.removes.push(j);
            }
            TOp::Hrefk if ma & PM_NODE != 0 && TraceIr::is_const(i.b) => {
                let known = match keys {
                    Some(k) => k.contains(&i.b),
                    None => out.stores.iter().any(|s| s.0 == i.b),
                };
                if !known {
                    return None;
                }
                hrefk.push((j, i.b));
                out.removes.push(j);
            }
            TOp::Hload if is_hk(a) => {
                if aux_bits(i.aux) & (HLOAD_WIDEN | HLOAD_KIND) != 0 {
                    return None;
                }
                let key = hrefk.iter().find(|h| h.0 == usize::from(a - REF_BIAS))?.1;
                out.loads.push((j, key));
                out.removes.push(j);
            }
            TOp::Newref if a == x && keys.is_none() => {
                if !TraceIr::is_const(i.b) || out.stores.iter().any(|s| s.0 == i.b) || j + 2 >= hi {
                    return None;
                }
                let (ne, hs) = (ins[j + 1], ins[j + 2]);
                let nr = REF_BIAS + j as Ref;
                if !(ne.op == TOp::Ne && ne.a == nr && is0(ne.b))
                    || !(hs.op == TOp::Hstore && hs.a == nr && hs.flags & (F_GUARD | F_DYN) == 0)
                {
                    return None;
                }
                let v = hs.b;
                if v == x || matches!(ir.ty_of(v), Ty::Nil | Ty::I64 | Ty::P64 | Ty::U32) {
                    return None;
                }
                let mut upto = j + 2;
                if let Some(tb) = ins.get(j + 3) {
                    if tb.op == TOp::Tbar && tb.a == x && tb.b == v && j + 3 < hi {
                        upto = j + 3;
                    }
                }
                for k in j..=upto {
                    mark[k] |= PM_INT;
                    out.removes.push(k);
                }
                out.stores.push((i.b, v, j + 2));
            }
            TOp::Lib
                if a == x
                    && keys.is_none()
                    && i.aux & 0xFF == lib::SETMT
                    && out.setmt.is_none()
                    && b != x
                    && j + 1 < hi =>
            {
                let ne = ins[j + 1];
                let lr = REF_BIAS + j as Ref;
                if !(ne.op == TOp::Ne && ne.a == lr && is0(ne.b) && ne.flags & F_GUARD != 0) {
                    return None;
                }
                // (the metatable is a value defined before the table, or a constant materialised behind it: the same ref in the pre-roll and
                // in the body, checked by the caller)
                if TraceIr::is_ins(b)
                    && usize::from(b - REF_BIAS) >= lo
                    && ins[usize::from(b - REF_BIAS)].op != TOp::Kptr
                {
                    return None;
                }
                out.setmt = Some((b, j, j + 1));
                cur_mt = Some(b);
                mark[j] |= PM_INT;
                mark[j + 1] |= PM_INT;
            }
            _ => return None,
        }
        j += 1;
    }
    for (x, &mk) in mark.iter().enumerate() {
        if mk & (PM_META | PM_LS | PM_NODE | PM_MTF) != 0 {
            out.marks
                .push((x, mk & (PM_META | PM_LS | PM_NODE | PM_MTF)));
        }
    }
    Some(out)
}

/// Section 111A.5 (`sinkphi`): sinks the tables a peeled loop carries from one iteration to the next: a `PHI` of two `TNEW`s (the pre-roll's and
/// the body's copy of one constructor) whose uses are the constructor itself, header loads and their guards, field loads (forwarded by the loop
/// pass, or aliased here to the field values) and snapshots. The three table values become sunk groups in the snapshots that name them: the
/// pre-roll's and the body's table with the fields stored before the snapshot's guard, the table of the previous iteration with the `PHI`s of
/// the field values. The removed instructions are left as dead constants for [`cleanup`]. Returns the number of tables sunk.
fn sink_phi(o: &mut Out) -> usize {
    let Some(loop_ref) = o.ir.loop_at else {
        return 0;
    };
    let l = usize::from(loop_ref - REF_BIAS);
    let n = o.ir.ins.len();
    let rf = |x: usize| REF_BIAS + x as Ref;
    let ix = |r: Ref| usize::from(r - REF_BIAS);
    struct C {
        f: usize,
        p: Ref,
        b: Ref,
        tp: PhiTab,
        tb: PhiTab,
        tf: PhiTab,
        /// Per key: the field value at the loop head.
        fphi: Vec<Ref>,
        /// The field `PHI` written into the table `PHI`'s place: `(key index, type)`.
        newphi: Option<(usize, Ty)>,
        hb: u16,
        vbytes: u32,
    }
    let mut cands: Vec<C> = Vec::new();
    let mut f = l + 1;
    while f < n && o.ir.ins[f].op == TOp::Phi {
        let ph = o.ir.ins[f];
        f += 1;
        let fi = f - 1;
        if ph.t != Ty::Tab || !TraceIr::is_ins(ph.a) || !TraceIr::is_ins(ph.b) {
            continue;
        }
        let (p, b) = (ph.a, ph.b);
        if ix(p) >= l || ix(b) <= l || ix(b) >= n {
            continue;
        }
        let (ip, ib) = (o.ir.ins[ix(p)], o.ir.ins[ix(b)]);
        if ip.op != TOp::Tnew
            || ib.op != TOp::Tnew
            || ip.a != ib.a
            || ip.aux != 0
            || ib.aux != 0
            || ip.a > 12
        {
            continue;
        }
        let hsize = if ip.a > 0 { 1u32 << (ip.a - 1) } else { 0 };
        let Some(vbytes) =
            rn_core::table::new_table_bytes(0, hsize).and_then(|v| u32::try_from(v).ok())
        else {
            continue;
        };
        let Some(tp) = phi_scan(&o.ir, p, ix(p) + 1, l, None, None, &[]) else {
            continue;
        };
        let Some(tb) = phi_scan(&o.ir, b, ix(b) + 1, n, None, None, &[]) else {
            continue;
        };
        // (a field load of its own table that was not forwarded: its users, a `PHI` among them, would need the value: not sunk)
        if !tp.loads.is_empty() || !tb.loads.is_empty() {
            continue;
        }
        // H3-G / SINK-R: a shape whose exits build it too often is demoted (for this root head): the loop keeps the real tables
        let first_key = tp.stores.first().and_then(|st| match o.ir.kval(st.0) {
            KVal::Ptr(a, _) => Some(a),
            _ => None,
        });
        let shape = super::sink::shape_of(u32::from(ip.a), 0, first_key.unwrap_or(0));
        if super::sink::is_demoted(shape)
            || super::sink::is_demoted(super::sink::scoped_shape(
                shape,
                o.ir.head.0 .0 as u64,
                o.ir.head.1,
            ))
        {
            continue;
        }
        if tp.stores.len() != tb.stores.len()
            || tp.stores.iter().zip(&tb.stores).any(|(x, y)| x.0 != y.0)
            || tp.setmt.map(|s| s.0) != tb.setmt.map(|s| s.0)
        {
            continue;
        }
        let keys: Vec<Ref> = tp.stores.iter().map(|s| s.0).collect();
        // the `PHI`s that carry a header load of the table (the body's first loads were merged with the pre-roll's last ones)
        let mk_of = |t: &PhiTab, r: Ref| -> u8 {
            if TraceIr::is_ins(r) {
                t.marks.iter().find(|m| m.0 == ix(r)).map_or(0, |m| m.1)
            } else {
                0
            }
        };
        let touched = |t: &PhiTab, r: Ref| -> bool {
            TraceIr::is_ins(r)
                && (t.removes.contains(&ix(r)) || t.alias.iter().any(|a| a.0 == ix(r)))
        };
        let mut seed: Vec<(usize, u8)> = Vec::new();
        let mut bad = false;
        let mut q = l + 1;
        while q < n && o.ir.ins[q].op == TOp::Phi {
            let qi = o.ir.ins[q];
            if q != fi {
                let (ma, mb) = (mk_of(&tp, qi.a), mk_of(&tb, qi.b));
                // (no mutant: a `PHI` of header loads left alone crashed stream_closures' `max_by` loop with its unrolled iterations, and
                // no small program was found that carries one)
                if ma != 0 && ma == mb && ma.count_ones() == 1 {
                    seed.push((q, ma));
                } else if touched(&tp, qi.a)
                    || touched(&tb, qi.b)
                    || touched(&tp, qi.b)
                    || touched(&tb, qi.a)
                {
                    bad = true;
                }
            }
            q += 1;
        }
        if bad {
            continue;
        }
        let Some(tf) = phi_scan(
            &o.ir,
            rf(fi),
            l + 1,
            n,
            Some(&keys),
            tp.setmt.map(|s| s.0),
            &seed,
        ) else {
            continue;
        };
        // the field values at the loop head
        let mut fphi = Vec::with_capacity(keys.len());
        let mut newphi = None;
        let mut ok = true;
        for (k, (sp, sb)) in tp.stores.iter().zip(&tb.stores).enumerate() {
            let (vp, vb) = (sp.1, sb.1);
            if o.ir.ty_of(vp) != o.ir.ty_of(vb) {
                ok = false;
                break;
            }
            if vp == vb {
                fphi.push(vp);
                continue;
            }
            let mut q = l + 1;
            let mut found = None;
            let mut other = false;
            while q < n && o.ir.ins[q].op == TOp::Phi {
                if o.ir.ins[q].a == vp {
                    if o.ir.ins[q].b == vb {
                        found = Some(rf(q));
                        break;
                    }
                    other = true;
                }
                q += 1;
            }
            match found {
                Some(r) => fphi.push(r),
                None if !other && newphi.is_none() && TraceIr::is_ins(vp) && ix(vp) < l => {
                    newphi = Some((k, o.ir.ty_of(vp)));
                    fphi.push(rf(fi));
                }
                None => {
                    ok = false;
                    break;
                }
            }
        }
        // a field load that stayed takes the value of its type only
        let ty_ok = |t: &PhiTab, vals: &dyn Fn(usize) -> Ref| {
            t.loads.iter().all(|&(j, key)| {
                keys.iter()
                    .position(|&k| k == key)
                    .is_some_and(|k| o.ir.ty_of(vals(k)) == o.ir.ins[j].t)
            })
        };
        if !ok
            || !ty_ok(&tp, &|k| tp.stores[k].1)
            || !ty_ok(&tb, &|k| tb.stores[k].1)
            || !ty_ok(&tf, &|k| tp.stores[k].1)
        {
            continue;
        }
        // (a load of the pre-roll's / the body's own table must follow the store of its field: `phi_scan` accepted the `HREFK` only then)
        cands.push(C {
            f: fi,
            p,
            b,
            tp,
            tb,
            tf,
            fphi,
            newphi,
            hb: ip.a,
            vbytes,
        });
    }
    if cands.is_empty() {
        return 0;
    }
    // the instructions that go, and the place of each `setmetatable`'s `__gc` guard (three instructions: the `LIB`, its guard and one removed
    // instruction in front of them)
    let mut removed = vec![false; n];
    let mut keep: Vec<bool> = vec![true; cands.len()];
    // (`gcslot`: the slot of the flags load; `kslot`: a second slot for a copy of the metatable constant when that is materialised behind it)
    let mut gcslot: Vec<[Option<usize>; 2]> = vec![[None, None]; cands.len()];
    let mut kslot: Vec<[Option<usize>; 2]> = vec![[None, None]; cands.len()];
    for (ci, c) in cands.iter().enumerate() {
        for (w, t) in [&c.tp, &c.tb].into_iter().enumerate() {
            if let Some((mt, lib_i, _)) = t.setmt {
                // (not an aliased load: its users are redirected to the value)
                let mut free: Vec<usize> = t
                    .removes
                    .iter()
                    .copied()
                    .filter(|&r| {
                        r < lib_i
                            && !t.alias.iter().any(|a| a.0 == r)
                            && !t.loads.iter().any(|a| a.0 == r)
                    })
                    .collect();
                free.sort_unstable();
                let Some(r0) = free.pop() else {
                    keep[ci] = false;
                    continue;
                };
                gcslot[ci][w] = Some(r0);
                if TraceIr::is_ins(mt) && ix(mt) > r0 {
                    match free.pop() {
                        Some(r1) => kslot[ci][w] = Some(r1),
                        None => keep[ci] = false,
                    }
                }
            }
        }
    }
    for (ci, c) in cands.iter().enumerate() {
        if !keep[ci] {
            continue;
        }
        for t in [&c.tp, &c.tb, &c.tf] {
            for &r in &t.removes {
                removed[r] = true;
            }
        }
        for w in 0..2 {
            if let Some(r0) = gcslot[ci][w] {
                removed[r0] = false;
            }
            if let Some(r1) = kslot[ci][w] {
                removed[r1] = false;
            }
        }
    }
    // first and last guard of every snapshot (the removed guards do not count)
    let nsn = o.ir.snaps.len();
    let mut first_g = vec![usize::MAX; nsn];
    let mut last_g = vec![0usize; nsn];
    for (i, ins) in o.ir.ins.iter().enumerate() {
        if ins.flags & F_GUARD != 0 && !removed[i] {
            let s = aux_snap(ins.aux) as usize;
            if s < nsn {
                first_g[s] = first_g[s].min(i);
                last_g[s] = last_g[s].max(i);
            }
        }
    }
    // a store between two guards of one snapshot that names the table, or a snapshot that names a table before its allocation: not sunk
    let which = |cands: &[C], keep: &[bool], r: Ref| -> Option<(usize, u8)> {
        cands.iter().enumerate().find_map(|(ci, c)| {
            if !keep[ci] {
                None
            } else if r == c.p {
                Some((ci, 0))
            } else if r == c.b {
                Some((ci, 1))
            } else if r == rf(c.f) {
                Some((ci, 2))
            } else {
                None
            }
        })
    };
    for s in 0..nsn {
        if first_g[s] == usize::MAX {
            continue;
        }
        let (st, len) = o.ir.snaps[s].map;
        for e in &o.ir.snapmap[st as usize..st as usize + usize::from(len)] {
            if e.flags != 0 {
                // (a field of a table the first sink pass sank: that group needs the real table)
                if let Some((ci, _)) = which(&cands, &keep, e.r) {
                    keep[ci] = false;
                }
                continue;
            }
            if let Some((ci, w)) = which(&cands, &keep, e.r) {
                let c = &cands[ci];
                let t = match w {
                    0 => &c.tp,
                    1 => &c.tb,
                    _ => continue,
                };
                let tix = if w == 0 { ix(c.p) } else { ix(c.b) };
                // (the `setmetatable` may lie between two guards of its snapshot, as in the first sink pass: the snapshot describes the state
                // before its first guard, and the instruction is executed again behind the exit)
                if first_g[s] <= tix || t.stores.iter().any(|x| first_g[s] < x.2 && x.2 < last_g[s])
                {
                    keep[ci] = false;
                }
            }
        }
    }
    if keep.iter().any(|k| !k) {
        // (rare: start over without the refused ones would need the scan again; nothing is sunk for this trace)
        return 0;
    }
    // ---- rewrite ----
    let zero = o.ir.konst(KVal::Int(0));
    let gcbit = o.ir.konst(KVal::Int(1i64 << (rn_core::meta::Tm::Gc as u8)));
    let mut alias: Vec<Ref> = vec![NOREF; n];
    for c in &cands {
        for t in [&c.tp, &c.tb, &c.tf] {
            for &(j, to) in &t.alias {
                alias[j] = to;
            }
        }
        for &(j, key) in &c.tp.loads {
            let k = c.tp.stores.iter().position(|s| s.0 == key).unwrap_or(0);
            alias[j] = c.tp.stores[k].1;
        }
        for &(j, key) in &c.tb.loads {
            let k = c.tb.stores.iter().position(|s| s.0 == key).unwrap_or(0);
            alias[j] = c.tb.stores[k].1;
        }
        for &(j, key) in &c.tf.loads {
            let k = c.tp.stores.iter().position(|s| s.0 == key).unwrap_or(0);
            // (MUTANT `sinkphi_stale_field`: a field of the previous iteration's table is the pre-roll's value)
            alias[j] = if mutants::active("sinkphi_stale_field") {
                c.tp.stores[k].1
            } else {
                c.fphi[k]
            };
        }
    }
    let res = |alias: &[Ref], mut r: Ref| -> Ref {
        for _ in 0..8 {
            if r < REF_BIAS || alias[usize::from(r - REF_BIAS)] == NOREF {
                break;
            }
            r = alias[usize::from(r - REF_BIAS)];
        }
        r
    };
    // snapshots first (they still name the table refs)
    let old_map = std::mem::take(&mut o.ir.snapmap);
    let mut new_map: Vec<SnapEntry> = Vec::with_capacity(old_map.len() + 16);
    for s in 0..nsn {
        let (st, len) = o.ir.snaps[s].map;
        let at = new_map.len();
        let mut seen: Vec<(Ref, u16)> = Vec::new();
        for e in &old_map[st as usize..st as usize + usize::from(len)] {
            let hit = if e.flags == 0 {
                which(&cands, &keep, e.r)
            } else {
                None
            };
            let Some((ci, w)) = hit else {
                new_map.push(SnapEntry {
                    r: res(&alias, e.r),
                    ..*e
                });
                continue;
            };
            if let Some(&(_, fs)) = seen.iter().find(|x| x.0 == e.r) {
                let k = o.ir.konst(KVal::Int(i64::from(fs)));
                new_map.push(SnapEntry {
                    slot: e.slot,
                    r: k,
                    flags: SNAP_SALIAS,
                });
                continue;
            }
            seen.push((e.r, e.slot));
            let c = &cands[ci];
            let hk = o.ir.konst(KVal::Int(i64::from(c.hb)));
            new_map.push(SnapEntry {
                slot: e.slot,
                r: hk,
                flags: SNAP_SUNK,
            });
            let g = first_g[s];
            let (t, whole) = match w {
                0 => (&c.tp, false),
                1 => (&c.tb, false),
                _ => (&c.tp, true),
            };
            for (k, &(key, val, hs)) in t.stores.iter().enumerate() {
                if !whole && !(g != usize::MAX && hs < g) {
                    continue;
                }
                // (MUTANT `sinkphi_stale_field`: the previous iteration's table is described with the pre-roll's values)
                let v = if whole && !mutants::active("sinkphi_stale_field") {
                    c.fphi[k]
                } else {
                    val
                };
                new_map.push(SnapEntry {
                    slot: SNAP_PSEUDO,
                    r: key,
                    flags: SNAP_SFKEY,
                });
                new_map.push(SnapEntry {
                    slot: SNAP_PSEUDO,
                    r: res(&alias, v),
                    flags: SNAP_SFVAL,
                });
            }
            if let Some((mt, lib_i, _)) = t.setmt {
                if whole || (g != usize::MAX && lib_i < g) {
                    new_map.push(SnapEntry {
                        slot: SNAP_PSEUDO,
                        r: mt,
                        flags: SNAP_SMT,
                    });
                }
            }
        }
        o.ir.snaps[s].map = (at as u32, (new_map.len() - at) as u16);
    }
    o.ir.snapmap = new_map;
    // instructions
    let dead = Ins {
        op: TOp::Kint,
        t: Ty::Int,
        flags: 0,
        a: zero,
        b: NOREF,
        prev: NOREF,
        aux: 0,
    };
    for x in 0..n {
        if removed[x] {
            o.ir.ins[x] = dead;
        }
    }
    for (ci, c) in cands.iter().enumerate() {
        for (w, (t, tr)) in [(&c.tp, c.p), (&c.tb, c.b)].into_iter().enumerate() {
            o.ir.ins[ix(tr)] = Ins {
                op: TOp::Tvirt,
                t: Ty::Nil,
                flags: 0,
                a: NOREF,
                b: NOREF,
                prev: NOREF,
                aux: c.vbytes,
            };
            if let (Some((mt, lib_i, ne_i)), Some(r0)) = (t.setmt, gcslot[ci][w]) {
                let ne = o.ir.ins[ne_i];
                let mt = match kslot[ci][w] {
                    Some(r1) => {
                        o.ir.ins[r1] = Ins {
                            prev: NOREF,
                            ..o.ir.ins[ix(mt)]
                        };
                        rf(r1)
                    }
                    None => mt,
                };
                o.ir.ins[r0] = Ins {
                    op: TOp::Fload,
                    t: Ty::U32,
                    flags: 0,
                    a: mt,
                    b: Field::Flags as Ref,
                    prev: NOREF,
                    aux: 0,
                };
                o.ir.ins[lib_i] = Ins {
                    op: TOp::Band,
                    t: Ty::I64,
                    flags: 0,
                    a: rf(r0),
                    b: gcbit,
                    prev: NOREF,
                    aux: 0,
                };
                o.ir.ins[ne_i] = Ins {
                    op: TOp::Ne,
                    t: Ty::I64,
                    flags: ne.flags,
                    a: rf(lib_i),
                    b: zero,
                    prev: NOREF,
                    aux: ne.aux,
                };
            }
        }
        // the table `PHI`: the one field `PHI` that did not exist, or dead
        o.ir.ins[c.f] = match c.newphi {
            Some((k, t)) => Ins {
                op: TOp::Phi,
                t,
                flags: F_PHI,
                a: c.tp.stores[k].1,
                b: c.tb.stores[k].1,
                prev: NOREF,
                aux: 0,
            },
            None => dead,
        };
        if let Some((k, _)) = c.newphi {
            let vp = c.tp.stores[k].1;
            if TraceIr::is_ins(vp) {
                o.ir.ins[ix(vp)].flags |= F_PHI;
            }
        }
    }
    // the users of the aliased loads
    for x in 0..n {
        let mut i = o.ir.ins[x];
        if matches!(
            i.op,
            TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr | TOp::Phi
        ) {
            continue;
        }
        let (ra, rb) = i.op.ref_operands();
        if ra {
            i.a = res(&alias, i.a);
        }
        if rb {
            i.b = res(&alias, i.b);
        }
        if let Some(t) = i.third() {
            i.aux = i.aux_with_third(res(&alias, t));
        }
        o.ir.ins[x] = i;
    }
    let tabs: Vec<Ref> = cands.iter().flat_map(|c| [c.p, c.b, rf(c.f)]).collect();
    o.writeback.retain(|e| !tabs.contains(&e.r));
    for e in &mut o.writeback {
        e.r = res(&alias, e.r);
    }
    SINKPHI_TABLES.fetch_add(cands.len() as u64, std::sync::atomic::Ordering::Relaxed);
    cands.len()
}

// ---- well-formedness ---------------------------------------------------------------------------------------------------

/// Checks the structural invariants of a (peeled or rolled) trace the later stages rely on: operands defined before
/// use (a `PHI`'s body operand may be a forward ref), `PHI`s directly after `LOOP`, snapshots in range with frame
/// links in snapshot order, snapshot refs defined before every guard that uses them, no snapshot shared between the
/// pre-roll and the body unless its map is empty, no `SLOAD` after `LOOP`, no unfused `AREF` user.
pub fn check(ir: &TraceIr) -> Result<(), String> {
    let n = ir.ins.len();
    let l = ir.loop_at.map(|r| usize::from(r - REF_BIAS));
    if let Some(l) = l {
        if l >= n || ir.ins[l].op != TOp::Loop {
            return Err("loop_at is not a LOOP".into());
        }
    }
    let nf: usize = ir.snaps.iter().map(|s| usize::from(s.nframes)).sum();
    if nf != ir.frames.len() {
        return Err(format!(
            "frame links {} != sum of nframes {nf}",
            ir.frames.len()
        ));
    }
    let mut seen_phis = 0usize;
    let mut first_user: HashMap<u32, usize> = HashMap::default();
    let mut straddle: HashMap<u32, (bool, bool)> = HashMap::default();
    for (x, i) in ir.ins.iter().enumerate() {
        let (ra, rb) = i.op.ref_operands();
        let chk = |r: Ref, fwd: bool| -> Result<(), String> {
            if r == NOREF {
                return Err(format!("NOREF operand at {x}"));
            }
            if r < REF_BIAS {
                if usize::from(r) > ir.k.len() {
                    return Err(format!("constant {r} out of range at {x}"));
                }
            } else {
                let o = usize::from(r - REF_BIAS);
                if o >= n || (o >= x && !fwd) {
                    return Err(format!("operand %{o} not defined before %{x}"));
                }
            }
            Ok(())
        };
        match i.op {
            TOp::Phi => {
                let Some(l) = l else {
                    return Err("PHI without LOOP".into());
                };
                if x != l + 1 + seen_phis {
                    return Err("PHIs must directly follow LOOP".into());
                }
                seen_phis += 1;
                chk(i.a, false)?;
                chk(i.b, true)?;
                if usize::from(i.a - REF_BIAS) >= l {
                    return Err("PHI pre-roll operand is not in the pre-roll".into());
                }
            }
            TOp::Loop | TOp::Poll => {}
            TOp::Sload | TOp::Budget => {
                if let Some(l) = l {
                    if x > l && i.op == TOp::Sload {
                        return Err("SLOAD in the body".into());
                    }
                }
            }
            TOp::Calln => {
                chk(i.a, false)?;
                if i.b != NOREF {
                    chk(i.b, false)?;
                }
            }
            TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr => {}
            _ => {
                if ra {
                    chk(i.a, false)?;
                }
                if rb && i.b != NOREF {
                    chk(i.b, false)?;
                }
            }
        }
        if let Some(t) = i.third() {
            chk(t, false)?;
        }
        if i.flags & F_GUARD != 0 {
            let s = aux_snap(i.aux);
            if s as usize >= ir.snaps.len() {
                return Err(format!("snapshot {s} out of range at {x}"));
            }
            first_user.entry(s).or_insert(x);
            let e = straddle.entry(s).or_default();
            if l.is_some_and(|l| x > l) {
                e.1 = true;
            } else {
                e.0 = true;
            }
            for en in ir.snap_entries(s) {
                if TraceIr::is_ins(en.r) {
                    let o = usize::from(en.r - REF_BIAS);
                    if o >= x {
                        return Err(format!(
                            "snapshot {s} ref %{o} not defined before guard %{x}"
                        ));
                    }
                    if o < n
                        && matches!(
                            ir.ins[o].op,
                            TOp::Aref | TOp::Uref | TOp::Hrefk | TOp::Hrefv | TOp::Loop
                        )
                    {
                        return Err(format!("snapshot {s} holds an address ref"));
                    }
                }
            }
        }
        if matches!(
            i.op,
            TOp::Aload | TOp::Astore | TOp::Uload | TOp::Ustore | TOp::Hload | TOp::Hstore
        ) && !TraceIr::is_ins(i.a)
        {
            return Err(format!("memory op %{x} without an address"));
        }
    }
    for (s, (pre, body)) in straddle {
        if pre && body && ir.snaps[s as usize].map.1 != 0 {
            return Err(format!(
                "snapshot {s} with a map is used on both sides of LOOP"
            ));
        }
    }
    Ok(())
}

/// Counts of the loop shape, for tests and the dump: `(pre-roll length, phis, body length)`; `None` for a rolled trace.
pub fn shape(ir: &TraceIr) -> Option<(usize, usize, usize)> {
    let l = usize::from(ir.loop_at? - REF_BIAS);
    let phis = ir.ins[l + 1..]
        .iter()
        .take_while(|i| i.op == TOp::Phi)
        .count();
    Some((l, phis, ir.ins.len() - l - 1 - phis))
}

#[cfg(test)]
mod tests_197bf {
    use super::*;

    /// The two register-pressure checks and their boundaries (the late checks of `peel_loop_in` are `held + 2 > free` and `held + slack > free`).
    #[test]
    fn pressure_boundaries() {
        // nidx: 5 held + 2 slack = 7 registers is the last that fits
        assert_eq!(pressure_certain(5, 7, true, None, true), None);
        assert_eq!(
            pressure_certain(6, 7, true, None, true),
            Some("nidx: register pressure")
        );
        // no `nidx` access made: no `nidx` check, however many values
        assert_eq!(pressure_certain(40, 7, false, None, true), None);
        // aidx2 with slack 0: `held > free` fails
        assert_eq!(pressure_certain(7, 7, false, Some(0), false), None);
        assert_eq!(
            pressure_certain(8, 7, false, Some(0), false),
            Some("aidx2: register pressure")
        );
        // slack 2
        assert_eq!(pressure_certain(5, 7, false, Some(2), false), None);
        assert_eq!(
            pressure_certain(6, 7, false, Some(2), false),
            Some("aidx2: register pressure")
        );
        // a `nidx` access may still come: the late order names `nidx` first, so the `aidx2` failure is not certain
        assert_eq!(pressure_certain(9, 7, false, Some(0), true), None);
        // both: `nidx` comes first
        assert_eq!(
            pressure_certain(9, 7, true, Some(0), true),
            Some("nidx: register pressure")
        );
        assert_eq!(
            pressure_certain(9, 7, true, Some(0), false),
            Some("nidx: register pressure")
        );
    }

    /// The conditions under which a build never stops early: a big recording (the copy errors of the limits), the `hdrbar` worth rule with a barrier op in
    /// the recording (it ends the whole loop pass at its own check); the barrier scan is not asked when the worth rule is off.
    #[test]
    fn abort_conditions() {
        assert!(abort_allowed(100, 20, 31, || false));
        assert!(!abort_allowed(59, 20, 31, || false));
        assert!(abort_allowed(60, 20, 31, || false));
        assert!(!abort_allowed(100, 20, 31, || true));
        assert!(abort_allowed(100, 20, 7, || panic!("not asked")));
        assert!(abort_allowed(100, 20, 0, || panic!("not asked")));
        assert!(abort_allowed(700, 200, 24, || false));
        assert!(!abort_allowed(701, 20, 24, || false));
        assert!(!abort_allowed(100, 201, 24, || false));
        // the limits keep a build of an admitted recording far below the trace limits (a pre-roll and a body of at most two instructions and two
        // snapshots per source one)
        assert!(4 * PEELABORT_MAX_INS + 64 <= MAX_INS);
        assert!(2 * PEELABORT_MAX_SNAPS + 16 <= MAX_SNAPS);
    }

    /// The register pool the bound starts from: 8 registers, the budget register out unless `membudget` keeps it.
    #[test]
    fn pool_matches_free_gprs() {
        let ir = TraceIr::default();
        for mb in [false, true] {
            assert_eq!(
                super::super::ra::gpr_pool(mb).count_ones(),
                super::super::ra::free_gprs(&ir, mb)
            );
        }
    }
}

#[cfg(test)]
mod tests_orphan_snap {
    use super::*;

    /// A snapshot no guard names (the recorder forwarded its guard away) keeps its values through the cleanup: removing one would leave the
    /// entry naming the instruction that moves into its place (`cd`: a raw `HREFK` address in a function slot, "raw type P64 in a slot").
    #[test]
    fn cleanup_keeps_the_values_of_an_unguarded_snapshot() {
        let ins = |op, t| Ins {
            op,
            t,
            flags: 0,
            a: NOREF,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        };
        let mut ir = TraceIr::default();
        // dead (something to renumber), a root, the snapshot's value, a root
        ir.ins.push(ins(TOp::Kptr, Ty::Int));
        ir.ins.push(ins(TOp::Poll, Ty::I64));
        ir.ins.push(ins(TOp::Kptr, Ty::Lcf));
        ir.ins.push(ins(TOp::Poll, Ty::I64));
        let snap = Snap {
            map: (0, 1),
            ..Snap::default()
        };
        ir.snapmap.push(SnapEntry {
            slot: 5,
            r: REF_BIAS + 2,
            flags: 0,
        });
        ir.snaps.push(snap);
        cleanup_dead_ir(&mut ir, &mut [], false).unwrap();
        let r = ir.snapmap[0].r;
        let kept = ir.ins[usize::from(r - REF_BIAS)];
        assert_eq!((kept.op, kept.t), (TOp::Kptr, Ty::Lcf), "{:?}", ir.ins);
        assert_eq!(ir.ins.len(), 3, "the dead instructions go");
    }
}
