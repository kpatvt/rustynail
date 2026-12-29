//! Section 134C.1 (`RA2`): the register allocator of the traces the fused pass does not take (looped roots,
//! lazy-region side traces, carried links) written again in the style of LuaJIT's `lj_asm.c`: the same backward scan and the same decisions as
//! [`ra::allocate_hinted`], over one packed record per value (register, hint, flags, pin count and the value's spill slots inline) and
//! per-trace arrays kept in a workspace that is reused from compile to compile, so that a compile allocates nothing but its result. The
//! set-up walks of the old entry (validation, fusion, snapshot first / last guards, clobbers, definitions, operand lists, the snapshot-only
//! marks) are two forward walks.
//!
//! The result is the old allocator's, bit for bit: `ccheck=1` compares the two on every compile (`cspeed=0` runs the old path), and every
//! configuration this core does not reproduce goes to the old allocator unchanged: seeded random choices (`+randra`), an active mutant of the
//! old allocator, the levers `RA` / `M1` off, invalid IR (the old allocator produces the exact error), allocation failures (`Pressure`,
//! `Spill`: the old allocator fails the same way), a value with more than three spill slots of one kind.

use super::ir::*;
use super::mutants;
use super::ra::{
    self, Allocation, CallClobber, CallSite, InsBuf, Loc, Move, RaOpts, Reload, SnapLocs, GPR_POOL,
    GPR_POOL_MASK, MAX_PHI, NGPR, NGPR_CLOBBERED, NXMM, RAPOL_CALLSPILL, RAPOL_RBP, RAPOL_VICTIM,
    SCRATCH_SPILL,
};

const NOREG: u8 = 255;
const NONE: u32 = u32::MAX;
/// `fuse_field_cmps` bits ([`W::fcf`]): a candidate at its definition, killed by a use, used by its `BAND`.
const FC_CAND: u8 = 1;
const FC_KILL: u8 = 2;
const FC_BANDUSER: u8 = 4;

/// Unchecked indexing of the hot arrays (checked in debug builds).
macro_rules! at {
    ($v:expr, $i:expr) => {{
        let i: usize = $i;
        debug_assert!(i < $v.len());
        // SAFETY: `i < len` (debug-asserted; every index is an instruction / snapshot / register number below the array's length,
        // which the set-up sized to the trace).
        unsafe { $v.get_unchecked(i) }
    }};
}
macro_rules! at_mut {
    ($v:expr, $i:expr) => {{
        let i: usize = $i;
        debug_assert!(i < $v.len());
        // SAFETY: as `at!`.
        unsafe { $v.get_unchecked_mut(i) }
    }};
}

/// Up to three spill slots of a value, in order (more: the core bails out to the old allocator).
#[derive(Clone, Copy, Default)]
struct Sl {
    n: u8,
    a: [u16; 3],
}

impl Sl {
    #[inline(always)]
    fn push(&mut self, s: u16, bail: &mut bool) {
        if self.n < 3 {
            self.a[usize::from(self.n)] = s;
            self.n += 1;
        } else {
            *bail = true;
        }
    }
    #[inline(always)]
    fn first(&self) -> Option<u16> {
        (self.n > 0).then_some(self.a[0])
    }
    #[inline(always)]
    fn s(&self) -> &[u16] {
        &self.a[..usize::from(self.n)]
    }
}

/// The allocator state of one value, packed.
#[derive(Clone, Copy)]
struct V {
    reg: u8,
    hint: u8,
    fixed: bool,
    slot_home: bool,
    weak_only: bool,
    x: bool,
    def: bool,
    carried: bool,
    idxbase: bool,
    pins: u32,
    slots: Sl,
    perm: Sl,
}

const V0: V = V {
    reg: NOREG,
    hint: NOREG,
    fixed: false,
    slot_home: false,
    weak_only: false,
    x: false,
    def: false,
    carried: false,
    idxbase: false,
    pins: 0,
    slots: Sl { n: 0, a: [0; 3] },
    perm: Sl { n: 0, a: [0; 3] },
};

/// The workspace: every per-trace array of the allocator, kept across compiles.
#[derive(Default)]
struct W {
    v: Vec<V>,
    fused: Vec<bool>,
    opr: Vec<[Ref; 3]>,
    snap_first: Vec<u32>,
    snap_last: Vec<u32>,
    real: Vec<bool>,
    snapped: Vec<bool>,
    /// `fuse_field_cmps` per instruction: [`FC_CAND`], [`FC_KILL`], [`FC_BANDUSER`]; and its fused-compare users (saturating).
    fcf: Vec<u8>,
    fcu: Vec<u8>,
    pinned_by: Vec<Vec<(u32, u32)>>,
    open: Vec<u32>,
    free_slots: Vec<u16>,
    deferred: Vec<u16>,
    end_loc: Vec<Loc>,
    phis: Vec<usize>,
    top: Vec<([Loc; 6], u8)>,
    invariants: Vec<usize>,
    rc: Vec<u32>,
    sc: Vec<u32>,
    cands: Vec<usize>,
    ends: Vec<Ref>,
}

thread_local! {
    static WS: std::cell::Cell<Option<Box<W>>> = const { std::cell::Cell::new(None) };
}

fn refill<T: Clone>(v: &mut Vec<T>, n: usize, x: T) {
    v.clear();
    v.resize(n, x);
}

#[inline(always)]
fn idx(r: Ref) -> usize {
    usize::from(r - REF_BIAS)
}

#[inline(always)]
fn rf(i: usize) -> Ref {
    REF_BIAS + i as Ref
}

#[inline(always)]
fn rloc(x: bool, r: u8) -> Loc {
    if x {
        Loc::X(r)
    } else {
        Loc::G(r)
    }
}

/// Is the configuration one this core reproduces? (Else the caller runs the old allocator.)
#[inline]
pub fn applies(opts: &RaOpts) -> bool {
    opts.randra.is_none() && !mutants::any_active()
}

/// [`ra::allocate_hinted`] by the new core: `None` when the core leaves the trace to the old allocator (see the module doc).
pub fn allocate(
    ir: &TraceIr,
    end_uses: &[Ref],
    end_hints: &[Loc],
    opts: &RaOpts,
) -> Option<Allocation> {
    let mut w = WS.with(|c| c.take()).unwrap_or_default();
    let r = setup_and_run(&mut w, ir, end_uses, end_hints, opts);
    WS.with(|c| c.set(Some(w)));
    r
}

fn setup_and_run(
    w: &mut W,
    ir: &TraceIr,
    end_uses: &[Ref],
    end_hints: &[Loc],
    opts: &RaOpts,
) -> Option<Allocation> {
    let n = ir.ins.len();
    let nk = ir.k.len();
    let ns = ir.snaps.len();
    let l = ir.loop_at.map(idx);
    if let Some(l) = l {
        if l >= n || ir.ins[l].op != TOp::Loop {
            return None;
        }
    }
    // ---- walk 1: validation, PHIs, fusion candidates (and all of `fuse_field_cmps` but the snapshot kills), clobbers, the carried loads ----
    w.phis.clear();
    refill(&mut w.fused, n, false);
    refill(&mut w.v, n, V0);
    let fcf = opts.fcfuse;
    if fcf {
        refill(&mut w.fcf, n, 0);
        refill(&mut w.fcu, n, 0);
    }
    let flags_f = Field::Flags as Ref;
    let mut any_ix = false;
    let mut any_fc = false;
    let mut any_carried = false;
    let rbp = opts.xregs & 1 != 0 || opts.pol & RAPOL_RBP != 0;
    let mut avail_g: u16 = 0x17F
        | (u16::from(rbp) << 9)
        | if ir.rec_call.is_some() || ir.rec_ret.is_some() {
            0
        } else {
            u16::from(opts.xregs >> 1 & 1) << 10
        };
    let mut avail_x: u16 = 0xFFFF;
    if let Some(r) = opts.reserve_gpr {
        if !GPR_POOL.contains(&r) || r >= NGPR_CLOBBERED as u8 {
            return None;
        }
        avail_g &= !(1u16 << r);
    }
    let chk = |r: Ref, i: usize, fwd_ok: bool| -> bool {
        if r == NOREF {
            return false;
        }
        if r < REF_BIAS {
            usize::from(r) <= nk
        } else {
            !(idx(r) >= n || (idx(r) >= i && !fwd_ok))
        }
    };
    for i in 0..n {
        let ins = *at!(ir.ins, i);
        match ins.op {
            TOp::Loop if l != Some(i) => return None,
            TOp::Phi => {
                let lp = l?;
                if i != lp + 1 + w.phis.len() {
                    return None;
                }
                w.phis.push(i);
            }
            _ => {}
        }
        let (ra_, rb_) = ins.op.ref_operands();
        let ok = match ins.op {
            TOp::Phi => chk(ins.a, i, false) && chk(ins.b, i, true),
            TOp::Loop | TOp::Poll => true,
            TOp::Tset => {
                chk(ins.a, i, false) && chk(ins.b, i, false) && chk(ins.aux as Ref, i, false)
            }
            TOp::Concat => {
                chk(ins.a, i, false)
                    && chk(ins.b, i, false)
                    && (ins.aux == 0 || chk(ins.aux as Ref, i, false))
            }
            TOp::Lib => {
                chk(ins.a, i, false)
                    && chk(ins.b, i, false)
                    && (ins.aux >> 8 == 0 || chk((ins.aux >> 8) as Ref, i, false))
            }
            TOp::Calln => chk(ins.a, i, false) && (ins.b == NOREF || chk(ins.b, i, false)),
            TOp::Neg
            | TOp::Bnot
            | TOp::Fneg
            | TOp::Fabs
            | TOp::Fsqrt
            | TOp::Ffloor
            | TOp::ConvNumInt
            | TOp::F2iExact
            | TOp::Aload
            | TOp::Uload
            | TOp::Hload
            | TOp::Uvrel
            | TOp::Uvge
            | TOp::Fload => chk(ins.a, i, false),
            _ => {
                (!ra_ || chk(ins.a, i, false))
                    && (!rb_ || ra::is_kconst(ins.op) || chk(ins.b, i, false))
            }
        };
        if !ok {
            return None;
        }
        *at_mut!(w.fused, i) = matches!(ins.op, TOp::Aref | TOp::Uref)
            || (opts.hkaddr && ins.op == TOp::Hrefk && TraceIr::is_ins(ins.a));
        // (`fuse_index_adds` has nothing to do without a candidate)
        any_ix |= ins.op == TOp::Add
            && ins.t == Ty::Int
            && TraceIr::is_ins(ins.a)
            && ir
                .as_int(ins.b)
                .is_some_and(|c| c.unsigned_abs() <= ra::IXFUSE_MAX as u64);
        if fcf {
            // `fuse_field_cmps` in the same walk: the candidate at its definition, the kills and the counted users at the uses (a kill of a
            // forward ref, a PHI's body value, is a bit of its own that the later definition does not clear)
            let fl = |r: Ref| TraceIr::is_ins(r) && idx(r) < n;
            let a = ins.a;
            let b = ins.b;
            let cand = (ins.op == TOp::Fload && TraceIr::is_ins(a) && ra::fcfuse_field(b))
                || (ins.op == TOp::Band
                    && fl(a)
                    && ir.at(a).op == TOp::Fload
                    && ir.at(a).b == flags_f
                    && TraceIr::is_ins(ir.at(a).a)
                    && !TraceIr::is_ins(b)
                    && ir.as_int(b).is_some_and(|c| (1..=255).contains(&c)));
            if cand {
                *at_mut!(w.fcf, i) |= FC_CAND;
                any_fc = true;
            }
            let kill = |f: &mut Vec<u8>, r: Ref| {
                if fl(r) {
                    *at_mut!(f, idx(r)) |= FC_KILL;
                }
            };
            if ins.op == TOp::Phi {
                kill(&mut w.fcf, a);
                kill(&mut w.fcf, b);
            } else {
                if ra_ {
                    let ok = fl(a)
                        && idx(a) + 1 == i
                        && *at!(w.fcf, idx(a)) & (FC_CAND | FC_KILL) == FC_CAND
                        && match (ins.op, ir.at(a).op) {
                            (TOp::Band, TOp::Fload) => !TraceIr::is_ins(b),
                            (TOp::Eq | TOp::Ne, TOp::Band) => {
                                !TraceIr::is_ins(b) && b != NOREF && ir.as_int(b) == Some(0)
                            }
                            (TOp::Eq | TOp::Ne, TOp::Fload) => {
                                !TraceIr::is_ins(b)
                                    && b != NOREF
                                    && ir.as_int(b).is_some_and(|c| {
                                        let w1 = ir.at(a).b != Field::Asize as Ref;
                                        c >= 0 && c <= if w1 { 255 } else { i64::from(i32::MAX) }
                                    })
                            }
                            _ => false,
                        };
                    if ok {
                        let u = at_mut!(w.fcu, idx(a));
                        *u = u.saturating_add(1);
                        if ins.op == TOp::Band {
                            *at_mut!(w.fcf, idx(a)) |= FC_BANDUSER;
                        }
                    } else {
                        kill(&mut w.fcf, a);
                    }
                }
                if rb_ && !ra::is_kconst(ins.op) {
                    kill(&mut w.fcf, b);
                }
                if let Some(t) = ins.third() {
                    kill(&mut w.fcf, t);
                }
            }
        }
        let c = ra::op_clobbers(&ins, ir);
        avail_g &= !c.gpr;
        avail_x &= !c.xmm;
        let v = at_mut!(w.v, i);
        v.x = ins.t == Ty::Num;
        v.carried = ins.op == TOp::Sload && aux_bits(ins.aux) & SLOAD_CARRIED != 0;
        any_carried |= v.carried;
    }
    if w.phis.len() > MAX_PHI {
        return None;
    }
    // ---- walk 2: unfusing; the guards' snapshots: first / last guard, and at the first guard the entries unfused, checked (a value defined
    // before the guard: an unfused entry defines a value iff `defines(op, false)`), marked as snapshot reads and given to the home rule ----
    refill(&mut w.snap_first, ns, u32::MAX);
    refill(&mut w.snap_last, ns, u32::MAX);
    refill(&mut w.snapped, n, false);
    let (mut home_of, home_by_slot, home_cand) = ra::sload_homes(ir, end_uses, opts);
    let homes = !home_by_slot.is_empty();
    let unfuse = |fused: &mut Vec<bool>, r: Ref| {
        if TraceIr::is_ins(r) && idx(r) < n {
            *at_mut!(fused, idx(r)) = false;
        }
    };
    for i in 0..n {
        let ins = *at!(ir.ins, i);
        let (ra_, rb_) = ins.op.ref_operands();
        let a_ok = ra::is_mem(ins.op)
            && ins.a != ins.b
            && !(ins.op == TOp::Hstore && ins.flags & F_DYN != 0);
        if ra_ && !a_ok {
            unfuse(&mut w.fused, ins.a);
        }
        if rb_ {
            unfuse(&mut w.fused, ins.b);
        }
        if let Some(t) = ins.third() {
            if ins.op != TOp::Aref {
                unfuse(&mut w.fused, t);
            }
        }
        if ins.flags & F_GUARD != 0 {
            let s = aux_snap(ins.aux) as usize;
            if s >= ns {
                return None;
            }
            let f = at_mut!(w.snap_first, s);
            let first = *f == u32::MAX;
            if first {
                *f = i as u32;
                let (st, len) = at!(ir.snaps, s).map;
                for e in ir
                    .snapmap
                    .get(st as usize..st as usize + usize::from(len))?
                {
                    let r = e.r;
                    if TraceIr::is_ins(r) {
                        let v = idx(r);
                        if v >= i || !ra::defines(at!(ir.ins, v).op, false) {
                            return None;
                        }
                        *at_mut!(w.fused, v) = false;
                        *at_mut!(w.snapped, v) = true;
                    }
                    if homes {
                        ra::home_snap_entry(
                            &mut home_of,
                            &home_by_slot,
                            &home_cand,
                            ir,
                            e,
                            opts.homes_snap,
                        );
                    }
                }
            }
            *at_mut!(w.snap_last, s) = i as u32;
        }
    }
    for &r in end_uses {
        unfuse(&mut w.fused, r);
    }
    if opts.ixfuse && any_ix {
        ra::fuse_index_adds(ir, &mut w.fused, end_uses);
    }
    // (every map entry: in range, and the snapshot kill of `fuse_field_cmps`)
    let fck = fcf && any_fc;
    for e in &ir.snapmap {
        if e.r != NOREF && e.r < REF_BIAS && usize::from(e.r) > nk {
            return None;
        }
        if TraceIr::is_ins(e.r) {
            if idx(e.r) >= n {
                return None;
            }
            if fck {
                *at_mut!(w.fcf, idx(e.r)) |= FC_KILL;
            }
        }
    }
    if fck {
        for &r in end_uses {
            if TraceIr::is_ins(r) && idx(r) < n {
                *at_mut!(w.fcf, idx(r)) |= FC_KILL;
            }
        }
        let live = |w: &W, k: usize| {
            *at!(w.fcf, k) & (FC_CAND | FC_KILL) == FC_CAND && *at!(w.fcu, k) == 1
        };
        for k in 0..n {
            let i = at!(ir.ins, k);
            if i.op == TOp::Band && live(w, k) {
                let f = idx(i.a);
                if live(w, f) {
                    *at_mut!(w.fused, k) = true;
                    *at_mut!(w.fused, f) = true;
                }
            }
        }
        for k in 0..n {
            if at!(ir.ins, k).op == TOp::Fload && live(w, k) && *at!(w.fcf, k) & FC_BANDUSER == 0 {
                *at_mut!(w.fused, k) = true;
            }
        }
    }
    // ---- walk 3: definitions, operand lists, the read marks, index bases ----
    w.opr.clear();
    w.opr.reserve(n);
    refill(&mut w.real, n, false);
    for i in 0..n {
        let ins = at!(ir.ins, i);
        let f = *at!(w.fused, i);
        at_mut!(w.v, i).def = ra::defines(ins.op, f);
        let o = ra::operand_refs(ir, &w.fused, i);
        w.opr.push(o);
        for r in o {
            if TraceIr::is_ins(r) {
                *at_mut!(w.real, idx(r)) = true;
            }
        }
        if ins.op == TOp::Phi {
            for r in [ins.a, ins.b] {
                if TraceIr::is_ins(r) {
                    *at_mut!(w.real, idx(r)) = true;
                }
            }
        }
        if matches!(ins.op, TOp::Aload | TOp::Astore) {
            let [base, index, _] = o;
            if TraceIr::is_ins(base) && TraceIr::is_ins(index) && idx(base) < n {
                at_mut!(w.v, idx(base)).idxbase = true;
            }
        }
    }
    for &r in end_uses {
        if TraceIr::is_ins(r) {
            *at_mut!(w.real, idx(r)) = true;
        }
    }
    // (section 77.6: snapshots no guard names count for the homes too; the rule only clears candidates, so the order does not matter)
    if homes {
        for si in 0..ns {
            if *at!(w.snap_first, si) == u32::MAX {
                for e in ir.snap_entries(si as u32) {
                    ra::home_snap_entry(
                        &mut home_of,
                        &home_by_slot,
                        &home_cand,
                        ir,
                        e,
                        opts.homes_snap,
                    );
                }
            }
        }
    }
    let weak: Vec<bool> = (0..n)
        .map(|i| *at!(w.snapped, i) && !*at!(w.real, i))
        .collect();
    // ---- the scan ----
    if w.pinned_by.len() < ns {
        w.pinned_by.resize_with(ns, Vec::new);
    }
    for p in &mut w.pinned_by[..ns] {
        p.clear();
    }
    w.open.clear();
    w.free_slots.clear();
    w.deferred.clear();
    w.invariants.clear();
    refill(&mut w.end_loc, n, Loc::None);
    refill(&mut w.top, w.phis.len(), ([Loc::None; 6], 0u8));
    let mut a = A {
        ir,
        w,
        opts: *opts,
        n,
        l,
        gpr: [NONE; NGPR],
        xmm: [NONE; NXMM],
        held_g: 0,
        held_x: 0,
        used_x: 0,
        avail_g,
        avail_x,
        cur_g: 0,
        cur_x: 0,
        evicted_g: 0,
        evicted_x: 0,
        cur_i: 0,
        next_slot: 0,
        home_of,
        homes: Vec::new(),
        out: InsBuf::new(n),
        snap_locs: SnapLocs::none_for(ir),
        forced: Vec::new(),
        carry: Vec::new(),
        entry_moves: Vec::new(),
        calls: Vec::new(),
        uses: None,
        end_hints,
        end_uses,
        any_carried,
        bail: false,
    };
    let r = a.run(weak);
    if a.bail {
        return None;
    }
    r.ok()
}

struct A<'a> {
    ir: &'a TraceIr,
    w: &'a mut W,
    opts: RaOpts,
    n: usize,
    l: Option<usize>,
    gpr: [u32; NGPR],
    xmm: [u32; NXMM],
    held_g: u16,
    held_x: u16,
    used_x: u16,
    avail_g: u16,
    avail_x: u16,
    cur_g: u16,
    cur_x: u16,
    evicted_g: u16,
    evicted_x: u16,
    cur_i: usize,
    next_slot: usize,
    home_of: Vec<Option<u16>>,
    homes: Vec<(u16, u16)>,
    out: InsBuf,
    snap_locs: SnapLocs,
    forced: Vec<(u32, Ref)>,
    carry: Vec<(Ref, Loc, Vec<u16>)>,
    entry_moves: Vec<Move>,
    calls: Vec<CallSite>,
    uses: Option<ra::Uses>,
    end_hints: &'a [Loc],
    end_uses: &'a [Ref],
    any_carried: bool,
    /// The core cannot reproduce this trace: the caller runs the old allocator.
    bail: bool,
}

/// `Err(())`: the old allocator decides (it fails the same way, or the core gave up).
type R<T> = Result<T, ()>;

impl A<'_> {
    #[inline(always)]
    fn holder(&self, x: bool, r: u8) -> u32 {
        if x {
            *at!(self.xmm, usize::from(r))
        } else {
            *at!(self.gpr, usize::from(r))
        }
    }

    #[inline(always)]
    fn set_holder(&mut self, x: bool, r: u8, v: u32) {
        let bit = 1u16 << r;
        if x {
            if v != NONE {
                self.used_x |= bit;
                self.held_x |= bit;
            } else {
                self.held_x &= !bit;
            }
            *at_mut!(self.xmm, usize::from(r)) = v;
        } else {
            if v != NONE {
                self.held_g |= bit;
            } else {
                self.held_g &= !bit;
            }
            *at_mut!(self.gpr, usize::from(r)) = v;
        }
    }

    #[inline(always)]
    fn take_reg(&mut self, v: usize, r: u8) {
        let x = at!(self.w.v, v).x;
        debug_assert_eq!(self.holder(x, r), NONE);
        self.set_holder(x, r, v as u32);
        at_mut!(self.w.v, v).reg = r;
    }

    #[inline(always)]
    fn free_reg(&mut self, v: usize) {
        let r = at!(self.w.v, v).reg;
        if r != NOREG {
            let x = at!(self.w.v, v).x;
            self.set_holder(x, r, NONE);
            at_mut!(self.w.v, v).reg = NOREG;
        }
    }

    #[inline(always)]
    fn new_slot(&mut self, perm: bool) -> R<u16> {
        if !perm {
            if let Some(s) = self.w.free_slots.pop() {
                return Ok(s);
            }
        }
        if self.next_slot >= usize::from(SCRATCH_SPILL) {
            return Err(());
        }
        self.next_slot += 1;
        Ok((self.next_slot - 1) as u16)
    }

    fn home_slot(&mut self, v: usize) -> R<Option<u16>> {
        let Some(a) = self.home_of.get(v).copied().flatten() else {
            return Ok(None);
        };
        let s = self.new_slot(true)?;
        at_mut!(self.w.v, v).perm.push(s, &mut self.bail);
        self.homes.push((s, a));
        Ok(Some(s))
    }

    #[inline(always)]
    fn any_slot(&self, v: usize) -> Option<u16> {
        let x = at!(self.w.v, v);
        x.perm.first().or_else(|| x.slots.first())
    }

    fn ensure_slot(&mut self, v: usize) -> R<u16> {
        if let Some(s) = self.any_slot(v) {
            return Ok(s);
        }
        if let Some(s) = self.home_slot(v)? {
            return Ok(s);
        }
        let s = self.new_slot(false)?;
        at_mut!(self.w.v, v).slots.push(s, &mut self.bail);
        Ok(s)
    }

    /// The lowest free register of the class not in `excl`, or `hint` when it is free (the old allocator's mask choice, `M1`).
    #[inline(always)]
    fn pick_free(&self, x: bool, excl_g: u16, excl_x: u16, hint: u8) -> Option<u8> {
        let m = if x {
            self.avail_x & !self.held_x & !excl_x & !self.cur_x
        } else {
            self.avail_g & !self.held_g & !excl_g & !self.cur_g & GPR_POOL_MASK
        };
        if m == 0 {
            return None;
        }
        if hint != NOREG && hint < 16 && m >> hint & 1 != 0 {
            return Some(hint);
        }
        Some(m.trailing_zeros() as u8)
    }

    fn score(&self, v: usize) -> i64 {
        let vv = at!(self.w.v, v);
        if self.opts.pol & RAPOL_VICTIM != 0 && self.l.is_some_and(|l| self.cur_i > l) {
            let mut s = self
                .uses
                .as_ref()
                .and_then(|u| u.before(v, self.cur_i))
                .map_or(v as i64, i64::from);
            if vv.weak_only {
                s -= 1_000_000;
            }
            return s;
        }
        let mut s = v as i64;
        if at!(self.ir.ins, v).op == TOp::Phi {
            s += 100_000;
        }
        if vv.weak_only {
            s -= 1_000_000;
        }
        s
    }

    fn try_evict(&mut self, x: bool, excl_g: u16, excl_x: u16) -> R<Option<u8>> {
        if self.opts.pol & RAPOL_VICTIM != 0
            && self.uses.is_none()
            && self.l.is_some_and(|l| self.cur_i > l)
        {
            let mut ends = std::mem::take(&mut self.w.ends);
            ends.clear();
            ends.extend_from_slice(self.end_uses);
            self.uses = Some(ra::Uses::build(
                self.ir,
                &self.w.fused,
                self.l,
                &self.w.phis,
                &ends,
            ));
            self.w.ends = ends;
        }
        let (avail, excl, cur) = if x {
            (self.avail_x, excl_x, self.cur_x)
        } else {
            (self.avail_g, excl_g, self.cur_g)
        };
        let mut best: Option<(i64, u8)> = None;
        let mut best_pinned: Option<(i64, u8)> = None;
        let np = if x { NXMM } else { GPR_POOL.len() };
        for k in 0..np {
            let r = if x { k as u8 } else { GPR_POOL[k] };
            if avail >> r & 1 == 0 || excl >> r & 1 != 0 || cur >> r & 1 != 0 {
                continue;
            }
            let h = self.holder(x, r);
            if h == NONE {
                continue;
            }
            let v = h as usize;
            if at!(self.w.v, v).fixed {
                continue;
            }
            let sc = self.score(v);
            let slot = if at!(self.w.v, v).pins > 0 {
                &mut best_pinned
            } else {
                &mut best
            };
            if slot.is_none_or(|(b, _)| sc < b) {
                *slot = Some((sc, r));
            }
        }
        let r = match (best, best_pinned) {
            (Some((_, r)), _) => r,
            (None, Some((_, r))) => {
                self.patch_pins(self.holder(x, r) as usize)?;
                r
            }
            (None, None) => return Ok(None),
        };
        let v = self.holder(x, r) as usize;
        self.evict(v, x, r)?;
        Ok(Some(r))
    }

    fn patch_pins(&mut self, v: usize) -> R<()> {
        let s = self.new_slot(true)?;
        at_mut!(self.w.v, v).perm.push(s, &mut self.bail);
        let mut k = 0;
        while k < self.w.open.len() {
            let si = self.w.open[k] as usize;
            let list = &mut self.w.pinned_by[si];
            let mut j = 0;
            while j < list.len() {
                let (e, pv) = list[j];
                if pv as usize == v {
                    self.snap_locs[si][e as usize] = Loc::Spill(s);
                    at_mut!(self.w.v, v).pins -= 1;
                    self.forced.push((si as u32, rf(v)));
                    list.swap_remove(j);
                } else {
                    j += 1;
                }
            }
            k += 1;
        }
        let pb = &self.w.pinned_by;
        self.w.open.retain(|&si| !pb[si as usize].is_empty());
        Ok(())
    }

    fn evict(&mut self, v: usize, x: bool, r: u8) -> R<()> {
        let slot = self.ensure_slot(v)?;
        let ci = self.cur_i;
        self.out.push_post(
            ci,
            Reload {
                reg: rloc(x, r),
                slot,
                r: rf(v),
            },
        );
        self.free_reg(v);
        if x {
            self.evicted_x |= 1 << r;
        } else {
            self.evicted_g |= 1 << r;
        }
        Ok(())
    }

    #[inline(always)]
    fn alloc_temp(
        &mut self,
        x: bool,
        excl_g: u16,
        excl_x: u16,
        hint: u8,
        must: bool,
    ) -> R<Option<u8>> {
        if let Some(r) = self.pick_free(x, excl_g, excl_x, hint) {
            return Ok(Some(r));
        }
        if must {
            return match self.try_evict(x, excl_g, excl_x)? {
                Some(r) => Ok(Some(r)),
                None => Err(()),
            };
        }
        Ok(None)
    }

    fn run(&mut self, weak: Vec<bool>) -> R<Allocation> {
        let ir = self.ir;
        if let Some(l) = self.l {
            self.make_homes(l)?;
        }
        let nphi = self.w.phis.len();
        let mut ends = std::mem::take(&mut self.w.ends);
        ends.clear();
        ends.extend(self.w.phis.iter().map(|&p| ir.ins[p].b));
        ends.extend_from_slice(self.end_uses);
        if self.any_carried {
            for k in 0..self.n {
                if at!(self.w.v, k).carried {
                    let a = at!(ir.ins, k).a;
                    if let Some(&(_, src, _)) = ir.carry_in.iter().find(|(s, _, _)| *s == a) {
                        let x = at!(self.w.v, k).x;
                        match src {
                            CarrySrc::G(n) if !x => at_mut!(self.w.v, k).hint = n,
                            CarrySrc::X(n) if x => at_mut!(self.w.v, k).hint = n,
                            _ => {}
                        }
                    }
                }
            }
        }
        for (k, &r) in ends.iter().enumerate() {
            let hint = k
                .checked_sub(nphi)
                .and_then(|j| self.end_hints.get(j).copied());
            self.end_loc_of(r, hint.unwrap_or(Loc::None))?;
        }
        self.w.ends = ends;
        for k in 0..nphi {
            let p = self.w.phis[k];
            let b = ir.ins[p].b;
            if TraceIr::is_ins(b) {
                if let Loc::G(r) | Loc::X(r) = self.w.end_loc[idx(b)] {
                    if at!(self.w.v, idx(b)).x == at!(self.w.v, p).x {
                        at_mut!(self.w.v, p).hint = r;
                    }
                }
            }
        }
        let mut i = self.n;
        while i > 0 {
            i -= 1;
            self.cur_i = i;
            self.cur_g = 0;
            self.cur_x = 0;
            self.evicted_g = 0;
            self.evicted_x = 0;
            let ins = at!(ir.ins, i);
            match ins.op {
                TOp::Loop => self.cross_loop(i)?,
                TOp::Phi => self.def_phi(i),
                TOp::Sload if aux_bits(ins.aux) & SLOAD_CARRIED != 0 => {}
                _ => self.process(i)?,
            }
            if self.opts.carry_at != 0 && i == self.opts.carry_at {
                self.capture_carry();
            }
            if self.bail {
                return Err(());
            }
        }
        if self.any_carried {
            self.capture_carried_loads();
        }
        if !self.w.open.is_empty() {
            return Err(());
        }
        let mut bm: Vec<Move> = Vec::new();
        for k in 0..nphi {
            let p = self.w.phis[k];
            let b = ir.ins[p].b;
            let src = if TraceIr::is_ins(b) {
                self.w.end_loc[idx(b)]
            } else {
                Loc::Const(b)
            };
            let (t, tn) = self.w.top[k];
            for &d in &t[..usize::from(tn)] {
                bm.push(Move { dst: d, src });
            }
        }
        let em = std::mem::take(&mut self.entry_moves);
        let mut busy = self.used_x;
        for m in bm.iter().chain(&em) {
            for l in [m.dst, m.src] {
                if let Loc::X(r) = l {
                    busy |= 1 << r;
                }
            }
        }
        let xscratch = (0..NXMM as u8).find(|&r| busy >> r & 1 == 0);
        let backedge_seq = ra::sequentialise_x(&bm, SCRATCH_SPILL, xscratch);
        let entry_seq = ra::sequentialise_x(&em, SCRATCH_SPILL, xscratch);
        let end_locs = self
            .end_uses
            .iter()
            .map(|&r| {
                if TraceIr::is_ins(r) {
                    self.w.end_loc[idx(r)]
                } else {
                    Loc::Const(r)
                }
            })
            .collect();
        let mut calls = std::mem::take(&mut self.calls);
        calls.reverse();
        let (ins, slots, reloads) = self.out.finish();
        Ok(Allocation {
            ins,
            slots,
            reloads,
            fused: self.w.fused.clone(),
            weak,
            snap_locs: std::mem::take(&mut self.snap_locs),
            forced_spills: std::mem::take(&mut self.forced),
            entry_moves: em,
            entry_seq,
            backedge_moves: bm,
            backedge_seq,
            backedge_after: self.n,
            end_locs,
            carry: std::mem::take(&mut self.carry),
            homes: std::mem::take(&mut self.homes),
            calls,
            nspill: self.next_slot as u16,
            used: std::cell::Cell::new(None),
            vouch: Vec::new(),
        })
    }

    /// Section 136X.1: the stores of instruction `i` are the spill slots of value `k` (as [`A::slot_list`], without the list).
    fn set_slot_stores(&mut self, i: usize, k: usize) {
        let v = at!(self.w.v, k);
        let a = &mut self.out.ins[i];
        a.st = self.out.slots.len() as u32;
        a.nst = u16::from(v.slots.n + v.perm.n);
        self.out.slots.extend_from_slice(v.slots.s());
        self.out.slots.extend_from_slice(v.perm.s());
    }

    fn slot_list(&self, k: usize) -> Vec<u16> {
        let v = at!(self.w.v, k);
        let mut s = Vec::with_capacity(usize::from(v.slots.n + v.perm.n));
        s.extend_from_slice(v.slots.s());
        s.extend_from_slice(v.perm.s());
        s
    }

    fn capture_carried_loads(&mut self) {
        let mut out = Vec::new();
        for k in 0..self.n {
            if !at!(self.w.v, k).carried {
                continue;
            }
            let v = at!(self.w.v, k);
            let reg = if v.reg != NOREG {
                rloc(v.x, v.reg)
            } else {
                Loc::None
            };
            let slots = self.slot_list(k);
            if reg == Loc::None && slots.is_empty() {
                continue;
            }
            out.push((rf(k), reg, slots));
        }
        if !out.is_empty() {
            self.carry = out;
        }
    }

    fn capture_carry(&mut self) {
        let ir = self.ir;
        let mut out = Vec::new();
        for k in 2..self.opts.carry_at.min(self.n) {
            if ir.ins[k].op != TOp::Sload || !at!(self.w.v, k).def {
                continue;
            }
            let v = at!(self.w.v, k);
            let reg = if v.reg != NOREG {
                rloc(v.x, v.reg)
            } else {
                Loc::None
            };
            let slots = self.slot_list(k);
            if reg == Loc::None && slots.is_empty() {
                continue;
            }
            out.push((rf(k), reg, slots));
        }
        self.carry = out;
    }

    fn make_homes(&mut self, l: usize) -> R<()> {
        let ir = self.ir;
        refill(&mut self.w.rc, l, 0);
        refill(&mut self.w.sc, l, 0);
        for j in l + 1..self.n {
            let ins = at!(ir.ins, j);
            if ins.op == TOp::Phi {
                if TraceIr::is_ins(ins.b) && idx(ins.b) < l {
                    *at_mut!(self.w.rc, idx(ins.b)) += 1;
                }
                continue;
            }
            for r in *at!(self.w.opr, j) {
                if TraceIr::is_ins(r) && idx(r) < l {
                    *at_mut!(self.w.rc, idx(r)) += 1;
                }
            }
            if ins.flags & F_GUARD != 0 {
                for e in ir.snap_entries(aux_snap(ins.aux)) {
                    if TraceIr::is_ins(e.r) && idx(e.r) < l {
                        *at_mut!(self.w.sc, idx(e.r)) += 1;
                    }
                }
            }
        }
        for &r in self.end_uses {
            if TraceIr::is_ins(r) && idx(r) < l {
                *at_mut!(self.w.rc, idx(r)) += 1;
            }
        }
        let mut cands = std::mem::take(&mut self.w.cands);
        cands.clear();
        cands.extend((0..l).filter(|&v| at!(self.w.v, v).def && self.w.rc[v] + self.w.sc[v] > 0));
        {
            let rc = &self.w.rc;
            cands.sort_by_key(|&v| (std::cmp::Reverse(rc[v]), v));
        }
        let (mut cap_g, mut cap_x) = (self.opts.max_gpr_homes, self.opts.max_xmm_homes);
        if self.opts.reserve_gpr.is_some() {
            cap_g = cap_g.min((self.avail_g.count_ones() as usize).saturating_sub(3));
        }
        for &v in &cands {
            let x = at!(self.w.v, v).x;
            let cap = if x { cap_x } else { cap_g };
            let mut reg = None;
            if self.w.rc[v] > 0 && cap > 0 {
                // (the pool reversed, the free registers kept; `rbp` moved to the end for an indexed base, section 57)
                let (avail, held) = if x {
                    (self.avail_x, self.held_x)
                } else {
                    (self.avail_g, self.held_g)
                };
                let np = if x { NXMM } else { GPR_POOL.len() };
                let idxb = !x && at!(self.w.v, v).idxbase;
                let mut nine = false;
                for k in (0..np).rev() {
                    let r = if x { k as u8 } else { GPR_POOL[k] };
                    if avail >> r & 1 == 0 || held >> r & 1 != 0 {
                        continue;
                    }
                    if idxb && r == 9 {
                        nine = true;
                        continue;
                    }
                    reg = Some(r);
                    break;
                }
                if reg.is_none() && nine {
                    reg = Some(9);
                }
            }
            match reg {
                Some(r) => {
                    if x {
                        cap_x -= 1;
                    } else {
                        cap_g -= 1;
                    }
                    self.take_reg(v, r);
                    at_mut!(self.w.v, v).fixed = true;
                }
                None => {
                    if self.home_slot(v)?.is_none() {
                        let s = self.new_slot(true)?;
                        at_mut!(self.w.v, v).perm.push(s, &mut self.bail);
                    }
                    at_mut!(self.w.v, v).slot_home = true;
                }
            }
            self.w.invariants.push(v);
        }
        self.w.cands = cands;
        Ok(())
    }

    fn end_loc_of(&mut self, r: Ref, hint: Loc) -> R<Loc> {
        if r == NOREF {
            return Err(());
        }
        if r < REF_BIAS {
            return Ok(Loc::Const(r));
        }
        let v = idx(r);
        if !at!(self.w.v, v).def {
            return Err(());
        }
        if self.w.end_loc[v] != Loc::None {
            return Ok(self.w.end_loc[v]);
        }
        let vv = *at!(self.w.v, v);
        let x = vv.x;
        let loc = if vv.slot_home {
            Loc::Spill(self.any_slot(v).ok_or(())?)
        } else if vv.reg != NOREG {
            rloc(x, vv.reg)
        } else {
            let h = match hint {
                Loc::G(n) if !x => n,
                Loc::X(n) if x => n,
                _ => vv.hint,
            };
            match self.alloc_temp(x, 0, 0, h, false)? {
                Some(reg) => {
                    self.take_reg(v, reg);
                    rloc(x, reg)
                }
                None => Loc::Spill(self.ensure_slot(v)?),
            }
        };
        self.w.end_loc[v] = loc;
        Ok(loc)
    }

    fn def_phi(&mut self, i: usize) {
        let v = i;
        let k = i - self.l.map_or(0, |l| l + 1);
        let vv = *at!(self.w.v, v);
        let mut tops = ([Loc::None; 6], 0u8);
        if vv.reg != NOREG {
            let loc = rloc(vv.x, vv.reg);
            self.out.ins[i].dst = loc;
            tops.0[0] = loc;
            tops.1 = 1;
            self.set_slot_stores(i, v);
        } else if let Some(s) = self.any_slot(v) {
            self.out.ins[i].dst = Loc::Spill(s);
            for &s in vv.slots.s().iter().chain(vv.perm.s()) {
                tops.0[usize::from(tops.1)] = Loc::Spill(s);
                tops.1 += 1;
            }
        }
        self.w.top[k] = tops;
        self.free_reg(v);
        let sl = std::mem::take(&mut at_mut!(self.w.v, v).slots);
        self.w.free_slots.extend_from_slice(sl.s());
    }

    fn cross_loop(&mut self, l: usize) -> R<()> {
        if !self.w.open.is_empty() {
            return Err(());
        }
        let inv = std::mem::take(&mut self.w.invariants);
        for &v in &inv {
            at_mut!(self.w.v, v).fixed = false;
            if at!(self.w.v, v).slot_home {
                at_mut!(self.w.v, v).slot_home = false;
                let perm = std::mem::take(&mut at_mut!(self.w.v, v).perm);
                let mut keep = Sl::default();
                for &s in perm.s() {
                    if self.homes.iter().any(|h| h.0 == s) {
                        keep.push(s, &mut self.bail);
                    } else {
                        at_mut!(self.w.v, v).slots.push(s, &mut self.bail);
                    }
                }
                at_mut!(self.w.v, v).perm = keep;
            }
        }
        self.w.invariants = inv;
        self.w.invariants.clear();
        let ir = self.ir;
        for k in 0..self.w.phis.len() {
            let p = self.w.phis[k];
            let a = ra::entry_ref(ir, p);
            let x = at!(self.w.v, p).x;
            let src = if a < REF_BIAS {
                Loc::Const(a)
            } else {
                let v = idx(a);
                let vv = *at!(self.w.v, v);
                if !vv.def {
                    return Err(());
                }
                if vv.reg != NOREG {
                    rloc(vv.x, vv.reg)
                } else {
                    let hint = match self.w.top[k].0[0] {
                        Loc::G(r) | Loc::X(r) if self.w.top[k].1 > 0 => r,
                        _ => NOREG,
                    };
                    match self.alloc_temp(x, 0, 0, hint, false)? {
                        Some(r) => {
                            self.take_reg(v, r);
                            rloc(x, r)
                        }
                        None => Loc::Spill(self.ensure_slot(v)?),
                    }
                }
            };
            let (t, tn) = self.w.top[k];
            for &d in &t[..usize::from(tn)] {
                self.entry_moves.push(Move { dst: d, src });
            }
        }
        self.out.ins[l].dst = Loc::None;
        Ok(())
    }

    fn process(&mut self, i: usize) -> R<()> {
        let ir = self.ir;
        let ins = *at!(ir.ins, i);
        let (mut dm_g, mut dm_x) = (0u16, 0u16);
        let mut dst_loc = Loc::None;
        if at!(self.w.v, i).def {
            let x = at!(self.w.v, i).x;
            let r = if at!(self.w.v, i).reg != NOREG {
                let r = at!(self.w.v, i).reg;
                self.free_reg(i);
                r
            } else {
                match self.alloc_temp(x, 0, 0, NOREG, true)? {
                    Some(r) => r,
                    None => return Err(()),
                }
            };
            dst_loc = rloc(x, r);
            if x {
                dm_x |= 1 << r;
            } else {
                dm_g |= 1 << r;
            }
            self.out.ins[i].dst = dst_loc;
            let vv = at!(self.w.v, i);
            if vv.slots.n + vv.perm.n != 0 {
                self.set_slot_stores(i, i);
            }
            let sl = std::mem::take(&mut at_mut!(self.w.v, i).slots);
            self.w.deferred.extend_from_slice(sl.s());
        }
        let live_after = if ra::is_call_opts(ir, &ins, &self.opts) {
            if self.opts.pol & RAPOL_CALLSPILL != 0 && ra::always_calls(&ins) {
                self.spill_across_call()?;
            }
            let mut g = 0u16;
            for r in 0..NGPR_CLOBBERED {
                if self.gpr[r] != NONE {
                    g |= 1 << r;
                }
            }
            Some((g, self.held_x))
        } else {
            None
        };
        let refs = *at!(self.w.opr, i);
        let mut locs = [Loc::None; 3];
        for k in 0..3 {
            let r = refs[k];
            if r == NOREF {
                continue;
            }
            if r < REF_BIAS {
                locs[k] = Loc::Const(r);
                continue;
            }
            if let Some(j) = (0..k).find(|&j| refs[j] == r) {
                locs[k] = locs[j];
                continue;
            }
            let v = idx(r);
            let vv = *at!(self.w.v, v);
            let x = vv.x;
            let (mut ex_g, mut ex_x) = (0u16, 0u16);
            if k == 1 {
                if let Loc::G(d) | Loc::X(d) = dst_loc {
                    if at!(self.w.v, i).x == x {
                        if x {
                            ex_x |= 1 << d;
                        } else {
                            ex_g |= 1 << d;
                        }
                    }
                }
            } else if k == 2 && ins.op == TOp::Aload && !x {
                // Keep a negated array index out of `ALOAD`'s destination register when another GPR is free,
                // so a following `ASTORE` reusing the same `NEG` ref can reuse it via `live_neg_gpr`.
                if let Loc::G(d) = dst_loc {
                    if self
                        .pick_free(false, ex_g | (1 << d), ex_x, vv.hint)
                        .is_some()
                    {
                        ex_g |= 1 << d;
                    }
                }
            }
            let hint = if vv.carried && vv.hint != NOREG {
                vv.hint
            } else if k == 0 {
                match dst_loc {
                    Loc::G(d) if !x => d,
                    Loc::X(d) if x => d,
                    _ => vv.hint,
                }
            } else {
                vv.hint
            };
            let reg = if vv.reg != NOREG {
                at_mut!(self.w.v, v).weak_only = false;
                vv.reg
            } else if vv.slot_home {
                let s = self.any_slot(v).ok_or(())?;
                let reg = self.alloc_temp(x, ex_g, ex_x, hint, true)?.ok_or(())?;
                self.out.push_pre(
                    i,
                    Reload {
                        reg: rloc(x, reg),
                        slot: s,
                        r,
                    },
                );
                reg
            } else {
                let reg = self.alloc_temp(x, ex_g, ex_x, hint, true)?.ok_or(())?;
                self.take_reg(v, reg);
                at_mut!(self.w.v, v).weak_only = false;
                reg
            };
            if x {
                self.cur_x |= 1 << reg;
            } else {
                self.cur_g |= 1 << reg;
            }
            locs[k] = rloc(x, reg);
        }
        self.out.ins[i].ops = locs;
        let mut snap = u32::MAX;
        if ins.flags & F_GUARD != 0 {
            let s = aux_snap(ins.aux);
            snap = s;
            if *at!(self.w.snap_last, s as usize) == i as u32 {
                self.open_snap(s, dm_g, dm_x)?;
            }
        }
        if let Some((mut g, mut x)) = live_after {
            g &= !self.evicted_g;
            x &= !self.evicted_x;
            self.calls.push(CallSite {
                at: i,
                live: CallClobber { gpr: g, xmm: x },
            });
        }
        if !self.w.deferred.is_empty() {
            let d = std::mem::take(&mut self.w.deferred);
            self.w.free_slots.extend_from_slice(&d);
            self.w.deferred = d;
            self.w.deferred.clear();
        }
        if snap != u32::MAX {
            let su = snap as usize;
            if *at!(self.w.snap_first, su) == i as u32 && *at!(self.w.snap_last, su) != i as u32 {
                let list = std::mem::take(&mut self.w.pinned_by[su]);
                for &(_, v) in &list {
                    at_mut!(self.w.v, v as usize).pins -= 1;
                }
                self.w.pinned_by[su] = list;
                self.w.pinned_by[su].clear();
                self.w.open.retain(|&o| o != snap);
            }
        }
        Ok(())
    }

    fn spill_across_call(&mut self) -> R<()> {
        for x in [false, true] {
            let np = if x { NXMM } else { GPR_POOL.len() };
            for k in 0..np {
                let r = if x { k as u8 } else { GPR_POOL[k] };
                if !x && usize::from(r) >= NGPR_CLOBBERED {
                    continue;
                }
                let h = self.holder(x, r);
                if h == NONE {
                    continue;
                }
                let v = h as usize;
                if at!(self.w.v, v).fixed || at!(self.w.v, v).pins > 0 {
                    continue;
                }
                self.evict(v, x, r)?;
            }
        }
        Ok(())
    }

    fn open_snap(&mut self, s: u32, dm_g: u16, dm_x: u16) -> R<()> {
        let ir = self.ir;
        let su = s as usize;
        let multi = self.w.snap_first[su] != self.w.snap_last[su];
        let (st, len) = ir.snaps[su].map;
        let base = self.snap_locs.start(su) as usize;
        for k in 0..usize::from(len) {
            let e = ir.snapmap[st as usize + k];
            let loc = if e.r == NOREF {
                Loc::None
            } else if e.r < REF_BIAS {
                Loc::Const(e.r)
            } else {
                let v = idx(e.r);
                let vv = *at!(self.w.v, v);
                let x = vv.x;
                if vv.reg != NOREG {
                    if multi && !vv.fixed {
                        at_mut!(self.w.v, v).pins += 1;
                        self.w.pinned_by[su].push((k as u32, v as u32));
                    }
                    rloc(x, vv.reg)
                } else if let Some(sl) = self.any_slot(v) {
                    Loc::Spill(sl)
                } else {
                    let (ex_g, ex_x) = (dm_g | self.cur_g, dm_x | self.cur_x);
                    let mut loc = Loc::None;
                    if let Some(r) = self.alloc_temp(x, ex_g, ex_x, vv.hint, false)? {
                        self.take_reg(v, r);
                        at_mut!(self.w.v, v).weak_only = true;
                        loc = rloc(x, r);
                        if multi {
                            at_mut!(self.w.v, v).pins += 1;
                            self.w.pinned_by[su].push((k as u32, v as u32));
                        }
                    }
                    if loc == Loc::None {
                        loc = Loc::Spill(self.ensure_slot(v)?);
                    }
                    loc
                }
            };
            self.snap_locs.flat_mut()[base + k] = loc;
        }
        if !self.w.pinned_by[su].is_empty() {
            self.w.open.push(s);
        }
        Ok(())
    }
}
