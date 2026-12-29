//! Section 114D (stage W): the per-instruction and per-snapshot facts the fused pass reads, collected by one
//! forward walk over the IR and one walk over the snapshot maps into arrays that are reused across compiles. It replaces the whole-trace walks
//! the pass ran before its backward scan: `ra::fusion` (use counts and three matching passes; deleted), [`ra::sload_home_map`] (the home
//! candidates), the pre-scan of [`fuse`] (definitions, double registers, clobbers, the first / last guard of each snapshot), the linear search
//! of the end locations, and the per-trace allocation of the allocator's state vectors.
//!
//! The facts are the same as those of the walks they replaced (verified with `ccheck=1` over the corpus while both existed; `ccheck` still
//! compares the fusion flags with `ra::allocate_hinted`'s).

use super::*;
use crate::tr::ra::{self, RaOpts};

/// Candidate bits ([`Facts::cand`]).
const CA: u8 = 1;
const CX: u8 = 2;
const CF: u8 = 4;
const BANDUSER: u8 = 8;
/// Kill bits ([`Facts::kill`]).
const KA: u8 = 1;
const KX: u8 = 2;
const KF: u8 = 4;
const KALL: u8 = KA | KX | KF;

pub(crate) const NOREG: u8 = 255;
pub(crate) const NOSLOT: u16 = u16::MAX;

/// Section 114D (stage A): the allocator state of one value of the fused pass, packed (one record instead of seven vectors).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Vs {
    pub reg: u8,
    pub hint: u8,
    pub def: bool,
    pub x: bool,
    pub weak: bool,
    pub slot: u16,
    pub pins: u16,
    /// Section 115D (stage 4): an exit cannot restore the value as it is (a raw machine type or a string of a dynamic tag): the snapshots
    /// that name it are not vouched for.
    pub xbad: bool,
}

impl Vs {
    #[inline(always)]
    pub(crate) fn new(def: bool, x: bool, xbad: bool) -> Vs {
        Vs {
            reg: NOREG,
            hint: NOREG,
            def,
            x,
            weak: false,
            slot: NOSLOT,
            pins: 0,
            xbad,
        }
    }
}

/// The facts of one trace, and the allocator state vectors of the fused pass, reused from compile to compile.
#[derive(Default)]
pub(crate) struct Facts {
    /// Per instruction: folded into its users (the allocation's `fused`).
    pub fused: Vec<bool>,
    /// Per instruction: the allocator state, with the definition ([`ra::defines`] with the fusion flag) and the double flag filled in.
    pub vs: Vec<Vs>,
    /// Per instruction: the stack slot an `SLOAD` may use as its spill home (all `None`: no homes).
    pub home: Vec<Option<u16>>,
    /// Per instruction: the first position of its ref in the end uses (`u32::MAX`: none).
    pub end_ix: Vec<u32>,
    /// Per snapshot: the first and the last guard that uses it (`u32::MAX`: none).
    pub snap_first: Vec<u32>,
    pub snap_last: Vec<u32>,
    /// The registers some instruction clobbers (the pre-scan's `op_clobbers`).
    pub clob_g: u16,
    pub clob_x: u16,
    pub has_hshape: bool,
    pub has_hstore: bool,
    /// Section 115D: the first `HLOAD` / `HSTORE` and the last `HSTORE` (the range the known-tag scan of `b2tag` has to walk: nothing is known
    /// before the first, nothing is asked after the last).
    pub tag_first: usize,
    pub tag_last: usize,
    cand: Vec<u8>,
    kill: Vec<u8>,
    ux: Vec<u32>,
    uf: Vec<u32>,
    /// `(AREF, ADD candidate, a != b)`: an index use of an `ixfuse` candidate, resolved once the `AREF`s' fusion is known.
    pairs: Vec<(u32, u32, bool)>,
    hcand: Vec<(usize, u16)>,
    sst: Vec<u16>,
    by_slot: Vec<u32>,
    /// The instructions with a candidate bit, in order (the fusion loops visit these, not every instruction).
    cl: Vec<u32>,
    /// Reusable scratch buffers for `fuse::run`.
    pub open: Vec<(u32, u32, u32)>,
    pub open_v: Vec<u32>,
    pub kt_flat: Vec<(Ref, u8)>,
    pub kt_at: Vec<(usize, u32, u32)>,
    pub rev: Vec<crate::ir::Op>,
    pub at_rev: Vec<(u32, u32)>,
}

thread_local! {
    static WS: std::cell::Cell<Option<Box<Facts>>> = const { std::cell::Cell::new(None) };
}

/// The workspace of this thread, taken for one compile and given back when dropped.
pub(crate) struct Lease(Option<Box<Facts>>);

impl Lease {
    pub(crate) fn take() -> Lease {
        Lease(Some(WS.with(|w| w.take()).unwrap_or_default()))
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(b) = self.0.take() {
            WS.with(|w| w.set(Some(b)));
        }
    }
}

impl std::ops::Deref for Lease {
    type Target = Facts;
    fn deref(&self) -> &Facts {
        self.0.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for Lease {
    fn deref_mut(&mut self) -> &mut Facts {
        self.0.as_mut().unwrap()
    }
}

#[inline(always)]
fn idx(r: Ref) -> usize {
    usize::from(r - REF_BIAS)
}

fn refill<T: Copy>(v: &mut Vec<T>, n: usize, x: T) {
    v.clear();
    v.resize(n, x);
}

impl Facts {
    #[inline(always)]
    fn kill_r(&mut self, r: Ref, bits: u8) {
        if TraceIr::is_ins(r) && idx(r) < self.kill.len() {
            self.kill[idx(r)] |= bits;
        }
    }

    #[inline(never)]
    /// Fills the facts of `ir` (`homes`: the home candidates of section 103.1 are wanted). `Err` as the pre-scan: a guard names a snapshot out of
    /// range.
    pub(crate) fn build(
        &mut self,
        ir: &TraceIr,
        end: &[Ref],
        ropts: &RaOpts,
        homes: bool,
    ) -> Result<(), &'static str> {
        let n = ir.ins.len();
        let ns = ir.snaps.len();
        let mut pt = super::super::phase::p0();
        refill(&mut self.cand, n, 0);
        refill(&mut self.kill, n, 0);
        refill(&mut self.snap_first, ns, u32::MAX);
        refill(&mut self.snap_last, ns, u32::MAX);
        self.pairs.clear();
        self.ux.clear();
        self.uf.clear();
        self.hcand.clear();
        self.sst.clear();
        self.cl.clear();
        self.vs.clear();
        self.clob_g = 0;
        self.clob_x = 0;
        self.has_hshape = false;
        self.has_hstore = false;
        self.tag_first = usize::MAX;
        self.tag_last = 0;
        let fcf = ropts.fcfuse;
        let flags_f = crate::tr::ir::Field::Flags as Ref;
        let homes = homes && ropts.homes && ir.segs.is_empty();
        let mut any_a = false;
        let mut any_f = false;
        let mut any_x = false;
        for (k, ins) in ir.ins.iter().enumerate() {
            let op = ins.op;
            let a = ins.a;
            let b = ins.b;
            // the candidates, at their definition
            let mut c = 0u8;
            match op {
                TOp::Aref | TOp::Uref => c |= CA,
                TOp::Hrefk if ropts.hkaddr && TraceIr::is_ins(a) => c |= CA,
                TOp::Add
                    if ropts.ixfuse
                        && ins.t == Ty::Int
                        && TraceIr::is_ins(a)
                        && ir
                            .as_int(b)
                            .is_some_and(|v| v.unsigned_abs() <= ra::IXFUSE_MAX as u64) =>
                {
                    c |= CX
                }
                TOp::Fload if fcf && TraceIr::is_ins(a) && ra::fcfuse_field(b) => c |= CF,
                TOp::Band
                    if fcf
                        && TraceIr::is_ins(a)
                        && idx(a) < n
                        && ir.at(a).op == TOp::Fload
                        && ir.at(a).b == flags_f
                        && TraceIr::is_ins(ir.at(a).a)
                        && !TraceIr::is_ins(b)
                        && ir.as_int(b).is_some_and(|v| (1..=255).contains(&v)) =>
                {
                    c |= CF
                }
                TOp::Hshape => self.has_hshape = true,
                TOp::Hstore | TOp::Astore => {
                    self.has_hstore = true;
                    self.tag_first = self.tag_first.min(k);
                    self.tag_last = k;
                }
                TOp::Hload | TOp::Aload => self.tag_first = self.tag_first.min(k),
                TOp::Sload
                    if homes
                        && a != u16::MAX
                        && aux_bits(ins.aux) & SLOAD_CARRIED == 0
                        && !matches!(ins.t, Ty::Nil | Ty::False | Ty::True)
                        && !ir.carry.contains(&a) =>
                {
                    self.hcand.push((k, a))
                }
                TOp::Sstore if homes => self.sst.push(ins.aux as u16),
                _ => {}
            }
            self.cand[k] = c;
            if c != 0 {
                self.cl.push(k as u32);
            }
            // (the allocator state, written here: the fusion below patches the definition flag of the ones it folds)
            self.vs.push(Vs::new(
                ra::defines(op, false),
                ins.t == Ty::Num,
                matches!(ins.t, Ty::I64 | Ty::P64 | Ty::U32) || ins.flags & F_ANYSTR != 0,
            ));
            any_a |= c & CA != 0;
            any_x |= c & CX != 0;
            any_f |= c & CF != 0;
            let cl = ra::op_clobbers(ins, ir);
            self.clob_g |= cl.gpr;
            self.clob_x |= cl.xmm;
            if ins.flags & F_GUARD != 0 {
                let s = aux_snap(ins.aux) as usize;
                if s >= ns {
                    return Err("snapshot out of range");
                }
                // (MUTANT `facts_snap_first_late`: a snapshot's first guard is taken to be its last: its exit map is not pinned between them)
                if self.snap_first[s] == u32::MAX || mutants::active("facts_snap_first_late") {
                    self.snap_first[s] = k as u32;
                }
                self.snap_last[s] = k as u32;
            }
            // the uses
            let (ra_, rb_) = op.ref_operands();
            // (`ra::fusion`: an address read by anything but a memory op as its address, or read as `b`)
            if ra_ && !(ra::is_mem(op) && a != b && !(op == TOp::Hstore && ins.flags & F_DYN != 0))
            {
                self.kill_r(a, KA);
            }
            if rb_ {
                self.kill_r(b, KA);
            }
            if op == TOp::Phi {
                self.kill_r(a, KX | KF);
                self.kill_r(b, KX | KF);
                continue;
            }
            if ra_ {
                // (`fuse_index_adds`: any `a` use; `fuse_field_cmps`: an `a` use that is not the fused compare right behind the load)
                let ok = TraceIr::is_ins(a)
                    && idx(a) < n
                    && idx(a) + 1 == k
                    && self.cand[idx(a)] & CF != 0
                    && match (op, ir.at(a).op) {
                        (TOp::Band, TOp::Fload) => !TraceIr::is_ins(b),
                        (TOp::Eq | TOp::Ne, TOp::Band) => {
                            !TraceIr::is_ins(b) && b != NOREF && ir.as_int(b) == Some(0)
                        }
                        (TOp::Eq | TOp::Ne, TOp::Fload) => {
                            !TraceIr::is_ins(b)
                                && b != NOREF
                                && ir.as_int(b).is_some_and(|v| {
                                    let w1 = ir.at(a).b != crate::tr::ir::Field::Asize as Ref;
                                    v >= 0 && v <= if w1 { 255 } else { i64::from(i32::MAX) }
                                })
                        }
                        _ => false,
                    };
                if ok {
                    self.uf_inc(idx(a));
                    if op == TOp::Band {
                        self.cand[idx(a)] |= BANDUSER;
                    }
                    self.kill_r(a, KX);
                } else {
                    self.kill_r(a, KX | KF);
                }
            }
            if rb_ {
                let kconst = matches!(op, TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr);
                let mut bits = if kconst { 0 } else { KF };
                if op == TOp::Aref && c & CA != 0 && TraceIr::is_ins(b) && idx(b) < n {
                    if self.cand[idx(b)] & CX != 0 {
                        self.pairs.push((k as u32, idx(b) as u32, a != b));
                    }
                } else {
                    bits |= KX;
                }
                if bits != 0 {
                    self.kill_r(b, bits);
                }
            }
            if let Some(t) = ins.third() {
                self.kill_r(t, KX | KF);
            }
        }
        pt = super::super::phase::p1(44, pt);
        // the snapshot maps: the entries of a guarded snapshot unfuse addresses; every entry unfuses index sums and field loads; the home rule
        if homes && !self.hcand.is_empty() {
            refill(&mut self.home, n, None);
            for &(k, a) in &self.hcand {
                self.home[k] = Some(a);
            }
            for &s in &self.sst {
                for c in self.hcand.iter().filter(|c| c.1 == s) {
                    self.home[c.0] = None;
                }
            }
            let maxs = self
                .hcand
                .iter()
                .map(|c| usize::from(c.1))
                .max()
                .unwrap_or(0);
            refill(&mut self.by_slot, maxs + 1, u32::MAX - 1);
            for c in &self.hcand {
                let b = &mut self.by_slot[usize::from(c.1)];
                *b = if *b == u32::MAX - 1 {
                    c.0 as u32
                } else {
                    u32::MAX
                };
            }
        } else {
            refill(&mut self.home, n, None);
            self.by_slot.clear();
        }
        let want_home = !self.by_slot.is_empty();
        let mut covered = true;
        let mut at = 0u32;
        let need_snaps = any_a || any_x || any_f || want_home;
        if need_snaps {
            for s in 0..ns {
                let (st, cnt) = ir.snaps[s].map;
                covered &= st == at;
                at = st + u32::from(cnt);
                let guarded = self.snap_first[s] != u32::MAX;
                let bits = (if guarded && any_a { KA } else { 0 })
                    | (if any_x || any_f { KX | KF } else { 0 });
                if bits == 0 && !want_home {
                    continue;
                }
                for e in &ir.snapmap[st as usize..st as usize + usize::from(cnt)] {
                    self.kill_r(e.r, bits);
                    if want_home {
                        // (`end_uses` are applied below: the rule only clears candidates, the order does not matter)
                        ra::home_snap_entry(
                            &mut self.home,
                            &self.by_slot,
                            &self.hcand,
                            ir,
                            e,
                            ropts.homes_snap,
                        );
                    }
                }
            }
            // (entries outside every snapshot's range, left behind by a map rebuilt at the end: `fuse_index_adds` / `fuse_field_cmps` read the whole
            // map; only while one of their candidates is still alive)
            let alive = (any_x || any_f)
                && self
                    .cl
                    .iter()
                    .any(|&k| self.cand[k as usize] & (CX | CF) & !self.kill[k as usize] != 0);
            if alive && (!covered || at as usize != ir.snapmap.len()) {
                for e in &ir.snapmap {
                    if TraceIr::is_ins(e.r) && idx(e.r) < n {
                        self.kill[idx(e.r)] |= KX | KF;
                    }
                }
            }
        }
        pt = super::super::phase::p1(45, pt);
        refill(&mut self.end_ix, n, u32::MAX);
        for (k, &r) in end.iter().enumerate() {
            if TraceIr::is_ins(r) && idx(r) < n {
                let v = idx(r);
                self.kill[v] |= KALL;
                if self.end_ix[v] == u32::MAX {
                    self.end_ix[v] = k as u32;
                }
                self.home[v] = None;
            }
        }
        // the fusion flags, in the order of `ra::fusion`
        refill(&mut self.fused, n, false);
        if any_a {
            for &k in &self.cl {
                let k = k as usize;
                if self.cand[k] & CA != 0 && self.kill[k] & KA == 0 {
                    self.fused[k] = true;
                    self.vs[k].def = ra::defines(ir.ins[k].op, true);
                }
            }
            if any_x {
                for p in 0..self.pairs.len() {
                    let (k, c, ne) = self.pairs[p];
                    if self.fused[k as usize] {
                        if ne {
                            self.ux_inc(c as usize);
                        }
                    } else {
                        self.kill[c as usize] |= KX;
                    }
                }
                for &k in &self.cl {
                    let k = k as usize;
                    if self.cand[k] & CX != 0 && self.kill[k] & KX == 0 && self.ux_get(k) > 0 {
                        self.fused[k] = true;
                        self.vs[k].def = ra::defines(ir.ins[k].op, true);
                    }
                }
            }
        }
        if any_f {
            for &k in &self.cl {
                let k = k as usize;
                let i = &ir.ins[k];
                if i.op == TOp::Band
                    && self.cand[k] & CF != 0
                    && self.kill[k] & KF == 0
                    && self.uf_get(k) == 1
                {
                    let f = idx(i.a);
                    if self.cand[f] & CF != 0 && self.kill[f] & KF == 0 && self.uf_get(f) == 1 {
                        self.fused[k] = true;
                        self.fused[f] = true;
                        self.vs[k].def = ra::defines(TOp::Band, true);
                        self.vs[f].def = ra::defines(TOp::Fload, true);
                    }
                }
            }
            for &k in &self.cl {
                let k = k as usize;
                if ir.ins[k].op == TOp::Fload
                    && self.cand[k] & CF != 0
                    && self.kill[k] & KF == 0
                    && self.uf_get(k) == 1
                    && self.cand[k] & BANDUSER == 0
                {
                    self.fused[k] = true;
                    self.vs[k].def = ra::defines(TOp::Fload, true);
                }
            }
        }
        pt = super::super::phase::p1(46, pt);
        super::super::phase::p1(47, pt);
        Ok(())
    }

    // (the use counters are sparse: most traces have no candidate; they are sized at the first use)
    #[inline(always)]
    fn uf_inc(&mut self, k: usize) {
        if self.uf.len() <= k {
            self.uf.resize(self.cand.len(), 0);
        }
        self.uf[k] += 1;
    }

    #[inline(always)]
    fn uf_get(&self, k: usize) -> u32 {
        self.uf.get(k).copied().unwrap_or(0)
    }

    #[inline(always)]
    fn ux_inc(&mut self, k: usize) {
        if self.ux.len() <= k {
            self.ux.resize(self.cand.len(), 0);
        }
        self.ux[k] += 1;
    }

    #[inline(always)]
    fn ux_get(&self, k: usize) -> u32 {
        self.ux.get(k).copied().unwrap_or(0)
    }
}
