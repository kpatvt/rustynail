//! Section 200BI (`fastemit`, docs/JIT_TRACE.md section 200BI): lean emitters of the fused pass for the simple guard and load ops.
//!
//! The generic path of one instruction ([`Cx::ins`] with its `pre` / `post`, the room checks, `guard_label`, `bh_wrap`, the micro-op
//! dispatch) costs several hundred instructions for a compare or a load that emits one machine instruction. For the ops of these families
//! the fused pass asks [`Cx::fast_ins`] first: when the instruction needs none of the generic frame (no reload or store around it, no
//! `+exitstorm`, no hoisted-loop refund trampoline, no entry-check exit, operands in registers or 32-bit constants) the same direct-encoder call
//! the generic path would reach is made at once; anything else returns `false` before a byte or a label was produced and the generic path
//! runs. The bytes are the generic path's (`fastemit=check` emits both and compares them).

use super::*;

/// Families ([`TrLimits::fastemit`] bits).
pub(crate) const FE_CMP: u32 = 1;
pub(crate) const FE_FLOAD: u32 = 2;
pub(crate) const FE_SLOAD: u32 = 4;
pub(crate) const FE_EQREF: u32 = 8;
pub(crate) const FE_HK: u32 = 16;
pub(crate) const FE_FCMP: u32 = 32;
/// Section 209BR: `TNEW` (the inline pool-pop allocation of 182AQ and the helper call behind it).
pub(crate) const FE_TNEW: u32 = 64;
/// Section 212BU: `TNEW` in the generic (non-fused) walk of `assemble_dl_in` (loop roots, segments, preludes, `TNEXT` traces ...).
pub(crate) const FE_TNEW_OLD: u32 = 128;
/// The `check` mode bit: every fast-path op is also emitted the generic way and the bytes are compared.
pub(crate) const FE_CHECK: u32 = 256;
/// Wave 16: non-guard integer ALU ops (`ADD`, `SUB`, `MUL`, `BAND`, `BOR`, `BXOR`) with `dst == ops[0]`.
pub(crate) const FE_INT_ALU: u32 = 512;
/// Wave 16: ordered integer comparison guards (`LT`, `LE`, `GT`, `GE`, `ULT`).
pub(crate) const FE_ORD_CMP: u32 = 1024;

/// `check` mode only: per op, the instructions the fast path took (`[0]`) and the ones it left to the generic path (`[1]`).
static STAT: [std::sync::atomic::AtomicU64; 512] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 512];

/// The `[trace] fastemit` line of the verbose statistics (`None`: nothing counted).
pub(crate) fn stats_line() -> Option<String> {
    let mut o = String::new();
    for op in [
        TOp::Eq,
        TOp::Ne,
        TOp::Fload,
        TOp::Sload,
        TOp::Eqref,
        TOp::Fcmp,
        TOp::Hrefk,
        TOp::Tnew,
        TOp::Add,
        TOp::Sub,
        TOp::Mul,
        TOp::Band,
        TOp::Bor,
        TOp::Bxor,
        TOp::Lt,
        TOp::Le,
        TOp::Gt,
        TOp::Ge,
        TOp::Ult,
    ] {
        let k = op as usize;
        let (h, d) = (
            STAT[k].load(std::sync::atomic::Ordering::Relaxed),
            STAT[256 + k].load(std::sync::atomic::Ordering::Relaxed),
        );
        if h + d != 0 {
            o += &format!(" {}: fast {h} generic {d};", op.name());
        }
    }
    (!o.is_empty()).then(|| format!("[trace] fastemit (check mode):{o}"))
}

fn stat(op: TOp, hit: bool) {
    STAT[usize::from(!hit) * 256 + op as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// The family of an op (0: none).
#[inline(always)]
pub(crate) fn family(op: TOp) -> u32 {
    match op {
        TOp::Eq | TOp::Ne => FE_CMP,
        TOp::Fload => FE_FLOAD,
        TOp::Sload => FE_SLOAD,
        TOp::Eqref => FE_EQREF,
        TOp::Hrefk => FE_HK,
        TOp::Fcmp => FE_FCMP,
        TOp::Tnew => FE_TNEW,
        TOp::Add | TOp::Sub | TOp::Mul | TOp::Band | TOp::Bor | TOp::Bxor => FE_INT_ALU,
        TOp::Lt | TOp::Le | TOp::Gt | TOp::Ge | TOp::Ult => FE_ORD_CMP,
        _ => 0,
    }
}

impl Cx<'_> {
    /// Is the fast path usable at all for this trace's body (decided once)? The direct encoder is on, the micro-op map and the exit storm are
    /// off, no refund trampolines.
    pub(crate) fn fast_env_ok(&self) -> bool {
        self.enc.is_some() && !asmmap_on() && self.env.exitstorm.is_none() && self.bh.is_none()
    }

    /// The fused pass's hook for instruction `i` (section 200BI): emits it (and, for an `HREFK` that waits for its `HLOAD`, both) the lean way and
    /// ends the group; `false`: nothing was emitted, the generic loop runs. `held`: the `HLOAD` waiting for this `HREFK`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fast_run(
        &mut self,
        i: usize,
        held: Option<usize>,
        placeholder: Option<usize>,
        fe: u32,
        check: bool,
        loop_l: L,
        cuts: &mut [[u32; 3]],
    ) -> bool {
        let op = self.ir.ins[i].op;
        if fe & family(op) == 0 || placeholder == Some(i) {
            return false;
        }
        let pair = match held {
            None => false,
            Some(h) if op == TOp::Hrefk && h == i + 1 && placeholder != Some(h) => true,
            _ => return false,
        };
        let a = &self.fal.ins[i];
        if a.npre | a.npost | a.nst != 0 {
            return false;
        }
        if pair {
            let b = &self.fal.ins[i + 1];
            if b.npre | b.npost | b.nst != 0 {
                return false;
            }
        } else if op == TOp::Hrefk {
            // (an `HREFK` that is not the front of a pair: the generic path)
            return false;
        }
        let Some(c0) = self.enc.as_deref().map(|e| e.cut()) else {
            return false;
        };
        if pair {
            let Some(c1) = self.fast_pair_step(i, check, loop_l) else {
                return false;
            };
            cuts[i] = c0;
            cuts[i + 1] = c1;
        } else {
            if !self.fast_step(i, check, loop_l) {
                return false;
            }
            cuts[i] = c0;
        }
        let e = self.enc.as_deref_mut().expect("encoder");
        let base = e.end_group();
        let last = if pair { i + 1 } else { i };
        for c in &mut cuts[i..=last] {
            c[0] = base - c[0];
        }
        true
    }

    /// [`Cx::fast_step`] for an `HREFK` and the `HLOAD` behind it: the cut between the two on success.
    fn fast_pair_step(&mut self, i: usize, check: bool, loop_l: L) -> Option<[u32; 3]> {
        if !check {
            return self.fe_hpair(i);
        }
        let m = self.enc.as_deref()?.chk_mark();
        let st0 = (self.fe_state(), self.stub_ix.clone(), self.disp_ix.clone());
        let c1 = match self.fe_hpair(i) {
            Some(c) => c,
            None => {
                stat(TOp::Hrefk, false);
                return None;
            }
        };
        stat(TOp::Hrefk, true);
        let post = self.fe_state();
        let enc = self.enc.as_deref_mut().expect("encoder");
        let fast = enc.chk_peek(m);
        enc.chk_rewind(m);
        self.fe_restore(st0);
        let mut c1g = [0; 3];
        for j in [i, i + 1] {
            if j == i + 1 {
                c1g = self.enc.as_deref().expect("encoder").cut();
            }
            self.pre(j);
            if self.ins(j, loop_l).is_err() {
                panic!("fastemit=check: instruction {j}: the fast path emitted, the generic path refused");
            }
            self.post(j);
        }
        let gen = self.enc.as_deref().expect("encoder").chk_peek(m);
        assert!(
            fast.3 && gen.3 && fast.0 == gen.0 && fast.1 == gen.1 && fast.2 == gen.2 && c1 == c1g,
            "fastemit=check: pair at {i}: fast {:02x?} {:?} {:?} {:?} / generic {:02x?} {:?} {:?} {:?}",
            fast.0,
            fast.1,
            fast.2,
            c1,
            gen.0,
            gen.1,
            gen.2,
            c1g
        );
        assert!(
            self.fe_state() == post,
            "fastemit=check: pair at {i}: labels / stubs / pair state differ: fast {:?} generic {:?}",
            post,
            self.fe_state()
        );
        Some(c1)
    }

    /// The fused pass's step for instruction `i` (nothing held, no reloads or stores around it): [`Cx::fast_ins`], and with `check` the generic
    /// path as well, whose bytes (and the labels it needs) are compared with the fast path's before it replaces them. `false`: nothing was
    /// emitted, the generic path has to run.
    pub(crate) fn fast_step(&mut self, i: usize, check: bool, loop_l: L) -> bool {
        if !check {
            return self.fast_ins(i);
        }
        let m = match self.enc.as_deref() {
            Some(e) => e.chk_mark(),
            None => return false,
        };
        let st0 = (self.fe_state(), self.stub_ix.clone(), self.disp_ix.clone());
        if !self.fast_ins(i) {
            stat(self.ir.ins[i].op, false);
            return false;
        }
        stat(self.ir.ins[i].op, true);
        // (what the fast path did besides the bytes: labels, stubs, the pair state; undone, the generic path starts from the same state)
        let post = self.fe_state();
        let enc = self.enc.as_deref_mut().expect("encoder");
        let fast = enc.chk_peek(m);
        enc.chk_rewind(m);
        self.fe_restore(st0);
        self.pre(i);
        if self.ins(i, loop_l).is_err() {
            panic!(
                "fastemit=check: instruction {i} ({:?}): the fast path emitted, the generic path refused",
                self.ir.ins[i].op
            );
        }
        self.post(i);
        let gen = self.enc.as_deref().expect("encoder").chk_peek(m);
        assert!(
            fast.3 && gen.3 && fast.0 == gen.0 && fast.1 == gen.1 && fast.2 == gen.2,
            "fastemit=check: instruction {i} ({:?}): fast {:02x?} {:?} {:?} / generic {:02x?} {:?} {:?}",
            self.ir.ins[i].op,
            fast.0,
            fast.1,
            fast.2,
            gen.0,
            gen.1,
            gen.2
        );
        assert!(
            self.fe_state() == post,
            "fastemit=check: instruction {i} ({:?}): labels / stubs / pair state differ: fast {:?} generic {:?}",
            self.ir.ins[i].op,
            post,
            self.fe_state()
        );
        true
    }

    /// Section 212BU (`fastemit` bit 128): `TNEW` in the generic walk (`assemble_dl_in`: the instruction in front of which `pre` ran, behind which `post`
    /// runs): the lean emitter of 209BR when the direct encoder is on and the inline allocation applies, else the generic path. Check mode
    /// (bit 256, `tnew_fast` bit 4): both are emitted and the bytes, references, bindings and labels compared.
    pub(crate) fn ins_tnew_lean(&mut self, i: usize, loop_l: L) -> Result<(), AsmError> {
        let ir = self.ir;
        let ins = &ir.ins[i];
        let check = self.env.tnew_fast & 16 != 0;
        let Ok(site) = self.call_site(i) else {
            return self.ins(i, loop_l);
        };
        // (MUTANT `fastemit_tnew_old_live`: the call site the lean emitter gets has no live registers)
        let mut site = site;
        if mutants::active("fastemit_tnew_old_live") {
            site.live.gpr = 0;
            site.live.xmm = 0;
        }
        let dst = self.dst(i);
        if self.enc.is_none() {
            return self.ins(i, loop_l);
        }
        if !check {
            if self.fe_tnew(i, ins, dst, site) {
                return Ok(());
            }
            return self.ins(i, loop_l);
        }
        let m = self.enc.as_deref().expect("encoder").chk_mark();
        let st0 = (self.fe_state(), self.stub_ix.clone(), self.disp_ix.clone());
        if !self.fe_tnew(i, ins, dst, site) {
            stat(TOp::Tnew, false);
            return self.ins(i, loop_l);
        }
        stat(TOp::Tnew, true);
        let post = self.fe_state();
        let enc = self.enc.as_deref_mut().expect("encoder");
        let fast = enc.chk_peek(m);
        enc.chk_rewind(m);
        self.fe_restore(st0);
        self.ins(i, loop_l)?;
        let gen = self.enc.as_deref().expect("encoder").chk_peek(m);
        assert!(
            fast.3 && gen.3 && fast.0 == gen.0 && fast.1 == gen.1 && fast.2 == gen.2,
            "fastemit=check (generic walk): TNEW {i}: fast {:02x?} {:?} {:?} / generic {:02x?} {:?} {:?}",
            fast.0,
            fast.1,
            fast.2,
            gen.0,
            gen.1,
            gen.2
        );
        assert!(
            self.fe_state() == post,
            "fastemit=check (generic walk): TNEW {i}: labels / stubs state differ: fast {:?} generic {:?}",
            post,
            self.fe_state()
        );
        Ok(())
    }

    /// The state the emitters of a family may change besides the encoder (`check` mode): labels, stubs, entry dispatches, the `HREFK` / `HLOAD`
    /// pair state.
    fn fe_state(&self) -> [usize; 6] {
        [
            self.p.nlabels as usize,
            self.stubs.len(),
            self.disps.len(),
            self.hk_fused_n as usize,
            self.hk_fused.unwrap_or(usize::MAX),
            self.hk_cold.len(),
        ]
    }

    /// Undoes what [`Cx::fe_state`] counted (the label tables were cloned before).
    fn fe_restore(&mut self, st: ([usize; 6], LabelTab, LabelTab)) {
        let (n, ix, dix) = st;
        self.p.nlabels = n[0] as u32;
        self.stubs.truncate(n[1]);
        self.disps.truncate(n[2]);
        self.hk_fused_n = n[3] as u32;
        self.hk_fused = (n[4] != usize::MAX).then_some(n[4]);
        self.hk_cold.truncate(n[5]);
        self.stub_ix = ix;
        self.disp_ix = dix;
    }

    /// Emits instruction `i` the lean way; `false` (nothing produced) when the generic path has to do it. The caller checked that the
    /// instruction has no reloads before / after it and no spill store, and is not the placeholder guard of a native trace.
    #[inline(always)]
    pub(crate) fn fast_ins(&mut self, i: usize) -> bool {
        let ir = self.ir;
        let ins = &ir.ins[i];
        let a = &self.fal.ins[i];
        let (dst, ops) = (a.dst, a.ops);
        match ins.op {
            TOp::Eq | TOp::Ne => self.fe_cmp(i, ins, ops),
            TOp::Fload => self.fe_fload(i, ins, dst, ops),
            TOp::Sload => self.fe_sload(i, ins, dst),
            TOp::Eqref => self.fe_eqref(i, ins, ops),
            TOp::Fcmp => self.fe_fcmp(i, ins, ops),
            TOp::Tnew => match self.fcall.filter(|c| c.at == i) {
                Some(site) => self.fe_tnew(i, ins, dst, site),
                None => false,
            },
            TOp::Add | TOp::Sub | TOp::Mul | TOp::Band | TOp::Bor | TOp::Bxor => {
                self.fe_int_alu(i, ins, dst, ops)
            }
            TOp::Lt | TOp::Le | TOp::Gt | TOp::Ge | TOp::Ult => self.fe_ord_cmp(ins, ops),
            _ => false,
        }
    }

    /// `EQ` / `NE` guard of a register against a register or a 32-bit constant: `cmp a, b; jcc exit` on the negated condition.
    #[inline(always)]
    fn fe_cmp(&mut self, i: usize, ins: &Ins, ops: [Loc; 3]) -> bool {
        let ir = self.ir;
        if ins.flags & F_GUARD == 0 {
            return false;
        }
        // (the continuation label of a fused string compare two instructions back; the guard behind an inline `NEWREF` emits nothing)
        if ins.op == TOp::Eq {
            if i >= 2 && ir.ins[i - 2].op == TOp::Lib {
                return false;
            }
        } else if TraceIr::is_ins(ins.a) && ir.at(ins.a).op == TOp::Newref {
            return false;
        }
        let Loc::G(a) = ops[0] else { return false };
        let Ok(x) = self.stub_label_checked(ins) else {
            return false;
        };
        // (a fused `BAND` / `FLOAD` operand is a memory compare: `ops[0]` is the table)
        if TraceIr::is_ins(ins.a) && self.al.fused[usize::from(ins.a - REF_BIAS)] {
            return self.fe_cmp_mem(ins, a, x);
        }
        let b = match ops[1] {
            Loc::G(r) => Src::V(r),
            Loc::Const(k) => match fits(self.kbits_of(k) as i64) {
                Some(v) => Src::Imm(v),
                None => return false,
            },
            _ => return false,
        };
        let cc = Self::fe_neg_cc(ins.op);
        match self.enc.as_deref_mut() {
            Some(e) => e.f_br(cc, a, b, x),
            None => return false,
        }
        true
    }

    /// Wave 16: non-guard integer ALU ops (`ADD`, `SUB`, `MUL`, `BAND`, `BOR`, `BXOR`) with `dst == ops[0]`.
    #[inline(always)]
    fn fe_int_alu(&mut self, i: usize, ins: &Ins, dst: Loc, ops: [Loc; 3]) -> bool {
        if ins.t != Ty::Int || ins.flags & F_GUARD != 0 || self.al.fused[i] {
            return false;
        }
        let (Loc::G(d), Loc::G(a)) = (dst, ops[0]) else {
            return false;
        };
        if d != a || (ins.op == TOp::Add && self.is_unbias_add(i)) {
            return false;
        }
        let b = match ops[1] {
            Loc::G(r) => Src::V(r),
            Loc::Const(k) => match fits(self.kbits_of(k) as i64) {
                Some(v) => Src::Imm(v),
                None => return false,
            },
            _ => return false,
        };
        let Some(e) = self.enc.as_deref_mut() else {
            return false;
        };
        match ins.op {
            TOp::Add => e.f_alu(0, d, b),
            TOp::Bor => e.f_alu(1, d, b),
            TOp::Band => e.f_alu(4, d, b),
            TOp::Sub => e.f_alu(5, d, b),
            TOp::Bxor => e.f_alu(6, d, b),
            TOp::Mul => e.op(Op::Mul(d, b)),
            _ => return false,
        }
        true
    }

    /// Wave 16: ordered integer comparison guards (`LT`, `LE`, `GT`, `GE`, `ULT`): `cmp a, b; jcc exit`.
    #[inline(always)]
    fn fe_ord_cmp(&mut self, ins: &Ins, ops: [Loc; 3]) -> bool {
        if ins.flags & F_GUARD == 0 {
            return false;
        }
        if TraceIr::is_ins(ins.a) && self.al.fused[usize::from(ins.a - REF_BIAS)] {
            return false;
        }
        let Loc::G(a) = ops[0] else { return false };
        let b = match ops[1] {
            Loc::G(r) => Src::V(r),
            Loc::Const(k) => match fits(self.kbits_of(k) as i64) {
                Some(v) => Src::Imm(v),
                None => return false,
            },
            _ => return false,
        };
        let cc = neg_cc(match ins.op {
            TOp::Lt => Cc::Lt,
            TOp::Le => Cc::Le,
            TOp::Gt => Cc::Gt,
            TOp::Ge => Cc::Ge,
            TOp::Ult => Cc::Ult,
            _ => return false,
        });
        let Ok(x) = self.stub_label_checked(ins) else {
            return false;
        };
        match self.enc.as_deref_mut() {
            Some(e) => e.f_br(cc, a, b, x),
            None => return false,
        }
        true
    }

    /// The condition a guard `EQ` / `NE` leaves on: the negation of the relation it asserts.
    /// (MUTANT `fastemit_cmp_cc`: the guard leaves on the relation itself.)
    #[inline(always)]
    fn fe_neg_cc(op: TOp) -> Cc {
        if (op == TOp::Eq) != mutants::active("fastemit_cmp_cc") {
            Cc::Ne
        } else {
            Cc::Eq
        }
    }

    /// The exit label of a compare guard (asked after the checks that send the instruction to the generic path, before its first byte; the
    /// generic path asks for it first, but a refusal leaves no trace of it: the label of a snapshot is created once, by whoever asks first).
    #[inline(always)]
    fn stub_label_checked(&mut self, ins: &Ins) -> Result<L, AsmError> {
        self.stub_label(aux_snap(ins.aux), false)
    }

    /// `EQ` / `NE` of a field or a flags mask that was fused into the compare (`peep`): `cmp [t + off], imm; jcc exit` /
    /// `test byte [t + flags], mask; jcc exit`, `t` in `a`.
    #[inline(always)]
    fn fe_cmp_mem(&mut self, ins: &Ins, t: V, x: L) -> bool {
        let ir = self.ir;
        let f = ir.at(ins.a);
        let cc = Self::fe_neg_cc(ins.op);
        if f.op == TOp::Band {
            let Some(c) = ir.as_int(f.b) else {
                return false;
            };
            return match self.enc.as_deref_mut() {
                Some(e) => {
                    e.op(Op::TstM {
                        cc,
                        m: rm(t, table::FLAGS as i32),
                        imm: c as u8,
                        to: x,
                    });
                    true
                }
                None => false,
            };
        }
        let (w, off) = match f.b {
            b if b == Field::Asize as Ref => (W::B4, table::ASIZE),
            b if b == Field::Flags as Ref => (W::B1, table::FLAGS),
            b if b == Field::Lsizenode as Ref => (W::B1, table::LSIZENODE),
            _ => return false,
        };
        let Some(c) = ir.as_int(ins.b) else {
            return false;
        };
        match self.enc.as_deref_mut() {
            Some(e) => {
                e.f_brm(cc, w, rm(t, off as i32), c as i32, x);
                true
            }
            None => false,
        }
    }

    /// A table field load (`FLOAD`): `mov d, [t + off]`; a field load fused into its compare emits nothing.
    #[inline(always)]
    fn fe_fload(&mut self, i: usize, ins: &Ins, dst: Loc, ops: [Loc; 3]) -> bool {
        if self.al.fused[i] {
            return true;
        }
        let Loc::G(d) = dst else { return false };
        let Loc::G(t) = ops[0] else { return false };
        let (w, off) = match ins.b {
            b if b == Field::Asize as Ref => (W::B4, table::ASIZE),
            b if b == Field::Array as Ref => (W::B8, table::ARRAY),
            b if b == Field::Metatable as Ref => (W::B8, table::METATABLE),
            b if b == Field::Flags as Ref => (W::B1, table::FLAGS),
            b if b == Field::Lsizenode as Ref => (W::B1, table::LSIZENODE),
            b if b == Field::Node as Ref => (W::B8, table::NODE),
            _ => return false,
        };
        // (MUTANT `fastemit_fload_off`: the field is read one byte off)
        let off = off as i32 + i32::from(mutants::active("fastemit_fload_off"));
        match self.enc.as_deref_mut() {
            Some(e) => e.f_ld(d, w, rm(t, off)),
            None => return false,
        }
        true
    }

    /// `SLOAD` of a frame slot: the type guard (`cmp byte [slot], tag; jne exit`, or the nil test) and the payload load.
    #[inline(always)]
    fn fe_sload(&mut self, i: usize, ins: &Ins, dst: Loc) -> bool {
        if aux_bits(ins.aux) & (SLOAD_CARRIED | SLOAD_ANYNUM) != 0 {
            return false;
        }
        let slot = ins.a;
        let guard = aux_bits(ins.aux) & 1 != 0 && !mutants::active("entry_no_typecheck");
        let mut tag = None;
        if guard && ins.t != Ty::Nil {
            match tag_of(ins.t) {
                Some(g) => tag = Some(g),
                None => return false,
            }
        }
        let load = match dst {
            Loc::G(d) => Some((d, matches!(ins.t, Ty::Nil | Ty::False | Ty::True))),
            _ => None,
        };
        // (the exit label is asked where the generic path asks it: before the first byte of the guard)
        let x = if guard {
            let snap = aux_snap(ins.aux);
            let l = if self.env.head == 0 {
                self.stub_label(snap, false)
            } else {
                // (an entry check of a rolled root / a link root: the exit depends on the snapshot's shape)
                self.plain_guard_label(i)
            };
            match l {
                Ok(l) => l,
                Err(_) => return false,
            }
        } else {
            NO_L
        };
        let Some(e) = self.enc.as_deref_mut() else {
            return false;
        };
        if guard {
            match tag {
                None => {
                    // any nil variant (nil, empty, absent key): `tag & 0x0F == 0`
                    e.f_ld(7, W::B1, fm(slot, 0));
                    e.f_alu(4, 7, Src::Imm(0x0F));
                    e.f_br(Cc::Ne, 7, Src::Imm(0), x);
                }
                Some(g) => {
                    // (MUTANT `fastemit_sload_tag`: the guard compares the tag one off)
                    let g = g.wrapping_add(u8::from(mutants::active("fastemit_sload_tag")));
                    e.f_brm(Cc::Ne, W::B1, fm(slot, 0), i32::from(g as i8), x);
                }
            }
        }
        match (load, dst) {
            (Some((d, true)), _) => e.f_mov(d, 0),
            (Some((d, false)), _) => e.f_ld(d, W::B8, fm(slot, 8)),
            (None, Loc::X(d)) => e.f_mreg(1, d, fm(slot, 8)),
            _ => {}
        }
        true
    }

    /// The exit label of guard `i` where the generic path asks for it: the plain stub of its snapshot, or (a guard that can be an entry check of a
    /// rolled root / link root) whatever `plain_guard_label` decides.
    #[inline(always)]
    fn fe_label(&mut self, i: usize, ins: &Ins) -> Result<L, AsmError> {
        if self.env.head == 0 {
            self.stub_label(aux_snap(ins.aux), false)
        } else {
            self.plain_guard_label(i)
        }
    }

    /// `EQREF`: identity of a closure's prototype with a constant (one 64-bit compare against a register, or two 32-bit memory compares), or of a
    /// payload with a register / constant.
    #[inline(always)]
    fn fe_eqref(&mut self, i: usize, ins: &Ins, ops: [Loc; 3]) -> bool {
        // (generic-path mutants of the replicated code stay observable)
        if mutants::active("eqref_proto64_hi") {
            return false;
        }
        let ir = self.ir;
        let proto = match ir.kval_opt(ins.b) {
            Some(KVal::Ptr(addr, PtrKind::Proto)) => Some(addr),
            _ => None,
        };
        // (what is left to the generic path: a prototype of a non-register closure, constants on both sides, other locations)
        let (kind, a, b, k) = match (proto, ops[0], ops[1]) {
            (Some(addr), Loc::G(c), _) => (0u8, c, Src::Imm(0), addr),
            (Some(_), _, _) => return false,
            (None, Loc::G(a), Loc::G(b)) => (1, a, Src::V(b), 0),
            (None, Loc::G(a), Loc::Const(r)) => (2, a, Src::V(7), self.kbits_of(r)),
            (None, Loc::Const(r), Loc::G(b)) => (2, b, Src::V(7), self.kbits_of(r)),
            _ => return false,
        };
        let Ok(x) = self.fe_label(i, ins) else {
            return false;
        };
        let hk_key64 = self.env.hk_key64;
        // (MUTANT `fastemit_eqref_cc`: the guard leaves when the identity holds)
        let ne = if mutants::active("fastemit_eqref_cc") {
            Cc::Eq
        } else {
            Cc::Ne
        };
        let Some(e) = self.enc.as_deref_mut() else {
            return false;
        };
        match kind {
            0 if a != 7 && hk_key64 => {
                // J1-1: `movabs v7, proto; cmp [closure + P], v7; jne exit`
                e.f_mov(7, k);
                e.f_brmr(ne, rm(a, lclosure::PROTO as i32), 7, x);
            }
            0 => {
                // the callee closure's proto: 32 bits at a time (no register)
                for (half, off) in [(k as u32, 0), ((k >> 32) as u32, 4)] {
                    e.f_brm(
                        ne,
                        W::B4,
                        rm(a, lclosure::PROTO as i32 + off),
                        half as i32,
                        x,
                    );
                }
            }
            1 => e.f_br(ne, a, b, x),
            _ => {
                e.f_mov(7, k);
                e.f_br(ne, a, b, x);
            }
        }
        true
    }

    /// `FCMP` of two double registers: `ucomisd` and the jump (the exit on a failing compare; for an asserted-true compare a hop over a `jmp exit`).
    #[inline(always)]
    fn fe_fcmp(&mut self, i: usize, ins: &Ins, ops: [Loc; 3]) -> bool {
        if mutants::active("fcmp_negated") {
            return false;
        }
        let (Loc::X(ra), Loc::X(rb)) = (ops[0], ops[1]) else {
            return false;
        };
        let bits = aux_bits(ins.aux);
        let cc = match bits & 15 {
            0 => Cc::Eq,
            1 => Cc::Ne,
            2 => Cc::Lt,
            3 => Cc::Le,
            4 => Cc::Gt,
            5 => Cc::Ge,
            _ => return false,
        };
        // (MUTANT `fastemit_fcmp_cc`: a strict `<` is compiled as `<=`)
        let cc = if cc == Cc::Lt && mutants::active("fastemit_fcmp_cc") {
            Cc::Le
        } else {
            cc
        };
        let expect = bits >> 4 & 1 != 0;
        let Ok(x) = self.fe_label(i, ins) else {
            return false;
        };
        // (the generic path clears the saved list first; nothing is saved here)
        self.saved.clear();
        let single_not = expect && matches!(cc, Cc::Lt | Cc::Le | Cc::Gt | Cc::Ge);
        let ok = if expect && !single_not {
            Some(self.label())
        } else {
            None
        };
        let Some(e) = self.enc.as_deref_mut() else {
            return false;
        };
        if single_not {
            e.op(Op::FBrNotX {
                cc,
                a: ra,
                b: rb,
                to: x,
            });
            return true;
        }
        match ok {
            Some(ok) => {
                e.op(Op::FBrX {
                    cc,
                    a: ra,
                    b: rb,
                    to: ok,
                });
                e.f_jmp(x);
                e.f_bind(ok);
            }
            None => e.op(Op::FBrX {
                cc,
                a: ra,
                b: rb,
                to: x,
            }),
        }
        true
    }

    /// An `HREFK` fused into the `HLOAD` behind it (`b2hk`): the key checks (tag and address, or the 16-bit compare of the key tag with the value tag
    /// of the load), then the type check and the load through the node register. Returns the cut between the two instructions.
    #[inline(always)]
    fn fe_hpair(&mut self, i: usize) -> Option<[u32; 3]> {
        // (generic-path mutants of the replicated code stay observable)
        if mutants::active("hkfuse_tag_skip")
            || mutants::active("hrefk_key_skip")
            || mutants::active("hrefk_key64_hi")
            || mutants::active("hrefk_fold_wrong_disp")
            || mutants::active("hload_typecheck_skip")
            || mutants::active("hkfuse_split_never")
        {
            return None;
        }
        let ir = self.ir;
        let (h, l) = (&ir.ins[i], &ir.ins[i + 1]);
        if l.op != TOp::Hload || !self.env.b2_hk || !self.al.fused[i] {
            return None;
        }
        let (ha, la) = (&self.fal.ins[i], &self.fal.ins[i + 1]);
        let (hops, lops, ldst) = (ha.ops, la.ops, la.dst);
        let off = fits(i64::from(hrefk_idx(aux_bits(h.aux))) * node::SIZE as i64)?;
        let Loc::Const(kr) = hops[1] else { return None };
        let Loc::G(n) = hops[0] else { return None };
        let Loc::G(base) = lops[0] else { return None };
        let bits = aux_bits(l.aux);
        if bits & (HLOAD_KIND | HLOAD_WIDEN) != 0 {
            return None;
        }
        let (tt_off, val_off) = if bits & 2 != 0 {
            (node::KEY_TT, node::KEY)
        } else {
            (node::VAL_TT, node::VAL)
        };
        let covered = self.hk_covered(i);
        let fuse = self.hk_fuse_tag(i);
        if matches!(fuse, Some((_, true))) {
            return None;
        }
        // the type check of the load (none when its tag was compared with the key's): decided before the first byte
        // (MUTANT `fastemit_hk_tag`: the load's own type check is dropped)
        let check_tag = bits & 1 != 0 && fuse.is_none() && !mutants::active("fastemit_hk_tag");
        let tag = if check_tag && l.t != Ty::Nil {
            Some(tag_of(l.t)?)
        } else {
            None
        };
        let key = self.kbits_of(kr);
        let x = self.stub_label(aux_snap(h.aux), false).ok()?;
        let x2 = if check_tag {
            self.stub_label(aux_snap(l.aux), false).ok()?
        } else {
            NO_L
        };
        let key64 = n != 7 && self.env.hk_key64;
        let anystr = l.flags & F_ANYSTR != 0;
        if fuse.is_some() {
            self.hk_fused_n += 1;
        }
        let e = self.enc.as_deref_mut()?;
        let at = |o: usize| rm(n, off + o as i32);
        if let Some((tg, _)) = fuse {
            e.f_brm16(
                Cc::Ne,
                at(node::VAL_TT),
                u16::from(tg) | (u16::from(ctb(LUA_VSHRSTR)) << 8),
                x,
            );
        } else if !covered {
            e.f_brm(
                Cc::Ne,
                W::B1,
                at(node::KEY_TT),
                i32::from(ctb(LUA_VSHRSTR) as i8),
                x,
            );
        }
        if !covered {
            if key64 {
                e.f_mov(7, key);
                e.f_brmr(Cc::Ne, at(node::KEY), 7, x);
            } else {
                for (half, o) in [(key as u32, 0), ((key >> 32) as u32, 4)] {
                    e.f_brm(Cc::Ne, W::B4, at(node::KEY + o as usize), half as i32, x);
                }
            }
        }
        let c1 = e.cut();
        let tt = rm(base, off + tt_off as i32);
        if check_tag {
            match tag {
                None => {
                    e.f_ld(7, W::B1, tt);
                    e.f_alu(4, 7, Src::Imm(0x0F));
                    e.f_br(Cc::Ne, 7, Src::Imm(0), x2);
                }
                Some(tg) if anystr => {
                    e.f_ld(7, W::B1, tt);
                    e.f_alu(4, 7, Src::Imm(ANYSTR_MASK));
                    e.f_br(Cc::Ne, 7, Src::Imm(i32::from(tg & ANYSTR_MASK as u8)), x2);
                }
                Some(tg) => e.f_brm(Cc::Ne, W::B1, tt, i32::from(tg as i8), x2),
            }
        }
        // (MUTANT `fastemit_hk_val`: the value is read from the tag word)
        let m = rm(
            base,
            off + val_off as i32 - 8 * i32::from(mutants::active("fastemit_hk_val")),
        );
        match ldst {
            Loc::G(d) => {
                if matches!(l.t, Ty::Nil | Ty::False | Ty::True) {
                    e.f_mov(d, 0);
                } else {
                    e.f_ld(d, W::B8, m);
                }
            }
            Loc::X(d) => e.f_mreg(1, d, m),
            _ => {}
        }
        Some(c1)
    }
}

/// Section 209BR: the mutants of the generic `TNEW` emitters ([`Cx::tnew_fast`], the encoder's store drop): the lean emitter declines while one is
/// active, so that a generic-path mutant is never hidden by it.
const TNEW_GENERIC_MUTANTS: [&str; 8] = [
    "tnewinl_never",
    "tnewinl_no_gc_check",
    "tnewinl_count_skip",
    "tnewinl_node_stale",
    "tnewinl_empty_node",
    "tnewinl_arr_hint_skip",
    "tnewinl_arr_cap_exact",
    "be2_enc_drop_store",
];

impl Cx<'_> {
    /// `TNEW` (section 209BR, `fastemit` bit 64): the whole instruction of [`Cx::class_a`] for the inline allocation (`tnewfast` bits 2 / 4: the
    /// pops off the pool's free lists, the collector's accounting, the header, the slow path's helper call) written straight into the direct
    /// encoder: the same bytes, references, labels and bindings as the generic path's ~60 micro-ops, without the micro-op values, the per-op
    /// encoder entries and the assembler behind `CallH` / `ShlI`. Declines (before anything was produced) wherever [`Cx::tnew_fast`] or
    /// `class_a` would not take the inline path.
    #[inline(never)]
    pub(crate) fn fe_tnew(&mut self, i: usize, ins: &Ins, dst: Loc, site: CallSite) -> bool {
        use rn_core::value::LUA_VTABLE;
        let Loc::G(d) = dst else { return false };
        let alloc_real = self.env.alloc == jit_tr_alloc as *const () as usize as u64;
        if self.env.tnew_fast & 2 == 0 || !alloc_real {
            return false;
        }
        let _ = i;
        let (b, c) = (u32::from(ins.a), ins.aux);
        let cells = self.env.tnew_cells;
        let g = self.env.gc_cells;
        let arr = c != 0;
        if cells.free == 0
            || g.total == 0
            || b > 3
            || (arr && (self.env.tnew_fast & 4 == 0 || b != 0 || c > 4))
            || TNEW_GENERIC_MUTANTS.iter().any(|m| mutants::active(m))
            || !self.enc.as_deref().is_some_and(|e| e.fe_ok())
        {
            return false;
        }
        let (ls, n, block) = if b == 0 {
            (0u8, 0usize, table::SIZE)
        } else {
            let ls = (b - 1) as u8;
            if ls >= cells.maxl {
                return false;
            }
            (ls, 1usize << ls, rn_core::table::co_block_bytes(ls))
        };
        let Some(counted) = rn_core::table::new_table_bytes(c, n as u32).map(|x| x as i32) else {
            return false;
        };
        // (5.4 arrays have no spare capacity: `arrcap(c) == c`, and the constructor's `alimit` is `c`)
        let acap = if c <= 2 && !cfg!(rustynail_lua54) {
            4usize
        } else {
            c as usize
        };
        let head2 = (cells.free + 8 * (9 * acap + 4).div_ceil(16)) as u64;
        // (MUTANT `fastemit_tnew_class`: the block is popped off the list of the next size class)
        let class_off = 8 * usize::from(mutants::active("fastemit_tnew_class"));
        let head = (cells.free + 8 * (block / 16) + class_off) as u64;
        let rel = |a: usize| i32::try_from(a as i64 - g.stp as i64).ok();
        let (Some(total), Some(virt), Some(ext), Some(limit), Some(thr), Some(s1), Some(s2)) = (
            rel(g.total),
            rel(g.virt),
            rel(g.ext),
            rel(g.limit),
            rel(g.threshold),
            rel(g.stress),
            rel(g.stress_steps),
        ) else {
            return false;
        };
        let Some(r) = (0..7u8).find(|&r| r != d) else {
            return false;
        };
        TNEW_INLINE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let m = spill_m(self.save_slot(self.saved.len()));
        let (slow, slow_r, done) = (self.label(), self.label(), self.label());
        // (MUTANT `fastemit_tnew_label`: the limit failures leave through the label that does not restore the saved register)
        let slow_l = if mutants::active("fastemit_tnew_label") {
            slow
        } else {
            slow_r
        };
        let f = if self.env.tnew_fast & 1 != 0 {
            jit_tr_tnew as *const () as usize as u64
        } else {
            self.env.alloc
        };
        let (a_arg, b_arg) = (ALLOC_TNEW | b << 8, c);
        let budget = self.env.budget_reg;
        let lf = rn_core::table::CO_HASH_OFF as i32;
        let noff = lf + rn_core::table::CO_SMALL_PREFIX as i32;
        // (MUTANT `fastemit_tnew_hdr`: the size exponent of the node part is one too large in the header word)
        let hdr = i32::from(LUA_VTABLE)
            | i32::from(rn_core::meta::MASKFLAGS | if n == 0 { table::BITDUMMY } else { 0 }) << 16
            | (i32::from(ls) + i32::from(mutants::active("fastemit_tnew_hdr"))) << 24;
        // (MUTANT `fastemit_tnew_save`: the lowest live register is not saved)
        let skip = if mutants::active("fastemit_tnew_save") && site.live.gpr & !0x80 != 0 {
            (site.live.gpr & !0x80).trailing_zeros() as u8
        } else {
            u8::MAX
        };
        let Some(e) = self.enc.as_deref_mut() else {
            return false;
        };
        e.st_raw(W::B8, m, Src::V(r));
        e.mov_raw(d, head);
        e.brm_raw(Cc::Eq, W::B8, rm(d, 0), 0, slow_l);
        if arr {
            if head2 == head {
                e.ld_raw(d, W::B8, rm(d, 0));
            } else {
                e.mov_raw(d, head2);
            }
            e.brm_raw(Cc::Eq, W::B8, rm(d, 0), 0, slow_l);
        }
        e.mov_raw(7, g.stp as u64);
        for off in [0, s1, s2] {
            e.brm_raw(Cc::Ne, W::B1, rm(7, off), 0, slow_l);
        }
        e.ld_raw(r, W::B8, rm(7, total));
        e.ld_raw(d, W::B8, rm(7, virt));
        e.alu(0, d, Src::V(r));
        e.alu(0, d, Src::Imm(counted + 1));
        e.brmr_raw(Cc::Ult, rm(7, thr), d, slow_l);
        e.ld_raw(d, W::B8, rm(7, ext));
        e.alu(0, d, Src::V(r));
        e.alu(0, d, Src::Imm(counted));
        e.brmr_raw(Cc::Ult, rm(7, limit), d, slow_l);
        e.addm_raw(W::B8, rm(7, total), counted);
        e.mov_raw(7, head);
        e.ld_raw(d, W::B8, rm(7, 0));
        e.ld_raw(r, W::B8, rm(d, 0));
        e.st_raw(W::B8, rm(7, 0), Src::V(r));
        e.mov_raw(7, cells.allgc as u64);
        e.ld_raw(r, W::B8, rm(7, 0));
        e.st_raw(W::B8, rm(d, 0), Src::V(r));
        e.st_raw(W::B8, rm(7, 0), Src::V(d));
        if arr {
            e.mov_raw(7, head2);
            e.ld_raw(r, W::B8, rm(7, 0));
            e.st_raw(W::B8, rm(d, table::ARRAY as i32), Src::V(r));
            e.ld_raw(r, W::B8, rm(r, 0));
            e.st_raw(W::B8, rm(7, 0), Src::V(r));
        }
        e.mov_raw(7, cells.white as u64);
        e.ld_raw(r, W::B1, rm(7, 0));
        e.shli_raw(r, 8);
        e.alu(1, r, Src::Imm(hdr));
        e.st_raw(W::B8, rm(d, 8), Src::V(r));
        if n == 0 {
            e.mov_raw(r, cells.dummy as u64);
        } else {
            e.lea_raw(r, rm(d, noff));
        }
        e.st_raw(W::B8, rm(d, table::NODE as i32), Src::V(r));
        // (as `Cx::tnew_fast`: the 5.4 `lastfree` word)
        if cfg!(rustynail_lua54) && n != 0 {
            e.lea_raw(r, rm(d, noff + (n * node::SIZE) as i32));
            e.st_raw(W::B8, rm(d, lf), Src::V(r));
        }
        if arr {
            e.st_raw(W::B4, rm(d, table::ASIZE as i32), Src::Imm(c as i32));
            e.ld_raw(r, W::B8, rm(d, table::ARRAY as i32));
            e.lea_raw(r, rm(r, (acap * 8) as i32));
            e.st_raw(W::B8, rm(d, table::ARRAY as i32), Src::V(r));
            e.st_raw(
                W::B4,
                rm(r, table::LENHINT as i32),
                Src::Imm(if cfg!(rustynail_lua54) { c } else { c / 2 } as i32),
            );
            for k in 0..c as usize {
                e.st_raw(
                    W::B1,
                    rm(r, (table::ARRAY_TAG_BASE + k) as i32),
                    Src::Imm(i32::from(rn_core::value::LUA_VEMPTY)),
                );
            }
        } else {
            e.st_raw(W::B8, rm(d, table::ARRAY as i32), Src::Imm(0));
        }
        e.st_raw(W::B8, rm(d, table::METATABLE as i32), Src::Imm(0));
        e.st_raw(W::B8, rm(d, table::METATABLE as i32 + 8), Src::Imm(0));
        for k in 0..n {
            let o = noff + (k * node::SIZE) as i32;
            e.st_raw(W::B8, rm(d, o), Src::Imm(0));
            e.st_raw(
                W::B8,
                rm(d, o + 8),
                Src::Imm(rn_core::table::NODE_EMPTY_W1 as i32),
            );
            e.st_raw(W::B8, rm(d, o + 16), Src::Imm(0));
        }
        e.ld_raw(r, W::B8, m);
        e.jmp_raw(done);
        e.bind_raw(slow_r);
        e.ld_raw(r, W::B8, m);
        e.bind_raw(slow);
        // the helper call: the live registers around it (`save_live` / `reload_live`)
        if let Some(rb) = budget {
            e.st_raw(
                W::B8,
                area_m(exit_area::GPR + 8 * usize::from(rb)),
                Src::V(rb),
            );
        }
        for gr in 0..crate::tr::ra::NGPR as u8 {
            if site.live.gpr >> gr & 1 != 0 && gr != 7 && gr != skip {
                e.st_raw(
                    W::B8,
                    area_m(exit_area::GPR + 8 * usize::from(gr)),
                    Src::V(gr),
                );
            }
        }
        for x in 0..16u8 {
            if site.live.xmm >> x & 1 != 0 {
                e.fmem_raw(2, x, area_m(exit_area::XMM + 8 * usize::from(x)));
            }
        }
        e.callh_raw(f, a_arg, b_arg);
        if let Some(rb) = budget {
            e.ld_raw(rb, W::B8, area_m(exit_area::GPR + 8 * usize::from(rb)));
        }
        for gr in 0..crate::tr::ra::NGPR as u8 {
            if site.live.gpr >> gr & 1 != 0 && gr != 7 {
                e.ld_raw(gr, W::B8, area_m(exit_area::GPR + 8 * usize::from(gr)));
            }
        }
        for x in 0..16u8 {
            if site.live.xmm >> x & 1 != 0 {
                e.fmem_raw(1, x, area_m(exit_area::XMM + 8 * usize::from(x)));
            }
        }
        e.ld_raw(d, W::B8, area_m(exit_area::ARGS));
        e.bind_raw(done);
        true
    }
}
