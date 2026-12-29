//! Allocation sinking (docs/JIT_TRACE.md 6.8, TR26, TR29; task S0, the prototype). Switch `-sink`.
//!
//! # What the pass does
//!
//! It runs on the recorded rolled iteration (before `entry_checks` and the loop optimiser) and removes the `NEWTABLE`s
//! whose table never leaves the trace: a `TNEW` (array size 0) that is only
//!
//! * guarded non-null (`NE %t, 0`), asked for its metatable / node-vector size (guards that are trivially true for a
//!   table created on the trace) and its node vector,
//! * given string keys with `NEWREF` + `HSTORE` (+ `TBAR`), and read and overwritten through `HREFK` + `HLOAD` /
//!   `HSTORE` (+ `TBAR`),
//! * and named by snapshot entries and, at the loop end, by the writeback entry of a **dead** slot.
//!
//! Everything else that mentions the table (a store into another table, a call, an identity compare, an `ALOAD`, a
//! field that is stored `nil`, a writeback entry of a slot the next iteration or the program can still see) unsinks it:
//! the instructions stay as recorded (class-A helper allocation, TR1).
//!
//! The sunk table's instructions disappear; `TNEW` itself becomes `TVIRT` (the virtual allocation: the bytes the
//! interpreter's `new_table` would have charged are added to the collector's total, TR29.4); loads from it are
//! forwarded from its stores. Every snapshot that held the table gets a **sunk entry group** ([`SNAP_SUNK`]): the
//! exit restore (`exit::materialise`) allocates the table with the `NEWTABLE`'s sizes, stores the fields in insertion
//! order (same sizes and order give the same node layout, TR26c) and moves its bytes from virtual to real.
//!
//! # Writeback (TR3b, S0 decision)
//!
//! A sunk table still held at the loop end by a slot the next iteration does not read and that is not an active local at
//! the loop head (`Proto::locvars` at the head pc; every slot of an inlined callee) is **dead** (decision D7): its
//! writeback entry is dropped and no PHI carries it. A table held by a live local (or in a prototype without debug
//! information) is not sunk. Materialising at the writeback would allocate once per iteration (no gain); sunk PHIs
//! would need their own review.

use super::ir::*;
use super::mutants;
use super::record::Recorded;
use super::TraceOpts;
use crate::fx::{HashMap, HashSet};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};

/// Tables sunk, traces with a sunk table, peeled loops and their PHIs (process-wide, for `RUSTYNAIL_JIT_VERBOSE` and the
/// X11 measurement).
pub static SUNK_TABLES: AtomicU64 = AtomicU64::new(0);
/// Traces (compiles) in which at least one table was sunk.
pub static SUNK_TRACES: AtomicU64 = AtomicU64::new(0);
/// Peeled loops produced by the loop optimiser.
pub static PEELED: AtomicU64 = AtomicU64::new(0);
/// PHIs of those loops.
pub static PHIS: AtomicU64 = AtomicU64::new(0);
/// Sunk tables materialised by exits (process-wide).
pub static MATERIALISED: AtomicU64 = AtomicU64::new(0);
/// J1-2: calls of the light materialising helper by inline exit stubs (a subset of the exits that materialise).
pub static MAT_STUB_CALLS: AtomicU64 = AtomicU64::new(0);
/// J1-2: of those, the calls of frameful stubs.
pub static MAT_STUB_FRAMES: AtomicU64 = AtomicU64::new(0);
/// J1-2: tables created by those calls.
pub static MAT_STUB_TABLES: AtomicU64 = AtomicU64::new(0);
/// `SSTORE`s emitted by the `+wb` writeback.
pub static WB_STORES: AtomicU64 = AtomicU64::new(0);

/// N2c: installed traces that contain a `RETF` (printed only when non-zero: the statistics of `retf=0` runs stay identical).
pub static RETF_TRACES: AtomicU64 = AtomicU64::new(0);

/// The counters as a `[trace] sink: ...` line.
pub fn report() -> String {
    let mut s = report0();
    let r = RETF_TRACES.load(Ordering::Relaxed);
    if r != 0 {
        s.push_str(&format!(" retf {r}"));
    }
    s
}

fn report0() -> String {
    format!(
        "[trace] sink: tables {} traces {}; materialised {}; loops peeled {} phis {} wb-stores {} stub-calls {} stub-frames {} stub-tables {}",
        SUNK_TABLES.load(Ordering::Relaxed),
        SUNK_TRACES.load(Ordering::Relaxed),
        MATERIALISED.load(Ordering::Relaxed),
        PEELED.load(Ordering::Relaxed),
        PHIS.load(Ordering::Relaxed),
        WB_STORES.load(Ordering::Relaxed),
        MAT_STUB_CALLS.load(Ordering::Relaxed),
        MAT_STUB_FRAMES.load(Ordering::Relaxed),
        MAT_STUB_TABLES.load(Ordering::Relaxed)
    )
}

thread_local! {
    static NOTE: RefCell<String> = const { RefCell::new(String::new()) };
    /// H3-G: shapes whose exits materialise so often that sinking them loses; the recorder keeps their allocations.
    static DEMOTED: RefCell<HashSet<u64>> = RefCell::new(HashSet::default());
}

/// H3-G: the identity of a sunk table for the per-site policy: the `NEWTABLE` sizes and the address of its first field key (the
/// constructor idiom `{x = .., y = ..}` names its fields in a fixed order; a snapshot taken before the first store has no key).
pub fn shape_of(b: u32, c: u32, first_key: u64) -> u64 {
    let mut h = (u64::from(b) << 32 | u64::from(c)) ^ first_key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= h >> 29;
    h.wrapping_mul(0xBF58_476D_1CE4_E5B9)
}

/// SINK-R: a shape key scoped to one root head (prototype address, pc): the ineffective-root rule demotes a shape for the root that failed with it,
/// not for every loop that builds a table of that shape (`sinkroot=2`).
pub fn scoped_shape(shape: u64, proto: u64, pc: u32) -> u64 {
    let mut h = shape
        ^ proto.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ u64::from(pc).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    h ^= h >> 31;
    h.wrapping_mul(0xBF58_476D_1CE4_E5B9) | 1
}

/// SINK-R: demotes `shape` at once (no count, no pending flush: the caller flushes). `false` when it was demoted already.
pub fn demote_shape(shape: u64) -> bool {
    DEMOTED.with(|d| d.borrow_mut().insert(shape))
}

/// H3-G: is `shape` demoted (the recorder must not sink it)?
pub fn is_demoted(shape: u64) -> bool {
    !mutants::active("sink_demote_ignored")
        && DEMOTED.with(|d| !d.borrow().is_empty() && d.borrow().contains(&shape))
}

/// H3-G (tests): forget every demotion of this thread.
pub fn reset_policy() {
    DEMOTED.with(|d| d.borrow_mut().clear());
}

/// J1-2: adds to a statistics counter of the exit path without a locked read-modify-write (a `lock`ed instruction waits for the store
/// buffer to drain: ~100 cycles per exit after the stub's slot stores, 5% of `cd`); two states on two threads may lose an update, which a
/// statistic tolerates.
#[inline(always)]
pub fn bump(c: &AtomicU64, n: u64) {
    c.store(c.load(Ordering::Relaxed).wrapping_add(n), Ordering::Relaxed);
}

/// The one-line summary of the last [`run`] of this thread.
pub fn last_note() -> String {
    NOTE.with(|n| n.borrow().clone())
}

fn collectable(t: Ty) -> bool {
    matches!(
        t,
        Ty::ShrStr | Ty::LngStr | Ty::Tab | Ty::Lcf | Ty::Ccl | Ty::Udata | Ty::Thread
    )
}

/// One event on a sunk table, in program order.
#[derive(Clone, Copy, Debug)]
struct Ev {
    /// Index of the `HSTORE`.
    at: usize,
    key: Ref,
    val: Ref,
    insert: bool,
    /// Section 108.1: the kind of a dynamic-number store (`F_DYN`), `NOREF` for a typed one.
    kind: Ref,
}

/// A table that can be sunk.
#[derive(Clone, Debug, Default)]
struct Cand {
    t: usize,
    b: u32,
    c: u32,
    vbytes: u32,
    remove: Vec<usize>,
    events: Vec<Ev>,
    /// `HLOAD` index -> the old ref of the value it reads.
    alias: Vec<(usize, Ref)>,
    /// Slots holding the table in a writeback entry (dropped).
    dead_wb: Vec<u16>,
    /// BUNDLE-2 (`sinkmt`): the `setmetatable` of the table: index of its `SETMT` `LIB` and the metatable ref (the guard `NE %lib, 0` behind it,
    /// at the next index, is replaced by the `__gc`-absence flag guard of the metatable: the same snapshot, the same position).
    setmt: Option<(usize, Ref)>,
    /// The removed `NE %lib, 0` guard (its snapshot and flags are the new guard's).
    setmt_ne: Option<Ins>,
}

fn ref_of(i: usize) -> Ref {
    REF_BIAS + i as Ref
}

fn idx(r: Ref) -> usize {
    usize::from(r - REF_BIAS)
}

/// The operands of `i` that are refs (`a`, `b`, the third of `Tset`).
fn operands(i: &Ins) -> [Ref; 3] {
    let (ra, rb) = i.op.ref_operands();
    [
        if ra { i.a } else { NOREF },
        if rb { i.b } else { NOREF },
        i.third().unwrap_or(NOREF),
    ]
}

/// Can slot `slot` (root-relative) of the loop at the head `(proto, pc)` be overwritten without anyone noticing? True for
/// a slot that no instruction of the iteration reads from the stack (`loaded`), and that is either a slot of an inlined
/// callee or a root slot above the active locals of the head.
fn slot_is_dead(head: (ProtoKey, u32), slot: u16, loaded: &HashSet<u16>) -> bool {
    if loaded.contains(&slot) {
        return false;
    }
    slot_is_dead_at(head, slot)
}

/// Which slots may a trace leave stale at its end (BUNDLE-5 `sinkside`)?
#[derive(Clone, Copy, Debug)]
enum EndKind {
    /// A loop trace: the next iteration; the head's active locals and the `loaded` slots decide.
    Loop,
    /// A side trace that ends with a link in the root frame: the target's head `(proto, pc)` decides (its active locals).
    Link((ProtoKey, u32)),
    /// The trace ends with its always-taken exit (stitched, `no_link`): the writeback stores behind the exit never run.
    Exit,
    /// Nothing is dead (a linking exit that materialises inlined frames).
    Nothing,
}

fn slot_is_dead_at(head: (ProtoKey, u32), slot: u16) -> bool {
    // SAFETY: the head's prototype is the running closure's (the recording is in progress / just closed on this thread).
    let p = unsafe { &*(head.0 .0 as *const rn_core::func::Proto) };
    if usize::from(slot) >= usize::from(p.maxstacksize) {
        return true; // a slot of an inlined callee: popped at the loop end
    }
    if p.lineinfo().is_empty() {
        return false; // stripped: the active locals are unknown
    }
    let pc = head.1 as i32;
    let mut nact = 0usize;
    for lv in p.locvars() {
        if lv.startpc as i32 > pc {
            break;
        }
        if pc < lv.endpc as i32 {
            nact += 1;
        }
    }
    usize::from(slot) >= nact
}

const M_REMOVED: u8 = 1;
const M_META: u8 = 2;
const M_LS: u8 = 4;
const M_NODE: u8 = 8;
const M_NEWREF: u8 = 16;
const M_MTF: u8 = 32;

/// The instruction sets of [`analyse`]. Section 85.1 (`SINKD`): one byte of `M_*` flags per instruction and a table of the `HREFK` keys (the
/// analysis looked every operand of every later instruction up in five hash sets, per candidate: 30-40 k instructions per `TNEW` on `awfy/cd` and
/// `apps/raytrace`; section 137K: that old path is deleted).
struct Marks {
    /// Section 112 (`SINK2`): the instructions marked as a derived value since the walk last looked (their users are visited).
    track: bool,
    newly: Vec<usize>,
    flags: Vec<u8>,
    keys: Vec<Ref>,
}

impl Marks {
    fn new(n: usize) -> Marks {
        Marks {
            track: false,
            newly: Vec::new(),
            flags: vec![0; n + 4],
            keys: vec![NOREF; n + 4],
        }
    }

    fn has(&self, m: u8, j: usize) -> bool {
        self.flags.get(j).is_some_and(|&f| f & m != 0)
    }

    fn ins(&mut self, m: u8, j: usize) {
        if self.track && m != M_REMOVED {
            self.newly.push(j);
        }
        if j >= self.flags.len() {
            self.flags.resize(j + 1, 0);
        }
        self.flags[j] |= m;
    }

    /// Is `j` one of the derived values of the table (a field load, an `HREFK`, a `NEWREF`)?
    fn fld(&self, j: usize) -> bool {
        self.flags
            .get(j)
            .is_some_and(|&f| f & (M_META | M_LS | M_NODE | M_NEWREF) != 0)
            || self.keys.get(j).is_some_and(|&k| k != NOREF)
    }

    fn hrefk(&self, j: usize) -> Option<Ref> {
        self.keys.get(j).copied().filter(|&k| k != NOREF)
    }

    fn set_hrefk(&mut self, j: usize, k: Ref) {
        if self.track {
            self.newly.push(j);
        }
        if j >= self.keys.len() {
            self.keys.resize(j + 1, NOREF);
        }
        self.keys[j] = k;
    }
}

/// Section 112 (`SINK2`): the users of every instruction of a trace ([`operands`]: `a`, `b` and the third operand), in
/// instruction order: `list[off[x]..off[x + 1]]` are the instructions that name instruction `x`.
struct Uses {
    off: Vec<u32>,
    list: Vec<u32>,
}

impl Uses {
    fn new(ir: &TraceIr) -> Uses {
        let n = ir.ins.len();
        let mut off = vec![0u32; n + 2];
        for i in &ir.ins {
            for r in operands(i) {
                if TraceIr::is_ins(r) && idx(r) < n {
                    off[idx(r) + 2] += 1;
                }
            }
        }
        for x in 2..n + 2 {
            off[x] += off[x - 1];
        }
        // (`off[x + 1]` is the fill position of `x` now, and its start once the lists are filled)
        let mut list = vec![0u32; off[n + 1] as usize];
        for (j, i) in ir.ins.iter().enumerate() {
            for r in operands(i) {
                if TraceIr::is_ins(r) && idx(r) < n {
                    let at = &mut off[idx(r) + 1];
                    list[*at as usize] = j as u32;
                    *at += 1;
                }
            }
        }
        Uses { off, list }
    }

    fn of(&self, x: usize) -> &[u32] {
        match (self.off.get(x), self.off.get(x + 1)) {
            (Some(&a), Some(&b)) => &self.list[a as usize..b as usize],
            _ => &[],
        }
    }
}

/// Section 191AZ: [`analyse`] refused the candidate (diagnostic: the source line of the refusing test, kept for the replay tally).
#[cfg(feature = "jit-knobs")]
fn rej(line: u32) -> Option<Cand> {
    diag::REJ_LINE.with(|c| c.set(line));
    None
}
#[cfg(not(feature = "jit-knobs"))]
#[inline(always)]
fn rej(_line: u32) -> Option<Cand> {
    None
}

fn analyse(
    rec: &Recorded,
    t: usize,
    loaded: &HashSet<u16>,
    sinkmt: bool,
    end: EndKind,
    kk: Option<(Ref, Ref)>,
    u: &Uses,
) -> Option<Cand> {
    #[cfg(feature = "jit-knobs")]
    {
        diag::REJ_LINE.with(|c| c.set(0));
        let r = analyse0(rec, t, loaded, sinkmt, end, kk, u);
        if r.is_none() && diag::on() {
            diag::note_rej(t);
        }
        r
    }
    #[cfg(not(feature = "jit-knobs"))]
    analyse0(rec, t, loaded, sinkmt, end, kk, u)
}

fn analyse0(
    rec: &Recorded,
    t: usize,
    loaded: &HashSet<u16>,
    sinkmt: bool,
    end: EndKind,
    kk: Option<(Ref, Ref)>,
    u: &Uses,
) -> Option<Cand> {
    let ir = &rec.ir;
    let n = ir.ins.len();
    let ti = ir.ins[t];
    let (b, c) = (u32::from(ti.a), ti.aux);
    if c != 0 || b > 12 {
        return rej(line!());
    }
    let hsize = if b > 0 { 1u32 << (b - 1) } else { 0 };
    let vbytes = rn_core::table::new_table_bytes(0, hsize)?;
    let tr = ref_of(t);
    let mut cand = Cand {
        t,
        b,
        c,
        vbytes: u32::try_from(vbytes).ok()?,
        ..Cand::default()
    };
    // (the removed instructions, the `FLOAD`s of the metatable / `lsizenode` / node fields, the `HREFK`s with their keys, the `NEWREF`s, and
    // BUNDLE-2's `FLOAD metatable` after the `SETMT` (aliased to the metatable ref); section 85.1: dense with the lever `SINKD`)
    let mut mk = Marks::new(n);
    let mut setmt: Option<(usize, Ref)> = None;
    let mut store: Vec<(Ref, Ref, Ref)> = Vec::new(); // key -> value (and kind), insertion order
    let is_const_int = |r: Ref, v: i64| ir.as_int(r) == Some(v);
    // Section 112 (`SINK2`): with the use index, only the users of the table and of the values derived from it so far are visited, in
    // order (an instruction that names neither does nothing below; operands precede their users, so a derived value is marked before any
    // of its users is reached)
    let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<u32>> =
        std::collections::BinaryHeap::new();
    mk.track = true;
    mk.newly.push(t);
    let mut prev = t;
    'walk: loop {
        let j = {
            for x in mk.newly.drain(..) {
                let mut us = u.of(x);
                // (MUTANT `sink2_last_user_miss`: the last user of the table itself is not visited)
                if x == t && mutants::active("sink2_last_user_miss") {
                    us = &us[..us.len().saturating_sub(1)];
                }
                for &w in us {
                    heap.push(std::cmp::Reverse(w));
                }
            }
            loop {
                match heap.pop() {
                    None => break 'walk,
                    Some(std::cmp::Reverse(w)) if w as usize > prev => break w as usize,
                    Some(_) => {}
                }
            }
        };
        prev = j;
        let i = ir.ins[j];
        if mk.has(M_REMOVED, j) {
            continue;
        }
        let ops = operands(&i);
        let uses_t = ops.contains(&tr);
        let uses_fld = ops.iter().any(|&r| TraceIr::is_ins(r) && mk.fld(idx(r)));
        // BUNDLE-2: `metatable != 0` of a sunk table that was given one: true (any other user of that load is renamed to the metatable ref)
        if sinkmt
            && i.op == TOp::Ne
            && TraceIr::is_ins(i.a)
            && mk.has(M_MTF, idx(i.a))
            && is_const_int(i.b, 0)
        {
            cand.remove.push(j);
            continue;
        }
        if !uses_t && !uses_fld {
            continue;
        }
        match i.op {
            TOp::Ne if i.a == tr && is_const_int(i.b, 0) => {
                cand.remove.push(j);
            }
            TOp::Fload if i.a == tr => {
                let f = i.b;
                if f == Field::Metatable as Ref {
                    if let Some((_, mt)) = setmt {
                        // BUNDLE-2: after the `SETMT` the metatable of the sunk table is the one it was given
                        mk.ins(M_MTF, j);
                        cand.alias.push((j, mt));
                    } else {
                        mk.ins(M_META, j);
                    }
                } else if f == Field::Lsizenode as Ref {
                    mk.ins(M_LS, j);
                } else if f == Field::Node as Ref {
                    mk.ins(M_NODE, j);
                } else {
                    return rej(line!());
                }
                cand.remove.push(j);
            }
            TOp::Eq if TraceIr::is_ins(i.a) && mk.has(M_META, idx(i.a)) && is_const_int(i.b, 0) => {
                cand.remove.push(j);
            }
            // BUNDLE-2: `setmetatable(t, mt)` of the sunk table with a table `mt` (an instruction's value): the helper and its guard `NE %lib, 0` are
            // replaced (see `rebuild`) by the guard that `mt` has no `__gc` (the helper's only other failure, a protected old metatable, cannot
            // happen: the table is new)
            TOp::Lib
                if sinkmt
                    && i.a == tr
                    && (i.aux & 0xFF) == lib::SETMT
                    && setmt.is_none()
                    && !mutants::active("sinkmt_never") =>
            {
                let mt = i.b;
                if !TraceIr::is_ins(mt)
                    || ir.ty_of(mt) != Ty::Tab
                    || ir.ins[idx(mt)].op == TOp::Tnew
                    || idx(mt) >= j
                {
                    return rej(line!());
                }
                let ne = *ir.ins.get(j + 1)?;
                if !(ne.op == TOp::Ne
                    && ne.a == ref_of(j)
                    && is_const_int(ne.b, 0)
                    && ne.flags & F_GUARD != 0)
                {
                    return rej(line!());
                }
                setmt = Some((j, mt));
                cand.setmt = Some((j, mt));
                cand.setmt_ne = Some(ne);
                mk.ins(M_REMOVED, j);
                mk.ins(M_REMOVED, j + 1);
                cand.remove.push(j);
                cand.remove.push(j + 1);
            }
            // BUNDLE-2: the absent-key proof of a method lookup on a sunk table: true when the key was never stored
            TOp::Hmiss
                if sinkmt
                    && TraceIr::is_ins(i.a)
                    && mk.has(M_NODE, idx(i.a))
                    && TraceIr::is_const(i.b) =>
            {
                if store.iter().any(|&(k, _, _)| k == i.b) {
                    return rej(line!());
                }
                cand.remove.push(j);
            }
            TOp::Eq if TraceIr::is_ins(i.a) && mk.has(M_LS, idx(i.a)) && TraceIr::is_const(i.b) => {
                cand.remove.push(j);
            }
            TOp::Newref if i.a == tr => {
                if !(TraceIr::is_const(i.b) && matches!(ir.kval(i.b), KVal::Ptr(_, PtrKind::Raw))) {
                    return rej(line!());
                }
                if store.iter().any(|&(k, _, _)| k == i.b) {
                    return rej(line!());
                }
                if j + 2 >= n {
                    return rej(line!());
                }
                let (ne, hs) = (ir.ins[j + 1], ir.ins[j + 2]);
                if !(ne.op == TOp::Ne && ne.a == ref_of(j) && is_const_int(ne.b, 0))
                    || !(hs.op == TOp::Hstore && hs.a == ref_of(j) && hs.flags & F_GUARD == 0)
                {
                    return rej(line!());
                }
                let val = hs.b;
                let vt = ir.ty_of(val);
                if vt == Ty::Nil || matches!(vt, Ty::I64 | Ty::P64 | Ty::U32) {
                    return rej(line!());
                }
                let mut upto = j + 2;
                if collectable(vt) {
                    let tb = *ir.ins.get(j + 3)?;
                    if !(tb.op == TOp::Tbar && tb.a == tr && tb.b == val) {
                        return rej(line!());
                    }
                    upto = j + 3;
                }
                for k in j..=upto {
                    mk.ins(M_REMOVED, k);
                    cand.remove.push(k);
                }
                mk.ins(M_NEWREF, j);
                let kind = if hs.flags & F_DYN != 0 {
                    hs.aux as Ref
                } else {
                    NOREF
                };
                store.push((i.b, val, kind));
                cand.events.push(Ev {
                    at: j + 2,
                    key: i.b,
                    val,
                    insert: true,
                    kind,
                });
            }
            TOp::Hrefk if TraceIr::is_ins(i.a) && mk.has(M_NODE, idx(i.a)) => {
                if !TraceIr::is_const(i.b) || !store.iter().any(|&(k, _, _)| k == i.b) {
                    return rej(line!());
                }
                mk.set_hrefk(j, i.b);
                cand.remove.push(j);
            }
            TOp::Hload if TraceIr::is_ins(i.a) && mk.hrefk(idx(i.a)).is_some() => {
                let key = mk.hrefk(idx(i.a))?;
                let (_, v, vk) = *store.iter().find(|&&(k, _, _)| k == key)?;
                let bits = aux_bits(i.aux);
                // section 108.1: a widened load takes a dynamic number or a float, its kind load the store's kind (or the constant of a typed value);
                // a typed load never takes a dynamic number (its subtype is not static)
                let to = if bits & HLOAD_KIND != 0 {
                    match (vk, kk, ir.ty_of(v)) {
                        (k, _, _) if k != NOREF => k,
                        (_, Some((_, k1)), Ty::Int) => k1,
                        (_, Some((k0, _)), Ty::Num) => k0,
                        _ => return rej(line!()),
                    }
                } else if bits & HLOAD_WIDEN != 0 {
                    if vk == NOREF && ir.ty_of(v) != Ty::Num {
                        return rej(line!());
                    }
                    v
                } else {
                    if ir.ty_of(v) != i.t || (vk != NOREF) {
                        return rej(line!());
                    }
                    v
                };
                cand.alias.push((j, to));
                cand.remove.push(j);
            }
            TOp::Hstore if TraceIr::is_ins(i.a) && mk.hrefk(idx(i.a)).is_some() && i.b != tr => {
                let key = mk.hrefk(idx(i.a))?;
                let val = i.b;
                let vt = ir.ty_of(val);
                if vt == Ty::Nil || matches!(vt, Ty::I64 | Ty::P64 | Ty::U32) {
                    return rej(line!());
                }
                let kind = if i.flags & F_DYN != 0 {
                    i.aux as Ref
                } else {
                    NOREF
                };
                let slot = store.iter_mut().find(|(k, _, _)| *k == key)?;
                slot.1 = val;
                slot.2 = kind;
                cand.events.push(Ev {
                    at: j,
                    key,
                    val,
                    insert: false,
                    kind,
                });
                cand.remove.push(j);
                mk.ins(M_REMOVED, j);
                if collectable(vt) {
                    let tb = *ir.ins.get(j + 1)?;
                    if !(tb.op == TOp::Tbar && tb.a == tr && tb.b == val) {
                        return rej(line!());
                    }
                    mk.ins(M_REMOVED, j + 1);
                    cand.remove.push(j + 1);
                }
            }
            _ => return rej(line!()),
        }
    }
    // a later user of a removed HLOAD is rewritten by the alias; users of other removed values were rejected above
    // snapshots: the table may be named by entries; their contents are decided by position (see `rebuild`)
    // writeback: only dead slots
    for e in &rec.writeback {
        if e.r == tr {
            let dead = match end {
                EndKind::Loop => slot_is_dead(ir.head, e.slot, loaded),
                EndKind::Link(h) => {
                    mutants::active("sinkside_dead_all") || slot_is_dead_at(h, e.slot)
                }
                EndKind::Exit => true,
                EndKind::Nothing => false,
            };
            if mutants::active("sink_escape_ignored") || dead {
                cand.dead_wb.push(e.slot);
            } else {
                return rej(line!());
            }
        }
    }
    // H3-G: a shape whose exits materialise it too often is kept as a real allocation
    let first_key = store.first().and_then(|&(k, _, _)| match ir.kval(k) {
        KVal::Ptr(a, _) => Some(a),
        _ => None,
    });
    let shape = shape_of(b, c, first_key.unwrap_or(0));
    if is_demoted(shape) || is_demoted(scoped_shape(shape, rec.ir.head.0 .0 as u64, rec.ir.head.1))
    {
        return rej(line!());
    }
    Some(cand)
}

/// Section 111A.3 (`sinkdead`): tables sunk but never built because every slot that named them at the exit was dead (process-wide).
pub static DEAD_GROUPS: AtomicU64 = AtomicU64::new(0);

/// Section 111A.3 (`sinkdead`): the frames of one snapshot for the dead-slot test: `(base, limit, dead registers)` per frame, outermost first; the
/// innermost frame's `limit` is its `maxstacksize` end (slots beyond it are above the frame: dead when the snapshot has no open top).
pub struct SnapLive {
    inline: [(u32, u32, crate::live::Set); 4],
    inline_len: u8,
    overflow: Vec<(u32, u32, crate::live::Set)>,
}

/// Section 120A (S3): what [`SnapLive::new`] derived for the previous snapshot: its root, frame links and the caller frames' part (the caller
/// frames depend on the links only: a snapshot with the same links shares them).
#[derive(Default, Clone)]
pub struct LiveMemo {
    root: Option<ProtoKey>,
    links: Vec<FrameLink>,
    callers: Option<CallerFrames>,
    inner_prune: Option<(u32, std::sync::Arc<super::ir::PruneInfo>)>,
}

/// [`LiveMemo::callers`]: the caller frames (`base`, limit, dead set), the innermost prototype and its base.
type CallerFrames = (Vec<(u32, u32, crate::live::Set)>, ProtoKey, u32);

impl SnapLive {
    /// `None`: the snapshot is not analysed (an open top, a frame entered by a tail call / a metamethod / with extra arguments, a caller suspended
    /// at something else than a `CALL`, a prototype without the pruning data): every slot counts as live. `links`: the snapshot's frame links;
    /// `memo` (section 120A): the caller frames of the previous call, reused when its root and links are the same.
    fn new(rec: &Recorded, s: usize, links: &[FrameLink], memo: &mut LiveMemo) -> Option<SnapLive> {
        let ir = &rec.ir;
        let sn = ir.snaps[s];
        if sn.top != 0 || sn.nframes != sn.frame {
            return None;
        }
        let root = if ir.segs.is_empty() {
            if sn.seg != 0 {
                return None;
            }
            ir.head.0
        } else {
            ir.segs.get(usize::from(sn.seg))?.proto
        };
        Self::for_root(root, &sn, links, memo, s)
    }

    /// [`SnapLive::new`] for a snapshot `sn` (number `s`, for the assertion) of a trace without `RETF` segments whose root prototype is `root`
    /// (section 184AS: the snapshot pruning asks the same question as the sinking of dead tables).
    pub fn for_root(
        root: ProtoKey,
        sn: &Snap,
        links: &[FrameLink],
        memo: &mut LiveMemo,
        s: usize,
    ) -> Option<SnapLive> {
        if sn.top != 0 || sn.nframes != sn.frame {
            return None;
        }
        // (MUTANT `sinklive_memo_any`: the caller frames of the previous snapshot are reused whatever its links)
        let hit = memo.root == Some(root)
            && (memo.links[..] == *links || mutants::active("sinklive_memo_any"));
        if !hit {
            memo.root = Some(root);
            memo.links.clear();
            memo.links.extend_from_slice(links);
            memo.callers = caller_frames(root, links);
            memo.inner_prune = memo.callers.as_ref().and_then(|(_, proto, _)| {
                // SAFETY: the prototypes of the frames of a recording that just closed on this thread are alive (the trace depends on them, TR32).
                let p = unsafe { &*(proto.0 as *const rn_core::func::Proto) };
                super::cache::prune_cached(p, false, false)
                    .map(|pi| (u32::from(p.maxstacksize), pi))
            });
        } else if cfg!(debug_assertions) {
            // (the reused caller frames are the ones of this snapshot's links)
            assert_eq!(
                memo.callers,
                caller_frames(root, links),
                "sinkdead: stale caller frames of snapshot {s}"
            );
        }
        let (callers, _, base) = memo.callers.as_ref()?;
        let (maxstack, pi) = memo.inner_prune.as_ref()?;
        let d = *pi.dead.get(sn.pc as usize)?;
        let total = callers.len() + 1;
        if total <= 4 {
            let mut inline = [(0u32, 0u32, crate::live::Set::default()); 4];
            inline[..callers.len()].copy_from_slice(callers);
            inline[callers.len()] = (*base, *base + *maxstack, d);
            Some(SnapLive {
                inline,
                inline_len: total as u8,
                overflow: Vec::new(),
            })
        } else {
            let mut overflow = Vec::with_capacity(total);
            overflow.extend_from_slice(callers);
            overflow.push((*base, *base + *maxstack, d));
            Some(SnapLive {
                inline: [(0u32, 0u32, crate::live::Set::default()); 4],
                inline_len: 0,
                overflow,
            })
        }
    }

    /// Is the root-relative slot dead at the exit (nothing reads it before writing it, it is no active local and no captured one)?
    pub fn dead(&self, slot: u16) -> bool {
        let frames = if self.inline_len != 0 {
            &self.inline[..self.inline_len as usize]
        } else {
            &self.overflow
        };
        let x = u32::from(slot);
        let n = frames.len();
        for (j, &(base, limit, d)) in frames.iter().enumerate() {
            if x < base {
                return false; // a function slot
            }
            if x < limit {
                return crate::live::has(&d, x - base);
            }
            if j + 1 == n {
                return true; // above the innermost frame
            }
        }
        false
    }
}

/// The caller frames of a snapshot with root `root` and frame links `links` (see [`SnapLive::new`]).
fn caller_frames(root: ProtoKey, links: &[FrameLink]) -> Option<CallerFrames> {
    use rn_core::instruction::Instruction;
    use rn_core::ver::active::OpCode;
    let mut frames = Vec::with_capacity(links.len() + 1);
    let (mut proto, mut base) = (root, 0u32);
    for l in links {
        if l.tail || l.mm || l.nextra >= 0 || u32::from(l.func_slot) < base {
            return None;
        }
        // SAFETY: the prototypes of the frames of a recording that just closed on this thread are alive (the trace depends on them, TR32).
        let p = unsafe { &*(proto.0 as *const rn_core::func::Proto) };
        let code = p.code();
        let cpc = l.call_pc as usize;
        // (a `CALL` or the iterator call of a generic `for`: the callee's results land at or above its function slot, and the caller continues
        // at the next instruction)
        if !matches!(
            Instruction(*code.get(cpc)?).opcode(),
            Some(OpCode::Call | OpCode::Tforcall)
        ) {
            return None;
        }
        let pi = super::cache::prune_cached(p, false, false)?;
        // (MUTANT `sinkdead_caller_pc`: the caller's liveness is taken at its first instruction instead of behind the `CALL`)
        let at = if mutants::active("sinkdead_caller_pc") {
            0
        } else {
            cpc + 1
        };
        let d = *pi.dead.get(at)?;
        frames.push((base, u32::from(l.func_slot), d));
        proto = l.proto;
        base = u32::from(l.func_slot) + 1;
    }
    Some((frames, proto, base))
}

/// The slots some instruction of the iteration reads from the stack.
fn loaded_slots(ir: &TraceIr) -> HashSet<u16> {
    ir.ins
        .iter()
        .filter(|i| i.op == TOp::Sload)
        .map(|i| i.a)
        .collect()
}

/// Section 52 (`resink`): side traces that kept every table they replayed sunk.
pub static RESUNK: AtomicU64 = AtomicU64::new(0);
/// Section 52: side traces whose replay was reverted (a replayed table did not stay sunk).
pub static REVERTED: AtomicU64 = AtomicU64::new(0);

/// Section 113C (diagnostics of `RUSTYNAIL_JIT_PHASECTR`): the copy of a replaying recording for the trial run (`[0]`, phase units; `[3]`
/// copies), [`rebuild`] (`[1]`; `[4]` calls), the analysis of the candidates (`[2]`; `[5]` traces with a `TNEW`).
pub static SINK_T: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// The pass-list entry (`sink`): see the module documentation.
///
/// Section 52 (`resink`): a side trace that replays its parent's sunk tables (`TraceIr::replay`) keeps the replay only when the pass sinks every
/// replayed table again (the trial runs on a copy); otherwise the whole replay is reverted first (each replayed `TNEW` becomes the unchecked `SLOAD` of
/// the slot that holds the table the parent's exit materialises, the other replay instructions go) and the pass runs on that.
pub fn run(rec: &mut Recorded, opts: &TraceOpts) -> Result<(), String> {
    if rec.ir.replay.is_empty() {
        return run0(rec, opts).map(|_| ());
    }
    // Fast skip before cloning `rec` when there is no `TNEW` to sink.
    if !rec.ir.ins.iter().any(|i| i.op == TOp::Tnew) {
        bump(&REVERTED, 1);
        revert_replay(rec)?;
        return run0(rec, opts).map(|_| ());
    }
    struct TrialGuard(Option<Box<Recorded>>);
    impl Drop for TrialGuard {
        fn drop(&mut self) {
            if let Some(t) = self.0.take() {
                TRIAL_REC.with(|c| c.set(Some(t)));
            }
        }
    }
    thread_local! {
        static TRIAL_REC: std::cell::Cell<Option<Box<Recorded>>> = const { std::cell::Cell::new(None) };
    }
    let t0 = super::phase::now();
    let mut trial = TrialGuard(Some(match TRIAL_REC.with(|c| c.take()) {
        Some(mut b) => {
            (*b).clone_from(rec);
            b
        }
        None => Box::new(rec.clone()),
    }));
    let trial_ref = trial.0.as_mut().unwrap();
    SINK_T[0].fetch_add(super::phase::now().wrapping_sub(t0), Ordering::Relaxed);
    SINK_T[3].fetch_add(1, Ordering::Relaxed);
    #[cfg(feature = "jit-knobs")]
    diag::REJ_MAP.with(|m| m.borrow_mut().clear());
    #[cfg(feature = "jit-knobs")]
    diag::EARLY.with(|c| c.set("analysed, TNEW missing from the candidates"));
    let all = match run0(trial_ref, opts) {
        Ok(sunk) => {
            #[cfg(feature = "jit-knobs")]
            diag::SUNK_NOW.with(|m| *m.borrow_mut() = sunk.clone());
            rec.ir.replay.iter().all(|&(t, _)| sunk.contains(&idx(t)))
        }
        Err(_) => {
            #[cfg(feature = "jit-knobs")]
            diag::SUNK_NOW.with(|m| m.borrow_mut().clear());
            false
        }
    };
    #[cfg(feature = "jit-knobs")]
    if diag::on() {
        let sunk = trial_sunk_for_diag(&rec.ir.replay);
        diag::replay_outcome(all, &rec.ir.replay, &sunk);
    }
    if all {
        std::mem::swap(rec, trial_ref);
        drop(trial);
        rec.ir.replay.clear();
        rec.ir.replay_range = (0, 0);
        rec.ir.resink = true;
        bump(&RESUNK, 1);
        return Ok(());
    }
    drop(trial);
    bump(&REVERTED, 1);
    revert_replay(rec)?;
    run0(rec, opts).map(|_| ())
}

#[cfg(feature = "jit-knobs")]
fn trial_sunk_for_diag(_r: &[(Ref, u16)]) -> Vec<usize> {
    diag::SUNK_NOW.with(|m| m.borrow().clone())
}

/// Section 202BK: the side trace replays nothing (the replayed tables are loaded from the frame like any other slot).
pub fn drop_replay(rec: &mut Recorded) -> Result<(), String> {
    if rec.ir.replay.is_empty() {
        return Ok(());
    }
    revert_replay(rec)
}

/// Section 52: undoes the replay of a side trace (see [`run`]).
fn revert_replay(rec: &mut Recorded) -> Result<(), String> {
    let n = rec.ir.ins.len();
    let (lo, hi) = (
        rec.ir.replay_range.0 as usize,
        (rec.ir.replay_range.1 as usize).min(n),
    );
    let slot_of: HashMap<usize, u16> = rec.ir.replay.iter().map(|&(t, s)| (idx(t), s)).collect();
    let mut removed = vec![false; n];
    for (i, r) in removed.iter_mut().enumerate().take(hi).skip(lo) {
        *r = !slot_of.contains_key(&i);
    }
    let mut newidx: Vec<Option<usize>> = vec![None; n];
    let mut k = 0usize;
    for i in 0..n {
        if !removed[i] {
            newidx[i] = Some(k);
            k += 1;
        }
    }
    let res = |r: Ref| -> Result<Ref, String> {
        if r < REF_BIAS {
            return Ok(r);
        }
        newidx
            .get(idx(r))
            .copied()
            .flatten()
            .map(ref_of)
            .ok_or_else(|| "resink: a reference to a reverted replay instruction".to_string())
    };
    let mut heads = [NOREF; TOp::COUNT];
    let mut out: Vec<Ins> = Vec::with_capacity(k);
    for i in 0..n {
        if removed[i] {
            continue;
        }
        let mut ins = rec.ir.ins[i];
        if let Some(&slot) = slot_of.get(&i) {
            // (MUTANT `resink_revert_slot_off`: the reverted table is loaded from the next slot)
            ins = Ins {
                op: TOp::Sload,
                t: Ty::Tab,
                flags: 0,
                a: slot + u16::from(mutants::active("resink_revert_slot_off")),
                b: 0,
                prev: NOREF,
                aux: 0,
            };
        } else {
            let (ra, rb) = ins.op.ref_operands();
            if ra {
                ins.a = res(ins.a)?;
            }
            if rb {
                ins.b = res(ins.b)?;
            }
            if let Some(v) = ins.third() {
                ins.aux = ins.aux_with_third(res(v)?);
            }
        }
        ins.prev = heads[ins.op as usize];
        heads[ins.op as usize] = ref_of(out.len());
        out.push(ins);
    }
    for e in rec.ir.snapmap.iter_mut() {
        e.r = res(e.r)?;
    }
    for e in rec.writeback.iter_mut() {
        e.r = res(e.r)?;
    }
    rec.ir.ins = out;
    rec.ir.replay.clear();
    rec.ir.replay_range = (0, 0);
    Ok(())
}

/// [`run`] without the replay decision: returns the indices of the `TNEW`s it sank.
#[cfg(feature = "jit-knobs")]
fn early(why: &'static str) {
    diag::EARLY.with(|c| c.set(why));
}
#[cfg(not(feature = "jit-knobs"))]
#[inline(always)]
fn early(_why: &'static str) {}

fn run0(rec: &mut Recorded, opts: &TraceOpts) -> Result<Vec<usize>, String> {
    // Section 191AZ (`sinkside=3`): a side trace that replays its parent's sunk tables (`TraceIr::replay`) sinks those tables again whatever its end and
    // whether or not it has segments: they are already virtual in the parent, and the alternative (the replay reverted) makes the parent's exit
    // materialise them for a side trace that mostly only reads them (`cd`: 56 K materialisations of a 2-field vector per iteration). Only the
    // replayed tables are candidates when the trace would not be analysed otherwise (the other allocations keep the `sinkside=2` / `sinkseg=0` rules).
    let rp3 = opts.sinkside >= 3
        && !rec.ir.replay.is_empty()
        && rec.side.is_some()
        && !mutants::active("sinkside3_off");
    if !opts.sink
        || rec.ir.loop_at.is_some()
        || (!rec.ir.segs.is_empty()
            && ((opts.sinkseg == 0 && !(rp3 && !mutants::active("sinkside3_seg_off")))
                || rec.side.is_none()))
    {
        // (N2b: slots of different segments are different stack cells: the dead-slot analysis of a loop is per root frame. Section 86.4, `sinkseg`: a
        // side trace's end is decided in the last segment's coordinates, the writeback's and the link's, and each snapshot names slots of its own
        // segment, so the analysis holds there)
        early("run0: sink off, loop trace or segments");
        return Ok(Vec::new());
    }
    let end = match (rec.side, rec.stitched) {
        // a native self-call / return continues in the frame that the writeback describes: nothing in it is dead
        _ if rec.ir.rec_call.is_some() || rec.ir.rec_ret.is_some() => EndKind::Nothing,
        (None, false) => EndKind::Loop,
        _ if opts.sinkside == 0 => {
            early("run0: sinkside=0 (side trace)");
            return Ok(Vec::new());
        }
        (Some(sd), _) if sd.no_link => EndKind::Exit,
        (Some(sd), _) if sd.frame_link => EndKind::Nothing,
        (Some(sd), _) => EndKind::Link((sd.link_proto, sd.link_pc)),
        (None, true) => EndKind::Exit,
    };
    // `sinkside=2`: only the side traces that link back to a root frame (their stale slots are decided by the link target's active locals). The stitched /
    // no-link traces and the frame-link traces gain nothing measurable and are the losers of `sinkside=1` (`awfy/json`, `stream_closures`: their
    // materialisation stubs run more often than the allocations they remove), docs/JIT_PARKED.md A8.
    let replay_only = rp3
        && ((!rec.ir.segs.is_empty() && opts.sinkseg == 0)
            || !matches!(end, EndKind::Loop | EndKind::Link(_)))
        && match (end, rec.side) {
            // (section 202BK: `sinkside=4` takes every `Exit` end, with or without frames, no-link or stitched; `sinkside=3` is the fence of 191AZ:
            // only a no-link end whose final snapshot has no frames. The failure the fence hid was the entry room check of the replaying side trace,
            // see `mod.rs` (`replay_room`); MUTANT `resink_room_entry_fail`)
            (EndKind::Exit, Some(sd)) if sd.no_link && opts.sinkside == 3 => rec
                .ir
                .snaps
                .get(sd.link_snap as usize)
                .is_some_and(|s| s.nframes == 0),
            (EndKind::Exit, _) => opts.sinkside >= 4,
            _ => true,
        };
    if opts.sinkside >= 2 && !matches!(end, EndKind::Loop | EndKind::Link(_)) && !replay_only {
        early(match end {
            EndKind::Exit => "run0: sinkside=2, side trace ends at an exit (no_link or stitched)",
            EndKind::Nothing => {
                "run0: sinkside=2, side trace ends in a frame link / native call or return"
            }
            _ => "run0: sinkside=2, other end",
        });
        return Ok(Vec::new());
    }
    // Section 53 (`SINKSKIP`): no `TNEW`, no candidate
    if !rec.ir.ins.iter().any(|i| i.op == TOp::Tnew) {
        early("run0: no TNEW in the trace");
        NOTE.with(|n| *n.borrow_mut() = "sink: no candidates".into());
        return Ok(Vec::new());
    }
    let t_an = super::phase::now();
    SINK_T[5].fetch_add(1, Ordering::Relaxed);
    let loaded = loaded_slots(&rec.ir);
    // section 108.1: the kind constants a kind load of a typed field value becomes
    let kk = rec
        .ir
        .ins
        .iter()
        .any(|i| i.flags & F_DYN != 0)
        .then(|| (rec.ir.kint(0), rec.ir.kint(1)));
    let uses = Uses::new(&rec.ir);
    let mut cands: Vec<Cand> = Vec::new();
    for t in 0..rec.ir.ins.len() {
        if rec.ir.ins[t].op == TOp::Tnew {
            if let Some(c) = analyse(rec, t, &loaded, opts.sinkmt != 0, end, kk, &uses) {
                cands.push(c);
            }
        }
    }
    SINK_T[2].fetch_add(super::phase::now().wrapping_sub(t_an), Ordering::Relaxed);
    if replay_only {
        cands.retain(|c| rec.ir.replay.iter().any(|&(t, _)| idx(t) == c.t));
    }
    if cands.is_empty() {
        early("run0: no candidate");
        NOTE.with(|n| *n.borrow_mut() = "sink: no candidates".into());
        return Ok(Vec::new());
    }
    let t0 = super::phase::now();
    let sunk = rebuild(rec, &cands, opts.sinkdead != 0);
    SINK_T[1].fetch_add(super::phase::now().wrapping_sub(t0), Ordering::Relaxed);
    SINK_T[4].fetch_add(1, Ordering::Relaxed);
    let sunk = sunk?;
    SUNK_TABLES.fetch_add(sunk.len() as u64, Ordering::Relaxed);
    SUNK_TRACES.fetch_add(1, Ordering::Relaxed);
    NOTE.with(|n| *n.borrow_mut() = format!("sink: {} tables sunk", sunk.len()));
    Ok(sunk)
}

fn rebuild(rec: &mut Recorded, cands: &[Cand], sinkdead: bool) -> Result<Vec<usize>, String> {
    // (section 120A: probes `s.rb_pre` (maps, guards, checks), `s.rb_ins` (the new instruction list), `s.rb_snaps` (maps and writeback))
    let mut pt = super::phase::p0();
    #[derive(Default)]
    struct SinkRbWs {
        removed: Vec<bool>,
        alias_d: Vec<Ref>,
        sunk_d: Vec<u32>,
        first_g: Vec<usize>,
        last_g: Vec<usize>,
        replay_t: Vec<usize>,
    }
    struct SinkRbGuard(Option<SinkRbWs>);
    impl Drop for SinkRbGuard {
        fn drop(&mut self) {
            if let Some(ws) = self.0.take() {
                RB_WS.with(|c| c.borrow_mut().replace(ws));
            }
        }
    }
    thread_local! {
        static RB_WS: std::cell::RefCell<Option<SinkRbWs>> = const { std::cell::RefCell::new(None) };
    }
    let mut rb_guard = SinkRbGuard(Some(
        RB_WS.with(|c| c.borrow_mut().take()).unwrap_or_default(),
    ));
    let rb = rb_guard.0.as_mut().unwrap();
    let n = rec.ir.ins.len();
    rb.removed.clear();
    rb.removed.resize(n, false);
    rb.alias_d.clear();
    rb.alias_d.resize(n, NOREF);
    rb.sunk_d.clear();
    rb.sunk_d.resize(n, u32::MAX);
    let removed = &mut rb.removed;
    let alias_d = &mut rb.alias_d;
    let sunk_d = &mut rb.sunk_d;
    for (ci, c) in cands.iter().enumerate() {
        for &r in &c.remove {
            removed[r] = true;
        }
        for &(h, v) in &c.alias {
            if h < n {
                alias_d[h] = v;
            }
        }
        if c.t < n {
            sunk_d[c.t] = ci as u32;
        }
    }
    let sunk_get = |r: Ref| -> Option<usize> {
        if r < REF_BIAS || idx(r) >= n {
            return None;
        }
        let c = sunk_d[idx(r)];
        (c != u32::MAX).then_some(c as usize)
    };
    // first guard index and last guard index of every snapshot
    let nsn = rec.ir.snaps.len();
    rb.first_g.clear();
    rb.first_g.resize(nsn, usize::MAX);
    rb.last_g.clear();
    rb.last_g.resize(nsn, 0);
    let first_g = &mut rb.first_g;
    let last_g = &mut rb.last_g;
    for (i, ins) in rec.ir.ins.iter().enumerate() {
        if ins.flags & F_GUARD != 0 && !removed[i] {
            let s = aux_snap(ins.aux) as usize;
            first_g[s] = first_g[s].min(i);
            last_g[s] = last_g[s].max(i);
        }
    }
    // BUNDLE-2: the replacement guard of a `SETMT` sits at the position of the removed `LIB` with the snapshot of the removed `NE`
    let mut mt_consts: Option<(Ref, Ref)> = None;
    // (section 52: a replayed `setmetatable` gets no `__gc` guard: the parent's guard passed in the run that left through the exit the side trace
    // starts at, and no Lua code runs between that exit and the side trace's start)
    // (only the replay's own `setmetatable`: one the side trace records itself on a replayed table keeps its guard. MUTANT `resink_setmt_guard_any`:
    // every `setmetatable` of a replayed table loses it)
    let (rlo, rhi) = (
        rec.ir.replay_range.0 as usize,
        rec.ir.replay_range.1 as usize,
    );
    rb.replay_t.clear();
    rb.replay_t
        .extend(rec.ir.replay.iter().map(|&(t, _)| idx(t)));
    let replay_t = &rb.replay_t;
    let replayed = |c: &Cand| {
        c.setmt.is_some_and(|(at, _)| {
            (rlo <= at && at < rhi)
                || (mutants::active("resink_setmt_guard_any") && replay_t.contains(&c.t))
        })
    };
    for c in cands.iter().filter(|c| !replayed(c)) {
        if let (Some((at, _)), Some(ne)) = (c.setmt, c.setmt_ne) {
            let s = aux_snap(ne.aux) as usize;
            first_g[s] = first_g[s].min(at);
            last_g[s] = last_g[s].max(at);
            if mt_consts.is_none() {
                let bit = rec
                    .ir
                    .konst(KVal::Int(1i64 << (rn_core::meta::Tm::Gc as u8)));
                let z = rec.ir.konst(KVal::Int(0));
                mt_consts = Some((bit, z));
            }
        }
    }
    // a store between the first and the last guard of one snapshot would make "the contents before the snapshot"
    // ambiguous (TR3a says it cannot happen): unsink every table that has one
    let mut bad = vec![false; cands.len()];
    let mut any_bad = false;
    {
        for s in 0..nsn {
            let fg = first_g[s];
            let lg = last_g[s];
            if fg == usize::MAX || fg + 1 >= lg {
                continue;
            }
            let (st, len) = rec.ir.snaps[s].map;
            for e in &rec.ir.snapmap[st as usize..st as usize + usize::from(len)] {
                if let Some(ci) = sunk_get(e.r) {
                    if !bad[ci] && cands[ci].events.iter().any(|ev| fg < ev.at && ev.at < lg) {
                        bad[ci] = true;
                        any_bad = true;
                    }
                }
            }
        }
    }

    if any_bad {
        let keep: Vec<Cand> = cands
            .iter()
            .enumerate()
            .filter(|&(i, _)| !bad[i])
            .map(|(_, c)| c.clone())
            .collect();
        if keep.is_empty() {
            return Ok(Vec::new());
        }
        return rebuild(rec, &keep, sinkdead);
    }
    pt = super::phase::p1(50, pt);
    // ---- new instruction list ----
    // BUNDLE-2: the replacement guards of the `SETMT`s (3 instructions each) are emitted before the first kept instruction behind the removed `NE`
    let mut guards: Vec<(usize, usize)> = cands
        .iter()
        .enumerate()
        .filter(|&(_, c)| !replayed(c))
        .filter_map(|(ci, c)| c.setmt.map(|(at, _)| (at + 1, ci)))
        .collect();
    guards.sort_unstable();
    // Section 113C: a kept load of the flags of the metatable behind a replacement guard is that guard's load (the recorder merges the
    // header loads while it records, and this pass makes a new one: nothing merges it later): `dup[i]` = the guard whose `FLOAD` the
    // kept instruction `i` is. Up to the next op that is not header-safe.
    let mut dup: Vec<u32> = Vec::new();
    if !guards.is_empty() {
        let canon = |mut r: Ref| -> Ref {
            for _ in 0..64 {
                if r < REF_BIAS {
                    break;
                }
                let hit = alias_d.get(idx(r)).copied().filter(|&a| a != NOREF);
                match hit {
                    Some(a) => r = a,
                    None => break,
                }
            }
            r
        };
        for (g, &(at, ci)) in guards.iter().enumerate() {
            let Some((_, mt)) = cands[ci].setmt else {
                continue;
            };
            let mt = canon(mt);
            for i in at..n {
                if removed[i] {
                    continue;
                }
                let x = &rec.ir.ins[i];
                if !super::opt_mem::header_safe(x.op) || matches!(x.op, TOp::Loop | TOp::Phi) {
                    break;
                }
                if x.op == TOp::Fload
                    && x.b == Field::Flags as Ref
                    && x.t == Ty::U32
                    && x.aux == 0
                    && x.flags == 0
                    && canon(x.a) == mt
                {
                    if dup.is_empty() {
                        dup = vec![u32::MAX; n];
                    }
                    if dup[i] == u32::MAX {
                        dup[i] = g as u32;
                    }
                }
            }
        }
    }
    let mut newidx: Vec<Option<usize>> = vec![None; n];
    let mut order: Vec<usize> = Vec::new();
    {
        let (mut extra, mut gi) = (0usize, 0usize);
        let mut gpos: Vec<usize> = Vec::with_capacity(guards.len());
        for i in 0..n {
            if !removed[i] {
                while gi < guards.len() && guards[gi].0 < i {
                    gpos.push(order.len() + extra);
                    extra += 3;
                    gi += 1;
                }
                match dup.get(i) {
                    // (the guard's sequence starts with its `FLOAD`; a guard is emitted in front of the first kept instruction behind it)
                    Some(&g) if g != u32::MAX && (g as usize) < gpos.len() => {
                        newidx[i] = Some(gpos[g as usize]);
                    }
                    _ => {
                        newidx[i] = Some(order.len() + extra);
                        order.push(i);
                    }
                }
            }
        }
    }
    fn resolve(r: Ref, alias_d: &[Ref], newidx: &[Option<usize>]) -> Result<Ref, String> {
        if r < REF_BIAS {
            return Ok(r);
        }
        let mut r = r;
        for _ in 0..64 {
            let i = idx(r);
            let hit = alias_d.get(i).copied().filter(|&a| a != NOREF);
            if let Some(a) = hit {
                r = a;
                if r < REF_BIAS {
                    return Ok(r);
                }
                continue;
            }
            return match newidx[i] {
                Some(k) => Ok(ref_of(k)),
                None => Err(format!("sink: reference to the removed instruction {i}")),
            };
        }
        Err("sink: alias chain".into())
    }
    let mut heads = [NOREF; TOp::COUNT];
    let mut out: Vec<Ins> = Vec::with_capacity(order.len() + 3 * cands.len());
    // BUNDLE-2: the replacement guards, emitted before the first kept instruction behind the removed `NE`
    let mut next_guard = 0usize;
    for &o in order.iter().chain(std::iter::once(&usize::MAX)) {
        while next_guard < guards.len() && guards[next_guard].0 < o {
            let c = &cands[guards[next_guard].1];
            next_guard += 1;
            let (Some((_, mt)), Some(ne), Some((bit, z))) = (c.setmt, c.setmt_ne, mt_consts) else {
                return Err("sink: setmt without constants".into());
            };
            let mtr = resolve(mt, &alias_d, &newidx)?;
            let flags_ref = ref_of(out.len());
            let band_ref = ref_of(out.len() + 1);
            let seq = [
                Ins {
                    op: TOp::Fload,
                    t: Ty::U32,
                    flags: 0,
                    a: mtr,
                    b: Field::Flags as Ref,
                    prev: NOREF,
                    aux: 0,
                },
                // (MUTANT `sinkmt_gc_guard_skip`: the guard tests a bit that is always set)
                Ins {
                    op: TOp::Band,
                    t: Ty::I64,
                    flags: 0,
                    a: flags_ref,
                    b: if mutants::active("sinkmt_gc_guard_skip") {
                        z
                    } else {
                        bit
                    },
                    prev: NOREF,
                    aux: 0,
                },
                Ins {
                    op: TOp::Ne,
                    t: Ty::I64,
                    flags: ne.flags,
                    a: band_ref,
                    b: z,
                    prev: NOREF,
                    aux: ne.aux,
                },
            ];
            for mut g in seq {
                if mutants::active("sinkmt_gc_guard_skip") && g.op == TOp::Ne {
                    g.op = TOp::Eq; // (a guard that always holds: `0 == 0`)
                }
                g.prev = heads[g.op as usize];
                heads[g.op as usize] = ref_of(out.len());
                out.push(g);
            }
        }
        if o == usize::MAX {
            break;
        }
        let mut i = rec.ir.ins[o];
        // (the candidate allocated at `o`)
        let cand = sunk_get(ref_of(o))
            .filter(|_| !mutants::active("cspeed_sink_cand_miss"))
            .map(|ci| &cands[ci]);
        if let Some(c) = cand {
            i = Ins {
                op: TOp::Tvirt,
                t: Ty::Nil,
                flags: 0,
                a: NOREF,
                b: NOREF,
                prev: NOREF,
                // (section 52: a replayed table was charged by the parent's `TVIRT` already)
                aux: if mutants::active("sink_vbytes_zero")
                    || rec.ir.replay.iter().any(|&(t, _)| idx(t) == c.t)
                {
                    0
                } else {
                    c.vbytes
                },
            };
        } else {
            let (ra, rb) = i.op.ref_operands();
            if ra {
                i.a = resolve(i.a, &alias_d, &newidx)?;
            }
            if rb {
                i.b = resolve(i.b, &alias_d, &newidx)?;
            }
            if let Some(v) = i.third() {
                i.aux = i.aux_with_third(resolve(v, &alias_d, &newidx)?);
            }
        }
        i.prev = heads[i.op as usize];
        heads[i.op as usize] = ref_of(out.len());
        out.push(i);
    }
    pt = super::phase::p1(51, pt);
    // ---- snapshots ----
    #[derive(Default)]
    struct SinkSnapWs {
        map: Vec<SnapEntry>,
        hk_m: Vec<Ref>,
        grp_m: Vec<Option<(usize, bool, usize, usize)>>,
        sorted: Vec<bool>,
        first_v: Vec<(usize, u16)>,
        dead_c: Vec<(usize, bool)>,
        fr_off: Vec<u32>,
        dead_seen: Vec<(usize, usize)>,
    }
    thread_local! {
        static SNAP_WS: std::cell::RefCell<Option<SinkSnapWs>> = const { std::cell::RefCell::new(None) };
    }
    struct WsGuard(Option<SinkSnapWs>);
    impl Drop for WsGuard {
        fn drop(&mut self) {
            if let Some(ws) = self.0.take() {
                SNAP_WS.with(|c| *c.borrow_mut() = Some(ws));
            }
        }
    }
    let mut wg = WsGuard(Some(
        SNAP_WS.with(|c| c.borrow_mut().take()).unwrap_or_default(),
    ));
    let ws = wg.0.as_mut().unwrap();
    let old_map = std::mem::take(&mut rec.ir.snapmap);
    let mut new_map = std::mem::take(&mut ws.map);
    new_map.clear();
    let need_map = old_map.len();
    let map_cap = new_map.capacity();
    if map_cap < need_map {
        new_map.reserve(need_map - map_cap);
    }
    // Section 85.1 (`SINKD`): per candidate, its header constant and the last field group it wrote (the number of its stores
    // before the snapshot's first guard, whether the metatable entry was written, and where the group's entries are in `new_map`): a
    // snapshot with the same store prefix copies the group (the group is a function of that prefix: `events` are in program order); the
    // candidate -> group slot map of a snapshot is a short list instead of a hash map
    ws.hk_m.clear();
    ws.hk_m.resize(cands.len(), NOREF);
    let hk_m = &mut ws.hk_m;
    ws.grp_m.clear();
    ws.grp_m.resize(cands.len(), None);
    let grp_m = &mut ws.grp_m;
    ws.sorted.clear();
    ws.sorted.extend(
        cands
            .iter()
            .map(|c| c.events.windows(2).all(|w| w[0].at <= w[1].at)),
    );
    let sorted = &ws.sorted;
    let first_v = &mut ws.first_v;
    first_v.clear();
    let dead_c = &mut ws.dead_c;
    dead_c.clear();
    // Section 120A (S3): the start of every snapshot's frame links (`snap::frame_links` sums the earlier snapshots' counts per call) and the
    // caller frames of the liveness of the previous snapshot
    let fr_off = &mut ws.fr_off;
    fr_off.clear();
    let fr_cap = fr_off.capacity();
    if fr_cap < nsn + 1 {
        fr_off.reserve(nsn + 1 - fr_cap);
    }
    fr_off.push(0);
    for sn in &rec.ir.snaps {
        fr_off.push(fr_off.last().copied().unwrap_or(0) + u32::from(sn.nframes));
    }
    let mut memo = LiveMemo::default();
    let dead_seen = &mut ws.dead_seen;
    dead_seen.clear();
    #[allow(clippy::needless_range_loop)]
    // `s` also indexes the snapshot table, `last_g` and the output
    for s in 0..nsn {
        let (st, len) = rec.ir.snaps[s].map;
        let at = new_map.len();
        first_v.clear();
        // Section 111A.3 (`sinkdead`): the candidates of this snapshot that only dead slots name: no group, `nil` in their slots
        dead_c.clear();
        if sinkdead && !mutants::active("sinkdead_never") {
            let win = &old_map[st as usize..st as usize + usize::from(len)];
            let mut live: Option<Option<SnapLive>> = None;
            // Section 120A (S3): one pass over the map (it was a pass per named table): a table is dead when every slot naming it is
            // (MUTANT `sinkdead_any_slot`: one dead slot is enough)
            let any = mutants::active("sinkdead_any_slot");
            let lk = &rec.ir.frames[fr_off[s] as usize..fr_off[s + 1] as usize];
            for e in win {
                let Some(ci) = sunk_get(e.r) else { continue };
                let sl = live.get_or_insert_with(|| SnapLive::new(rec, s, lk, &mut memo));
                let Some(sl) = sl else {
                    dead_c.clear();
                    break;
                };
                let d = sl.dead(e.slot);
                if let Some(k) = dead_c.iter().position(|x| x.0 == ci) {
                    if any {
                        dead_c[k].1 |= d;
                    } else {
                        dead_c[k].1 &= d;
                    }
                } else {
                    dead_c.push((ci, d));
                }
            }
        }
        for e in &old_map[st as usize..st as usize + usize::from(len)] {
            if let Some(ci) = sunk_get(e.r) {
                if dead_c.iter().any(|x| x.0 == ci && x.1) {
                    if first_g[s] != usize::MAX && !dead_seen.contains(&(s, ci)) {
                        dead_seen.push((s, ci));
                    }
                    let nil = rec.ir.konst(KVal::Pri(Ty::Nil));
                    new_map.push(SnapEntry {
                        slot: e.slot,
                        r: nil,
                        flags: 0,
                    });
                    continue;
                }
                let seen = first_v.iter().find(|x| x.0 == ci).map(|x| x.1);
                if let Some(fs) = seen {
                    let k = rec.ir.konst(KVal::Int(i64::from(fs)));
                    new_map.push(SnapEntry {
                        slot: e.slot,
                        r: k,
                        flags: SNAP_SALIAS,
                    });
                    continue;
                }
                first_v.push((ci, e.slot));
                let c = &cands[ci];
                let g = first_g[s];
                if g != usize::MAX && g <= c.t {
                    return Err(format!(
                        "sink: snapshot {s} names a table before its allocation"
                    ));
                }
                let hk = match hk_m.get(ci) {
                    Some(&k) if k != NOREF => k,
                    _ => {
                        let k = rec
                            .ir
                            .konst(KVal::Int(i64::from(c.b) | i64::from(c.c) << 16));
                        if let Some(m) = hk_m.get_mut(ci) {
                            *m = k;
                        }
                        k
                    }
                };
                new_map.push(SnapEntry {
                    slot: e.slot,
                    r: hk,
                    flags: SNAP_SUNK,
                });
                let with_mt = c.setmt.is_some_and(|(at, _)| g != usize::MAX && g > at);
                let pfx = if sorted[ci] {
                    // (MUTANT `sinkd_group_any`: the prefix length is not part of the key)
                    if mutants::active("sinkd_group_any") {
                        0
                    } else {
                        c.events.partition_point(|ev| ev.at < g)
                    }
                } else {
                    usize::MAX
                };
                if let Some((_, _, gs, gl)) = grp_m
                    .get(ci)
                    .copied()
                    .flatten()
                    .filter(|&(p, m, _, _)| pfx != usize::MAX && p == pfx && m == with_mt)
                {
                    new_map.extend_from_within(gs..gs + gl);
                    continue;
                }
                let gstart = new_map.len();
                // the contents: inserted keys in insertion order with their latest value before the snapshot
                let mut keys: Vec<(Ref, Ref, Ref)> = Vec::new();
                for ev in c.events.iter().filter(|ev| ev.at < g) {
                    if ev.insert {
                        keys.push((ev.key, ev.val, ev.kind));
                    } else if let Some(k) = keys.iter_mut().find(|(k, _, _)| *k == ev.key) {
                        if !mutants::active("sink_store_order") {
                            k.1 = ev.val;
                            k.2 = ev.kind;
                        }
                    }
                }
                for (k, v, kind) in keys {
                    let v = resolve(v, &alias_d, &newidx)?;
                    new_map.push(SnapEntry {
                        slot: SNAP_PSEUDO,
                        r: k,
                        flags: SNAP_SFKEY,
                    });
                    new_map.push(SnapEntry {
                        slot: SNAP_PSEUDO,
                        r: v,
                        flags: SNAP_SFVAL,
                    });
                    // section 108.1: a dynamic-number field restores by its kind
                    if kind != NOREF && !mutants::active("numw_sink_kind_skip") {
                        new_map.push(SnapEntry {
                            slot: SNAP_PSEUDO,
                            r: resolve(kind, &alias_d, &newidx)?,
                            flags: SNAP_NKIND,
                        });
                    }
                }
                // BUNDLE-2: the metatable, when the snapshot is taken after the `SETMT` (a guard of this snapshot behind it)
                if let Some((at, mt)) = c.setmt {
                    if g != usize::MAX && g > at {
                        new_map.push(SnapEntry {
                            slot: SNAP_PSEUDO,
                            r: resolve(mt, &alias_d, &newidx)?,
                            flags: SNAP_SMT,
                        });
                    }
                }
                if pfx != usize::MAX {
                    if let Some(m) = grp_m.get_mut(ci) {
                        *m = Some((pfx, with_mt, gstart, new_map.len() - gstart));
                    }
                }
            } else {
                new_map.push(SnapEntry {
                    r: resolve(e.r, &alias_d, &newidx)?,
                    ..*e
                });
            }
        }
        rec.ir.snaps[s].map = (at as u32, (new_map.len() - at) as u16);
    }
    rec.ir.snapmap = new_map;
    rec.ir.ins = out;
    let dead_n = dead_seen.len() as u64;
    ws.map = old_map;
    drop(wg);
    if dead_n != 0 {
        DEAD_GROUPS.fetch_add(dead_n, Ordering::Relaxed);
    }
    // ---- writeback ----
    let wb = std::mem::take(&mut rec.writeback);
    for e in wb {
        if sunk_get(e.r).is_some() {
            continue; // a dead slot (checked by `analyse`)
        }
        rec.writeback.push(SnapEntry {
            r: resolve(e.r, &alias_d, &newidx)?,
            ..e
        });
    }
    super::phase::p1(52, pt);
    Ok(cands.iter().map(|c| c.t).collect())
}

/// Section 191AZ: the tally of why the sunk tables of a materialising exit are not replayed into its side trace (`jit-knobs` builds with
/// `RUSTYNAIL_JIT_REPLAY_DIAG=1`; printed by `RUSTYNAIL_JIT_VERBOSE`): per exit snapshot the reason recorded when its side recording started
/// ([`diag::side_ctx`]) and the number of materialisations of its tables ([`diag::mat`]).
#[cfg(feature = "jit-knobs")]
pub mod diag {
    use super::super::exit::ExitSnap;
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    #[derive(Default)]
    struct Ent {
        ctx: &'static str,
        why: &'static str,
        state: &'static str,
        calls: u64,
        tables: u64,
        pc: u32,
        nsunk: usize,
        nf: usize,
    }

    static MAP: Mutex<Option<HashMap<usize, Ent>>> = Mutex::new(None);

    thread_local! {
        /// The line of the last refusal of `analyse`.
        pub static EARLY: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
        /// The line of the last refusal of `analyse`.
        pub static REJ_LINE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        /// `TNEW` index to the refusing line, of the current trial run.
        pub static REJ_MAP: std::cell::RefCell<std::collections::HashMap<usize, u32>> = std::cell::RefCell::new(std::collections::HashMap::new());
        /// The `TNEW`s the trial run sank.
        pub static SUNK_NOW: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    static OUTCOME: Mutex<Option<std::collections::BTreeMap<String, u64>>> = Mutex::new(None);

    /// `analyse` refused the table at `t`.
    pub fn note_rej(t: usize) {
        let l = REJ_LINE.with(std::cell::Cell::get);
        REJ_MAP.with(|m| {
            m.borrow_mut().insert(t, l);
        });
    }

    /// The trial run of a replaying side trace ended: `all` replayed tables stayed sunk, or the line that refused each table that did not.
    pub fn replay_outcome(all: bool, replay: &[(super::Ref, u16)], sunk: &[usize]) {
        let mut g = OUTCOME.lock().unwrap();
        let m = g.get_or_insert_with(Default::default);
        if all {
            *m.entry("resunk (replay kept)".into()).or_default() += 1;
            return;
        }
        for &(t, _) in replay {
            let i = super::idx(t);
            if sunk.contains(&i) {
                continue;
            }
            let l = REJ_MAP.with(|r| r.borrow().get(&i).copied());
            let key = match l {
                Some(0) => "refused by a `?` in analyse".to_string(),
                Some(l) => format!("refused at sink.rs:{l}"),
                None => format!("not a candidate: {}", EARLY.with(std::cell::Cell::get)),
            };
            *m.entry(key).or_default() += 1;
        }
        *m.entry("replay reverted (side traces)".into()).or_default() += 1;
    }

    /// The outcome lines.
    pub fn outcome_report() -> String {
        let g = OUTCOME.lock().unwrap();
        let mut s = String::new();
        if let Some(m) = g.as_ref() {
            for (k, n) in m {
                s += &format!("[trace] replay-diag side trace: {k}: {n}\n");
            }
        }
        s
    }

    /// Is the tally on?
    pub fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("RUSTYNAIL_JIT_REPLAY_DIAG").is_some())
    }

    fn ent<'a>(m: &'a mut Option<HashMap<usize, Ent>>, s: &ExitSnap) -> &'a mut Ent {
        m.get_or_insert_with(HashMap::new)
            .entry(s as *const ExitSnap as usize)
            .or_default()
    }

    /// The side recording of exit snapshot `s` started with replay verdict `ctx`.
    pub fn side_ctx(s: &ExitSnap, ctx: &'static str) {
        let mut g = MAP.lock().unwrap();
        let e = ent(&mut g, s);
        e.ctx = ctx;
        e.pc = s.pc;
        e.nsunk = s.sunk.len();
        e.nf = s.frames.len();
    }

    /// `s` materialised its tables once.
    pub fn mat(s: &ExitSnap, state: &'static str) {
        let mut g = MAP.lock().unwrap();
        let e = ent(&mut g, s);
        e.calls += 1;
        e.tables += s.sunk.len() as u64;
        e.pc = s.pc;
        e.nsunk = s.sunk.len();
        e.nf = s.frames.len();
        e.why = super::super::exit::replay_tabs_why(s).err().unwrap_or("ok");
        e.state = state;
    }

    /// The report: materialisations by side-start verdict, by snapshot-intrinsic condition, and the busiest snapshots.
    pub fn report() -> String {
        let g = MAP.lock().unwrap();
        let Some(m) = g.as_ref() else {
            return outcome_report();
        };
        let mut by_ctx: std::collections::BTreeMap<&str, (u64, u64)> = Default::default();
        let mut by_why: std::collections::BTreeMap<&str, (u64, u64)> = Default::default();
        let mut by_state: std::collections::BTreeMap<&str, (u64, u64)> = Default::default();
        let mut tot = 0u64;
        for e in m.values().filter(|e| e.calls > 0) {
            let c = if e.ctx.is_empty() {
                "no-side-attempt"
            } else {
                e.ctx
            };
            let x = by_ctx.entry(c).or_default();
            x.0 += e.calls;
            x.1 += e.tables;
            let z = by_state.entry(e.state).or_default();
            z.0 += e.calls;
            z.1 += e.tables;
            let y = by_why.entry(e.why).or_default();
            y.0 += e.calls;
            y.1 += e.tables;
            tot += e.calls;
        }
        let outcome = outcome_report();
        let mut s = format!("[trace] replay-diag: materialising exits {tot}\n");
        for (k, (c, t)) in &by_ctx {
            s += &format!("[trace] replay-diag side-start verdict {k}: exits {c} tables {t}\n");
        }
        for (k, (c, t)) in &by_state {
            s += &format!("[trace] replay-diag cells at the exit {k}: exits {c} tables {t}\n");
        }
        for (k, (c, t)) in &by_why {
            s += &format!("[trace] replay-diag snapshot condition {k}: exits {c} tables {t}\n");
        }
        let mut v: Vec<_> = m.values().filter(|e| e.calls > 0).collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.calls));
        for e in v.iter().take(12) {
            s += &format!(
                "[trace] replay-diag top: pc {} sunk {} frames {} exits {} verdict {} cond {} state {}\n",
                e.pc,
                e.nsunk,
                e.nf,
                e.calls,
                if e.ctx.is_empty() { "-" } else { e.ctx },
                e.why,
                e.state
            );
        }
        s + &outcome
    }
}
