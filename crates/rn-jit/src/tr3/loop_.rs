//! Section 141L (docs/JIT_TRACE.md): the loop pass of the v3 core, LuaJIT's `lj_opt_loop.c` (copy-substitution with PHIs) and
//! `lj_opt_dce.c` (dead-code elimination by marking) on the v3 IR.
//!
//! At the close of a root loop the recording is one iteration (the *pre-roll*). [`LoopOpt::dce`] first turns the pure instructions no
//! snapshot, guard or side effect needs into `NOP`s (one backward pass, unlinked from their CSE chains, no compaction). [`LoopOpt::unroll`]
//! then emits `LOOP` and copies every recorded instruction once more through the emitter (fold / CSE / forwarding) with its operands
//! substituted (`subst[ref]` = the copy of `ref`):
//!
//! * an instruction whose substituted operands are its own (and that is pure: no load, no store, no side effect) is loop-invariant: its
//!   copy is itself (`subst[ref] = ref`, nothing emitted): the pre-roll computes it once, the loop body re-uses it. Invariant guards are
//!   checked once per trace entry (hoisted for free). Loads are re-emitted and found again by CSE / forwarding when no store in between
//!   may alias them.
//! * an `SLOAD` of slot `s` becomes the recorder's slot value at the close (LuaJIT `fwd_sload`): the value the iteration left in the
//!   slot, so the loop body never reads the Lua stack; a slot the iteration did not write is the `SLOAD` itself (invariant).
//! * a copy that resolves to a different pre-roll instruction is a loop-carried value: a PHI candidate.
//! * snapshots are copied by delta substitution (`loop_subst_snap`): the original's entries substituted, merged with the loop snapshot's
//!   entries (the slots written by the whole iteration, as the pre-roll left them) for the slots the original does not name.
//!
//! The PHIs are then filtered as in `loop_emit_phi` (invariants, values the loop body never reads, plus the slots whose value changes
//! per iteration) and emitted *after* the loop body: `PHI left right` = at the back edge, `left` takes the value of `right`.
//!
//! Anything the back end or this pass does not handle undoes the pass ([`LoopOpt::undo`]: the IR and snapshots back to the recording, a
//! rolled loop as before): a type instability across the back edge, a guard that folds to false in the copy, a PHI whose right side is
//! another pre-roll value (a swap), a PHI of an array reference, arena room.
//!
//! No allocation: the substitution table, the flags and the PHI list are fixed arrays allocated once per thread.

use super::ir::*;
use super::rec::SnapMeta3;
use super::snap::{snap_ref, snap_slot, Snap, Snapper, MAX_SLOTS, MAX_SNAPMAP, MAX_SNAPS};
use super::{ix, ixm};

/// Most PHIs of a loop (LuaJIT `LJ_MAX_PHI`).
pub const MAX_PHI: usize = 64;
const F_PHI: u8 = 1;
const F_MARK: u8 = 2;
const F_LIVE: u8 = 4;
/// A pre-roll bounds check whose loop-body copy is replaced by the invariant check of the last iteration's index.
const F_HOIST: u8 = 8;

/// The numeric `for` loop that closes the trace, for the bounds-check hoisting: the control variable's and the count's `SLOAD`s, the
/// step, their values at the start of the recorded iteration, and the state (the arrays' sizes at the close).
pub struct ForCtx<'a> {
    pub iv: u32,
    pub cnt: u32,
    pub step: i32,
    pub i0: i64,
    pub cnt0: i64,
    pub st: &'a rn_core::state::State,
    pub root_abs: usize,
}

/// Why the pass was undone (statistics).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Undo {
    Room = 0,
    Type = 1,
    Fail = 2,
    Swap = 3,
    Aref = 4,
    PhiOv = 5,
    Slot = 6,
    Asm = 7,
}

/// The pass's arenas (one per thread, reused).
pub struct LoopOpt {
    /// `subst[ref - BIAS]` for the pre-roll refs.
    subst: Box<[u16]>,
    /// Per ref (`ref - BIAS`): `F_PHI`, `F_MARK` (the PHI passes), `F_LIVE` (DCE).
    flags: Box<[u8]>,
    phi: [u16; MAX_PHI],
    nphi: usize,
    /// The `LOOP` instruction (0: the pass did not run or was undone), the end of the recording, the snapshot count and map size before
    /// the pass.
    pub invar: u32,
    orig: u32,
    onsnap: u32,
    onmap: u32,
    /// Counts: loops optimised, undone by reason, PHIs emitted, instructions removed by DCE.
    pub n_ok: u64,
    pub n_undo: [u64; 8],
    pub n_phi: u64,
    pub n_dce: u64,
    pub n_abc: u64,
}

impl Default for LoopOpt {
    fn default() -> Self {
        Self::new()
    }
}

/// Pure instructions whose copy with unchanged operands is the instruction itself (LuaJIT `IRM_N`); guards among them are hoisted.
#[inline(always)]
fn invariant_kind(o: u8) -> bool {
    matches!(
        o,
        LT | GE
            | LE
            | GT
            | ULT
            | UGE
            | EQ
            | NE
            | ADD
            | SUB
            | MUL
            | DIV
            | NEG
            | ABS
            | MIN
            | MAX
            | FSQRT
            | CONV
            | AREF
            | ASREF
            | UREF
            | UVGE
            | EQREF
            | NOP
    )
}

/// Instructions DCE may remove when nothing uses them: pure, no guard (the caller tests the guard bit).
#[inline(always)]
fn removable(o: u8) -> bool {
    matches!(
        o,
        ADD | SUB
            | MUL
            | DIV
            | NEG
            | ABS
            | MIN
            | MAX
            | FSQRT
            | CONV
            | AREF
            | ASREF
            | UREF
            | FLOAD
            | HREF
            | SLOAD
    )
}

impl LoopOpt {
    pub fn new() -> LoopOpt {
        LoopOpt {
            subst: vec![0u16; MAX_INS as usize + 2].into_boxed_slice(),
            flags: vec![0u8; 2 * MAX_INS as usize + 2].into_boxed_slice(),
            phi: [0; MAX_PHI],
            nphi: 0,
            invar: 0,
            orig: 0,
            onsnap: 0,
            onmap: 0,
            n_ok: 0,
            n_undo: [0; 8],
            n_phi: 0,
            n_dce: 0,
            n_abc: 0,
        }
    }

    #[inline(always)]
    fn sub(&self, r: u32) -> u32 {
        if is_k(r) {
            r
        } else {
            ix!(self.subst, r - BIAS) as u32
        }
    }

    #[inline(always)]
    fn fl(&self, r: u32) -> u8 {
        ix!(self.flags, r - BIAS)
    }
    #[inline(always)]
    fn fl_set(&mut self, r: u32, f: u8) {
        *ixm!(self.flags, r - BIAS) |= f;
    }
    #[inline(always)]
    fn fl_clr(&mut self, r: u32, f: u8) {
        *ixm!(self.flags, r - BIAS) &= !f;
    }

    /// Dead-code elimination (LuaJIT `lj_opt_dce`): marks what the snapshots, the guards and the side effects use, backwards; a
    /// removable instruction left unmarked becomes a `NOP`, unlinked from its CSE chain.
    pub fn dce(&mut self, ir: &mut Ir, sn: &Snapper) {
        let n = (ir.nins - BIAS) as usize;
        self.flags[..n].fill(0);
        // (MUTANT `v3_dce_snap_ignored`: the snapshot entries do not keep their instructions alive)
        let nsnap = if crate::tr::mutants::active("v3_dce_snap_ignored") {
            0
        } else {
            sn.nsnap
        };
        for k in 0..nsnap {
            for &e in sn.entries(k) {
                let r = snap_ref(e);
                if r >= REF_FIRST {
                    self.fl_set(r, F_LIVE);
                }
            }
        }
        // the ref whose `prev` links to the next older instruction of each opcode (0: the chain head)
        let mut pchain = [0u32; NOPS];
        let mut r = ir.nins - 1;
        while r >= REF_FIRST {
            let i = ir.at(r);
            let o = i.o;
            if self.fl(r) & F_LIVE != 0 || t_isguard(i.t) || !removable(o) {
                for op in [i.op1 as u32, i.op2 as u32] {
                    if op >= REF_FIRST {
                        self.fl_set(op, F_LIVE);
                    }
                }
                *ixm!(pchain, o) = r;
            } else {
                let p = ix!(pchain, o);
                if p == 0 {
                    *ixm!(ir.chain, o) = i.prev;
                } else {
                    ir.at_mut(p).prev = i.prev;
                }
                *ir.at_mut(r) = Ins::new(NOP, T_NIL, 0, 0);
                self.n_dce += 1;
            }
            r -= 1;
        }
    }

    /// Copy-substitution of the recorded iteration (LuaJIT `loop_unroll`), then the PHIs. `slot` is the recorder's slot array at the
    /// close, `nslots` the root frame's slot count, `meta` the exit facts per snapshot (copied for each copied snapshot). False: the pass
    /// did not apply (the IR and snapshots are the recording's).
    pub fn unroll(
        &mut self,
        ir: &mut Ir,
        sn: &mut Snapper,
        slot: &[TRef; MAX_SLOTS],
        nslots: u32,
        meta: &mut [SnapMeta3],
        fc: Option<&ForCtx>,
    ) -> bool {
        let orig = ir.nins;
        let onsnap = sn.nsnap;
        self.invar = 0;
        if onsnap < 2 {
            return false;
        }
        let nrec = orig - REF_FIRST;
        let loopsnap = onsnap - 1;
        let lnent = ix!(sn.snaps, loopsnap).nent as u32;
        if orig + 2 * nrec + MAX_PHI as u32 + 8 >= BIAS + MAX_INS
            || ir.nk <= BIAS - MAX_K + nrec + 8
            || ir.nk64 + nrec + 8 >= MAX_K64
            || sn.nsnap + onsnap + 2 >= MAX_SNAPS
            || 2 * sn.nmap + onsnap * (lnent + 1) + 8 >= MAX_SNAPMAP
        {
            self.n_undo[Undo::Room as usize] += 1;
            return false;
        }
        self.orig = orig;
        self.invar = orig;
        self.onsnap = onsnap;
        self.onmap = sn.nmap;
        self.nphi = 0;
        self.flags[..(orig - BIAS) as usize + 1].fill(0);
        *ixm!(self.subst, 0) = BIAS as u16;
        if let Some(fc) = fc {
            self.abc_hoist(ir, slot, fc);
        }
        // (the hoisted checks: invariant, never copied)
        for r in orig..ir.nins {
            *ixm!(self.subst, r - BIAS) = r as u16;
        }
        let invar = ir.nins;
        self.invar = invar;
        // `LOOP` separates the pre-roll from the loop body; a guard, so that the first copied snapshot does not replace the loop snapshot
        ir.emit_nofold(LOOP, T_NIL | T_GUARD, 0, 0);
        ir.phibar = invar;
        let mut os = 1;
        let mut ins = REF_FIRST;
        while ins < orig {
            while os < loopsnap && ins >= ix!(sn.snaps, os).r as u32 {
                self.subst_snap(ir, sn, os, loopsnap, meta);
                os += 1;
            }
            let i = ir.at(ins);
            let t = i.t & T_MASK;
            let k = if self.fl(ins) & F_HOIST != 0 {
                0
            } else if i.o == SLOAD {
                if i.op1 == 0 {
                    ins
                } else {
                    // (LuaJIT `fwd_sload`) the value the iteration left in the slot
                    let tr = ix!(slot, i.op1);
                    if tr == 0 || tr & (TREF_FRAME | TREF_CONT) != 0 {
                        return self.fail(ir, sn, Undo::Slot);
                    }
                    let r = tref_ref(tr);
                    if ir.at(r).t & T_MASK != t {
                        return self.fail(ir, sn, Undo::Type);
                    }
                    if r != ins && !is_k(r) {
                        self.cand(ir, r);
                    }
                    r
                }
            } else {
                let (op1, op2) = (self.sub(i.op1 as u32), self.sub(i.op2 as u32));
                if invariant_kind(i.o) && op1 == i.op1 as u32 && op2 == i.op2 as u32 {
                    ins
                } else {
                    let tr = ir.emit(i.o, i.t, op1, op2);
                    if tr == TREF_FAIL {
                        return self.fail(ir, sn, Undo::Fail);
                    }
                    if tr == TREF_DROP {
                        0
                    } else {
                        let r = tref_ref(tr);
                        if r != ins && r < invar && !is_k(r) {
                            // a loop-carried dependency
                            if ir.at(r).t & T_MASK != t {
                                return self.fail(ir, sn, Undo::Type);
                            }
                            self.cand(ir, r);
                        }
                        r
                    }
                }
            };
            *ixm!(self.subst, ins - BIAS) = k as u16;
            if self.nphi >= MAX_PHI {
                return self.fail(ir, sn, Undo::PhiOv);
            }
            ins += 1;
        }
        ir.phibar = 0;
        if !t_isguard(ir.guardemit) && sn.nsnap > onsnap {
            // (the last copied snapshot covers no guard)
            sn.nsnap -= 1;
            sn.nmap = ix!(sn.snaps, sn.nsnap).mapofs;
        }
        match self.emit_phi(ir, sn, slot, nslots) {
            None => {
                self.n_ok += 1;
                true
            }
            Some(why) => self.fail(ir, sn, why),
        }
    }

    /// Bounds-check hoisting (LuaJIT `rec_idx_abc` with the scalar evolution of the `for` loop): a pre-roll guard `ULT idx asize` with
    /// `idx = iv + k` (the control variable plus constants) and `asize` the size field of a table the loop does not change (an invariant
    /// `SLOAD`, no store or call in the trace) is checked for the whole loop at once: the last iteration's index `iv + step * count + k`
    /// and `count <u asize` (no overflow: `count < 2^32`, `|step| < 2^31`, and the first index was checked by the guard itself); both
    /// end points in range means every index in between is (monotonic). Emitted at the pre-roll's end (the loop snapshot's state: an exit
    /// continues the loop in the interpreter); the guard's copy in the loop body is dropped. Only when the live values pass the checks now
    /// (a loop that runs out of bounds keeps the per-iteration check, else every entry would exit after one iteration).
    fn abc_hoist(&mut self, ir: &mut Ir, slot: &[TRef; MAX_SLOTS], fc: &ForCtx) {
        let orig = self.orig;
        if fc.iv < REF_FIRST
            || fc.cnt < REF_FIRST
            || ir.at(fc.iv).o != SLOAD
            || ir.at(fc.cnt).o != SLOAD
            || fc.cnt0 < 0
            || fc.step == 0
        {
            return;
        }
        // (143F: array stores, clears of the float-array bit and barriers do not change an array part's size)
        for o in [HSTORE, USTORE, FSTORE, NEWREF, CALLN, TNEW] {
            if ix!(ir.chain, o) != 0 {
                return;
            }
        }
        let mut r = REF_FIRST;
        while r < orig {
            let g = ir.at(r);
            r += 1;
            if g.o != ULT || !t_isguard(g.t) {
                continue;
            }
            let (idx, asz) = (g.op1 as u32, g.op2 as u32);
            if asz < REF_FIRST {
                continue;
            }
            let fa = ir.at(asz);
            if fa.o != FLOAD || fa.op2 as u32 != FL_TAB_ASIZE {
                continue;
            }
            let t = fa.op1 as u32;
            let ti = ir.at(t);
            if ti.o != SLOAD || ti.op1 == 0 || tref_ref(ix!(slot, ti.op1)) != t {
                continue;
            }
            // idx = iv + koff (up to two constant additions)
            let (mut x, mut koff) = (idx, 0i64);
            for _ in 0..2 {
                if x == fc.iv || x < REF_FIRST {
                    break;
                }
                let xi = ir.at(x);
                if xi.o != ADD || !is_k(xi.op2 as u32) || ir.at(xi.op2 as u32).o != KINT {
                    break;
                }
                koff += i64::from(ir.kint_val(xi.op2 as u32));
                x = xi.op1 as u32;
            }
            if x != fc.iv || i32::try_from(koff).is_err() {
                continue;
            }
            let Some(tbl) = fc
                .st
                .get(rn_core::state::StkId(fc.root_abs + ti.op1 as usize))
                .as_table()
            else {
                continue;
            };
            let asize = i64::from(tbl.array_size());
            let lo = fc.i0.checked_add(koff);
            let hi = i64::from(fc.step)
                .checked_mul(fc.cnt0)
                .and_then(|d| d.checked_add(fc.i0))
                .and_then(|h| h.checked_add(koff));
            let ok = matches!((lo, hi), (Some(a), Some(b)) if a.min(b) >= 0 && a.max(b) < asize)
                && fc.cnt0 < asize;
            if !ok {
                continue;
            }
            // the invariant checks: `count <u asize`, `iv + step * count + koff <u asize`
            ir.emit(ULT, T_INT | T_GUARD, fc.cnt, asz);
            let sc = if fc.step == 1 {
                fc.cnt
            } else {
                let ks = tref_ref(ir.kint(fc.step));
                tref_ref(ir.emit(MUL, T_INT, fc.cnt, ks))
            };
            let mut h = tref_ref(ir.emit(ADD, T_INT, fc.iv, sc));
            if koff != 0 {
                let kk = tref_ref(ir.kint(koff as i32));
                h = tref_ref(ir.emit(ADD, T_INT, h, kk));
            }
            ir.emit(ULT, T_INT | T_GUARD, h, asz);
            self.fl_set(r - 1, F_HOIST);
            self.n_abc += 1;
        }
    }

    /// A PHI candidate (a pre-roll value read by the loop body as the previous iteration's value).
    #[inline(always)]
    fn cand(&mut self, ir: &Ir, r: u32) {
        if self.fl(r) & F_PHI == 0 && ir.at(r).t & T_MASK > T_TRUE && self.nphi < MAX_PHI {
            self.fl_set(r, F_PHI);
            *ixm!(self.phi, self.nphi) = r as u16;
            self.nphi += 1;
        }
    }

    fn fail(&mut self, ir: &mut Ir, sn: &mut Snapper, why: Undo) -> bool {
        ir.phibar = 0;
        self.n_undo[why as usize] += 1;
        self.undo(ir, sn);
        false
    }

    /// Undoes the pass (LuaJIT `loop_undo`): the instructions above the recording leave their chains, the snapshots are the recording's.
    pub fn undo(&mut self, ir: &mut Ir, sn: &mut Snapper) {
        if self.invar == 0 {
            return;
        }
        while ir.nins > self.orig {
            ir.nins -= 1;
            let i = ir.at(ir.nins);
            *ixm!(ir.chain, i.o) = i.prev;
        }
        sn.nsnap = self.onsnap;
        sn.nmap = self.onmap;
        ir.guardemit = 0;
        self.invar = 0;
    }

    /// Copy-substitution of snapshot `os` (LuaJIT `loop_subst_snap`): the original's entries substituted, the loop snapshot's entries for
    /// the slots it does not name; a new snapshot when a guard was emitted since the previous one, else the previous one is replaced.
    fn subst_snap(
        &mut self,
        ir: &mut Ir,
        sn: &mut Snapper,
        os: u32,
        loopsnap: u32,
        meta: &mut [SnapMeta3],
    ) {
        let o = ix!(sn.snaps, os);
        let l = ix!(sn.snaps, loopsnap);
        let (nidx, nofs) = if t_isguard(ir.guardemit) {
            (sn.nsnap, sn.nmap)
        } else {
            (sn.nsnap - 1, ix!(sn.snaps, sn.nsnap - 1).mapofs)
        };
        ir.guardemit = 0;
        let (ob, lb) = (o.mapofs, l.mapofs);
        let (onent, lnent) = (o.nent as u32, l.nent as u32);
        let (mut on, mut ln, mut nn) = (0u32, 0u32, nofs);
        while on < onent {
            let osn = ix!(sn.map, ob + on);
            // (MUTANT `v3_loop_snap_nofallback`: the loop snapshot's entries are not merged into the copied snapshots)
            let ls = if ln < lnent && !crate::tr::mutants::active("v3_loop_snap_nofallback") {
                snap_slot(ix!(sn.map, lb + ln))
            } else {
                u32::MAX
            };
            let os_ = snap_slot(osn);
            if ls < os_ {
                *ixm!(sn.map, nn) = ix!(sn.map, lb + ln);
                nn += 1;
                ln += 1;
            } else {
                if ls == os_ {
                    ln += 1;
                }
                let r = snap_ref(osn);
                let e = if r < REF_FIRST {
                    osn
                } else {
                    (osn & !0xFFFF) | self.sub(r)
                };
                *ixm!(sn.map, nn) = e;
                nn += 1;
                on += 1;
            }
        }
        while ln < lnent
            && snap_slot(ix!(sn.map, lb + ln)) < o.nslots as u32
            && !crate::tr::mutants::active("v3_loop_snap_nofallback")
        {
            *ixm!(sn.map, nn) = ix!(sn.map, lb + ln);
            nn += 1;
            ln += 1;
        }
        let nent = nn - nofs;
        // the pc and the frame words
        for w in 0..=o.nframes as u32 {
            *ixm!(sn.map, nn) = ix!(sn.map, ob + onent + w);
            nn += 1;
        }
        *ixm!(sn.snaps, nidx) = Snap {
            mapofs: nofs,
            r: ir.nins as u16,
            nent: nent as u16,
            nslots: o.nslots,
            nframes: o.nframes,
            count: 0,
        };
        sn.nsnap = nidx + 1;
        sn.nmap = nn;
        *ixm!(*meta, nidx) = ix!(*meta, os);
    }

    /// The PHIs (LuaJIT `loop_emit_phi`): redundant ones removed, the slots that change per iteration added, emitted after the body.
    fn emit_phi(
        &mut self,
        ir: &mut Ir,
        sn: &Snapper,
        slot: &[TRef; MAX_SLOTS],
        nslots: u32,
    ) -> Option<Undo> {
        let invar = self.invar;
        let mut passx = false;
        // pass 1: invariants are not PHIs; a simple recurrence (the copy reads the left value) is one; the rest are checked in pass 2
        let mut j = 0;
        for i in 0..self.nphi {
            let lref = ix!(self.phi, i) as u32;
            let rref = self.sub(lref);
            if lref == rref || rref == 0 {
                self.fl_clr(lref, F_PHI);
            } else {
                *ixm!(self.phi, j) = lref as u16;
                j += 1;
                let ri = ir.at(rref);
                if !(ri.op1 as u32 == lref || ri.op2 as u32 == lref) || is_k(rref) {
                    self.fl_set(lref, F_MARK);
                    passx = true;
                }
            }
        }
        self.nphi = j;
        // pass 2: a PHI read by the loop body (an operand or a snapshot entry) is not redundant
        if passx {
            let mut r = ir.nins - 1;
            while r > invar {
                let i = ir.at(r);
                for op in [i.op1 as u32, i.op2 as u32] {
                    if op >= REF_FIRST && op < invar {
                        self.fl_clr(op, F_MARK);
                    }
                }
                r -= 1;
            }
            for k in self.onsnap..sn.nsnap {
                for &e in sn.entries(k) {
                    let r = snap_ref(e);
                    if r >= REF_FIRST && r < invar {
                        self.fl_clr(r, F_MARK);
                    }
                }
            }
        }
        // pass 3: the slots whose value changes per iteration without an `SLOAD` the body reads
        for s in 1..nslots.min(MAX_SLOTS as u32) {
            let tr = ix!(slot, s);
            if tr & (TREF_FRAME | TREF_CONT) != 0 {
                continue;
            }
            let mut r = tref_ref(tr);
            while r >= REF_FIRST && r < invar && r != self.sub(r) {
                self.fl_clr(r, F_MARK);
                if self.fl(r) & F_PHI != 0 || ir.at(r).t & T_MASK <= T_TRUE {
                    break;
                }
                if self.nphi >= MAX_PHI {
                    return Some(Undo::PhiOv);
                }
                self.fl_set(r, F_PHI);
                *ixm!(self.phi, self.nphi) = r as u16;
                self.nphi += 1;
                r = self.sub(r);
                if r > invar {
                    break;
                }
            }
        }
        // pass 4: a PHI whose right side is a needed PHI is needed
        while passx {
            passx = false;
            for i in 0..self.nphi {
                let lref = ix!(self.phi, i) as u32;
                if self.fl(lref) & F_MARK == 0 {
                    let rref = self.sub(lref);
                    if rref >= REF_FIRST && rref < invar && self.fl(rref) & F_MARK != 0 {
                        self.fl_clr(rref, F_MARK);
                        passx = true;
                    }
                }
            }
        }
        // pass 5: emit the needed PHIs
        // (MUTANT `v3_loop_phi_drop`: the first needed PHI is not emitted)
        let mut drop1 = crate::tr::mutants::active("v3_loop_phi_drop");
        for i in 0..self.nphi {
            let lref = ix!(self.phi, i) as u32;
            if self.fl(lref) & F_MARK != 0 {
                self.fl_clr(lref, F_MARK | F_PHI);
                continue;
            }
            if drop1 {
                drop1 = false;
                continue;
            }
            let rref = self.sub(lref);
            if rref >= REF_FIRST && rref < invar {
                // the right side is another pre-roll value (a swap of slots): not handled by the back end
                return Some(Undo::Swap);
            }
            if matches!(ir.at(lref).o, AREF | ASREF) {
                return Some(Undo::Aref);
            }
            ir.emit_nofold(PHI, ir.at(lref).t & T_MASK, lref, rref);
            self.n_phi += 1;
        }
        None
    }
}

/// Dead slots at the loop's head (LuaJIT `snap_usedef` + `lj_snap_purge`): a forward scan of the root prototype's bytecode from `pc`
/// along the straight-line code to the first branch; a register written before it is read there is dead at the head (its slot is cleared
/// in `slot`, so the loop snapshot and the PHIs leave it out). A register captured by a child prototype's upvalue (an open upvalue may
/// point at it) is live; anything the scan cannot follow ends it (the registers not decided yet are live). `base` is the trace slot of
/// register 0. Returns the number of slots purged.
pub fn purge_dead(
    p: &rn_core::func::Proto,
    pc: u32,
    base: u32,
    slot: &mut [TRef; MAX_SLOTS],
) -> u32 {
    use rn_core::instruction::Instruction;
    use rn_core::ver::active::OpCode as O;
    const UNK: u8 = 0;
    const USED: u8 = 1;
    const DEAD: u8 = 2;
    let ms = (u32::from(p.maxstacksize)).min(MAX_SLOTS as u32 - base) as usize;
    let mut st = [UNK; MAX_SLOTS];
    // (LuaJIT `snap_useuv`. Not observable with the v3 recorder's coverage today: a read of an open upvalue into the trace's frames ends
    // the v3 recording, and an exit after the slot's write restores it from the copied snapshot; it matters once such reads are recorded)
    for c in p.protos() {
        for u in c.upvalue_descs() {
            if u.instack && (u.idx as usize) < ms {
                st[u.idx as usize] = USED;
            }
        }
    }
    let code = p.code();
    let mut pc = pc as usize;
    let mut n = 0;
    'scan: while pc < code.len() && n < 64 {
        let i = Instruction(code[pc]);
        pc += 1;
        n += 1;
        let (a, b, c) = (i.a() as usize, i.b() as usize, i.c() as usize);
        let use1 = |st: &mut [u8; MAX_SLOTS], r: usize| {
            if r < ms && st[r] == UNK {
                st[r] = USED;
            }
        };
        let def1 = |st: &mut [u8; MAX_SLOTS], r: usize| {
            if r < ms && st[r] == UNK {
                st[r] = DEAD;
            }
        };
        let Some(op) = i.opcode() else { break };
        match op {
            O::Move | O::Unm | O::Bnot | O::Not | O::Len => {
                use1(&mut st, b);
                def1(&mut st, a);
            }
            O::Loadi
            | O::Loadf
            | O::Loadk
            | O::Loadfalse
            | O::Loadtrue
            | O::Getupval
            | O::Gettabup => def1(&mut st, a),
            O::Loadnil => {
                for r in a..=a + b {
                    def1(&mut st, r);
                }
            }
            O::Setupval => use1(&mut st, a),
            O::Gettable => {
                use1(&mut st, b);
                use1(&mut st, c);
                def1(&mut st, a);
            }
            O::Geti | O::Getfield => {
                use1(&mut st, b);
                def1(&mut st, a);
            }
            O::Settabup => {
                if i.k() == 0 {
                    use1(&mut st, c);
                }
            }
            O::Settable => {
                use1(&mut st, a);
                use1(&mut st, b);
                if i.k() == 0 {
                    use1(&mut st, c);
                }
            }
            O::Seti | O::Setfield => {
                use1(&mut st, a);
                if i.k() == 0 {
                    use1(&mut st, c);
                }
            }
            O::SelfOp => {
                use1(&mut st, b);
                if i.k() == 0 {
                    use1(&mut st, c);
                }
                def1(&mut st, a);
                def1(&mut st, a + 1);
            }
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
            | O::Shri => {
                use1(&mut st, b);
                def1(&mut st, a);
            }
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
            | O::Shr => {
                use1(&mut st, b);
                use1(&mut st, c);
                def1(&mut st, a);
            }
            // (executed only when the arithmetic before it failed; its operands were read by that instruction)
            O::Mmbin | O::Mmbini | O::Mmbink => {}
            O::Concat => {
                for r in a..a + b {
                    use1(&mut st, r);
                }
                def1(&mut st, a);
            }
            O::Call if b != 0 => {
                for r in a..a + b {
                    use1(&mut st, r);
                }
                break 'scan;
            }
            _ => break 'scan,
        }
    }
    let mut np = 0;
    for (r, &s) in st.iter().enumerate().take(ms) {
        if s == DEAD {
            let ts = base as usize + r;
            if ix!(slot, ts) != 0 {
                *ixm!(*slot, ts) = 0;
                np += 1;
            }
        }
    }
    np
}

thread_local! {
    static LO: std::cell::RefCell<LoopOpt> = std::cell::RefCell::new(LoopOpt::new());
}

thread_local! {
    /// The loop pass of this thread set by [`set_enabled`] (0xFF: the environment's).
    static EN_SET: std::cell::Cell<u8> = const { std::cell::Cell::new(0xFF) };
}

/// `RUSTYNAIL_JIT_V3_LOOP` (read once): 0 = no loop pass (a rolled loop), else the pass (the default).
pub fn enabled() -> bool {
    static K: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let o = EN_SET.with(std::cell::Cell::get);
    if o != 0xFF {
        return o != 0;
    }
    *K.get_or_init(|| std::env::var("RUSTYNAIL_JIT_V3_LOOP").as_deref() != Ok("0"))
}

/// 143I: `RUSTYNAIL_JIT_V3_WLOOP` (read once): 0 = the loops closed by a backward `JMP` (or at a head at the `FORLOOP`) stay rolled, else they
/// take the pass too (the default).
pub fn while_enabled() -> bool {
    static K: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *K.get_or_init(|| std::env::var("RUSTYNAIL_JIT_V3_WLOOP").as_deref() != Ok("0"))
}

/// (tests) the loop pass of this thread (`None`: the environment's `RUSTYNAIL_JIT_V3_LOOP`).
pub fn set_enabled(on: Option<bool>) {
    EN_SET.with(|c| c.set(on.map_or(0xFF, u8::from)));
}

/// DCE and the loop pass on a closed recording (called by the recorder at the close of the root loop).
pub fn optimize(
    ir: &mut Ir,
    sn: &mut Snapper,
    slot: &[TRef; MAX_SLOTS],
    nslots: u32,
    meta: &mut [SnapMeta3],
    fc: Option<&ForCtx>,
) -> bool {
    LO.with(|l| {
        let mut l = l.borrow_mut();
        l.dce(ir, sn);
        l.unroll(ir, sn, slot, nslots, meta, fc)
    })
}

/// Undoes the loop pass of the last recording (the back end could not assemble the loop): the rolled loop is assembled instead.
pub fn undo(ir: &mut Ir, sn: &mut Snapper) {
    LO.with(|l| {
        let mut l = l.borrow_mut();
        if l.invar != 0 {
            l.n_undo[Undo::Asm as usize] += 1;
        }
        l.undo(ir, sn)
    })
}

/// The `LOOP` ref of the IR (0: a rolled trace).
#[inline]
pub fn loop_ref(ir: &Ir) -> u32 {
    ix!(ir.chain, LOOP) as u32
}

/// Counts for the phase report: loops optimised, undone (by reason), PHIs, DCE removals, hoisted bounds checks.
pub fn stats() -> (u64, [u64; 8], u64, u64, u64) {
    // (`try_with`: the phase report runs at process exit, after the thread's arenas may be gone)
    LO.try_with(|l| {
        let l = l.borrow();
        (l.n_ok, l.n_undo, l.n_phi, l.n_dce, l.n_abc)
    })
    .unwrap_or_default()
}
