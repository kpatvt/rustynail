//! Section 141C: the back end's encoders of the IR ops the coverage stage added (calls, stores, barriers, allocations, the
//! integer bit operations, float math), each small and isolated from the pass's loop handling. Every register choice of an
//! instruction is made before its bytes are written (the pass's rule).
//!
//! Calls (LuaJIT `asm_gencall`): every allocatable register is caller-saved in the C ABI, so a call evicts every live register
//! (the value is reloaded from its spill slot behind the call; its definition stores it there), then the arguments are allocated
//! straight into the ABI registers (`rdi rsi rdx rcx`, `xmm0 xmm1`), the thread is `r12`. The result comes back in `rax` /
//! `xmm0` and is moved to the destination. The barriers' slow paths are cold brackets instead: the live registers are saved on
//! the stack around the call, and the fast path is a test and a jump over the bracket.

use super::super::call::{Kind, CALLS, CI_TBAR, CI_UBAR};
use super::*;

/// The integer argument registers of the C ABI.
const ARG_GPR: [Reg; 6] = [7, 6, 2, 1, 8, 9];

impl Asm {
    /// Evicts the value held by register `g` (reloaded from its spill slot behind the instruction being assembled).
    fn evict_reg(&mut self, g: Reg) {
        let o = self.owner[g as usize] as u32;
        if o == 0 {
            return;
        }
        let s = self.spill_slot(o);
        self.mov_rm(g, self.abi.ea, self.abi.spill + 8 * (s as i32 - 1));
        *ixm!(self.reg, Self::ri(o)) = RID_NONE;
        self.free |= 1 << g;
        self.owner[g as usize] = 0;
    }

    /// The arguments of a `CALLN` / allocation: its `CARG` list flattened in order.
    fn call_args(ir: &Ir, a: u32, out: &mut [u32; 4], n: &mut usize) {
        if a == 0 {
            return;
        }
        if !is_k(a) && ir.at(a).o == CARG {
            let c = ir.at(a);
            Self::call_args(ir, c.op1 as u32, out, n);
            Self::call_args(ir, c.op2 as u32, out, n);
            return;
        }
        if *n < 4 {
            out[*n] = a;
        }
        *n += 1;
    }

    /// A call of `cid` with the arguments `args` for instruction `r` (result: its type's register, `RID_NONE` for none); `guard`: the
    /// call returns 0 to say "nothing done": the trace exits to `stub`.
    pub(super) fn call(
        &mut self,
        ir: &Ir,
        r: u32,
        cid: u16,
        args: &[u32],
        guard: Option<usize>,
        res: bool,
    ) {
        let desc = CALLS[cid as usize];
        let d = if res { self.ra_dest(ir, r) } else { RID_NONE };
        // 143I: a loop's PHI register live across the call (141L: reserved, never evicted: its value has no valid spill slot in the loop
        // body) is saved in front of the call and restored right behind it (before the guard's test: the exit reads the register);
        // `rbp` is callee-saved. The PHI registers of a loop with calls are none of the registers the sequence writes (`call_writes`)
        // (MUTANT `v3_call_phi_evict`: the call evicts the PHI registers like any other: the loop is undone, rolled)
        let keep = if crate::tr::mutants::active("v3_call_phi_evict") {
            0
        } else {
            self.pinned & !self.free & (self.abi.gmask | FPR_MASK)
        };
        if keep & Self::call_writes(cid) != 0 {
            self.err = Some(AsmErr::Full);
            return;
        }
        let save = keep & !(1 << 5);
        let mut m = (self.abi.gmask | FPR_MASK) & !self.free & !keep;
        while m != 0 {
            let g = m.trailing_zeros() as Reg;
            m &= m - 1;
            self.evict_reg(g);
        }
        if d != RID_NONE {
            match desc.ret {
                Kind::Fp => self.mov_rr(d, FPR),
                Kind::Int if d >= FPR => self.mov_rr(d, 0),
                Kind::Int => self.op_rr(0, true, &[0x8B], d, 0),
            }
        }
        if let Some(stub) = guard {
            self.jcc(CC_E, stub);
            self.put(&[0x48, 0x85, 0xC0]); // test rax, rax
        }
        let mut m = save;
        while m != 0 {
            let g = m.trailing_zeros() as Reg;
            m &= m - 1;
            let s = self.pin_slot_of(g);
            self.mov_rm(g, self.abi.ea, self.abi.spill + 8 * (s as i32 - 1));
        }
        self.put(&[0xFF, 0xD0]); // call rax
        self.mov_ri(0, (desc.addr)());
        let (mut gi, mut fi) = (usize::from(desc.th), 0u8);
        for &a in args {
            let target = if desc.fp_args {
                fi += 1;
                FPR + fi - 1
            } else {
                gi += 1;
                ARG_GPR[gi - 1]
            };
            if is_k(a) {
                let v = self.kbits(ir, a);
                if target >= FPR {
                    self.mov_rr(target, 0);
                    self.mov_ri(0, v);
                } else {
                    self.mov_ri(target, v);
                }
                continue;
            }
            let g = ix!(self.reg, Self::ri(a));
            if g != RID_NONE {
                self.mov_rr(target, g);
            } else {
                self.take(a, target);
            }
        }
        if desc.th {
            self.op_rr(0, true, &[0x8B], 7, 12); // mov rdi, r12
        }
        let mut m = save;
        while m != 0 {
            let g = m.trailing_zeros() as Reg;
            m &= m - 1;
            let s = self.pin_slot_of(g);
            self.mov_mr(self.abi.ea, self.abi.spill + 8 * (s as i32 - 1), g);
        }
    }

    /// 143I: the call id of a back-end op that calls a helper through [`Asm::call`] (`None`: no call).
    pub(super) fn call_id(i: Ins) -> Option<u16> {
        match i.o {
            CALLN => Some(i.op2),
            TNEW => Some(super::super::call::CI_TNEW),
            NEWREF => Some(super::super::call::CI_NEWREF),
            FSTORE => Some(super::super::call::CI_SETMT),
            _ => None,
        }
    }

    /// 143I: the allocatable registers the sequence of a call of `cid` writes besides the callee's clobbers (which the save / restore of
    /// the PHI registers covers): its argument registers (`rdi` for the thread, the integer or float ones of its arguments) and `xmm0` for
    /// a float result (the integer result is `rax`, never allocated).
    pub(super) fn call_writes(cid: u16) -> u32 {
        let desc = CALLS[cid as usize];
        let th = usize::from(desc.th);
        let n = usize::from(desc.nargs);
        let mut m = 0u32;
        if desc.fp_args {
            for j in 0..n.min(16) {
                m |= 1 << (FPR as usize + j);
            }
            if th == 1 {
                m |= 1 << ARG_GPR[0];
            }
        } else {
            for &g in &ARG_GPR[..(th + n).min(ARG_GPR.len())] {
                m |= 1 << g;
            }
        }
        if desc.ret == Kind::Fp {
            m |= 1 << FPR;
        }
        m
    }

    /// 143I: the spill slot where calls save PHI register `g` (one per register and trace, no ref owns it).
    fn pin_slot_of(&mut self, g: Reg) -> u8 {
        let s = self.pin_slot[g as usize];
        if s != 0 {
            return s;
        }
        if self.nspill == self.abi.nspill {
            self.err = Some(AsmErr::Full);
            return 1;
        }
        self.nspill += 1;
        self.pin_slot[g as usize] = self.nspill;
        self.nspill
    }

    /// 142C: `RETF` (see `ir::RETF`; the old back end's `Cx::retf`), written backwards.
    pub(super) fn retf(&mut self, ir: &Ir, i: Ins, stub: usize) {
        use rn_core::jit_hooks::thread as thr;
        use rn_core::jit_layout::callinfo as cil;
        let spc = self.kbits(ir, i.op1 as u32);
        let bits = self.kbits(ir, i.op2 as u32) as u32;
        let (cs, delta, k) = (bits & 0xFF, bits >> 8 & 0xFF, bits >> 16 & 1);
        let t = self.pick(self.abi.gmask, 0);
        // the pop (executed last): the caller's frame is the running one, its constants in r14
        self.mov_rm(14, 13, cil::KCACHE as i32);
        self.alu_ri(5, 3, 16 * delta as i32); // sub rbx, 16 * delta
        self.mov_mr(12, thr::CI as i32, 13);
        self.mov_rm(13, 13, cil::PREVIOUS as i32);
        if k != 0 {
            // `luaF_close` is a no-op: no to-be-closed variable, no open upvalue at or above the frame base
            let ok = self.mcp;
            self.jcc(0x3, stub); // jae
            self.op_rr(0, true, &[0x3B], 0, 3); // cmp rax, rbx
            self.mov_rm(0, 0, lay::upval::V as i32);
            self.jcc(CC_E, ok);
            self.op_rr(0, true, &[0x85], 0, 0); // test rax, rax
            self.mov_rm(0, 12, thr::OPENUPVAL as i32);
            self.jcc(CC_NE, stub);
            self.op_rr(0, true, &[0x85], 0, 0);
            self.mov_rm(0, 12, thr::TBC_LEN as i32);
        }
        // the caller is suspended at the recorded `CALL` (its prototype is the constant's, a dependency of the trace)
        self.jcc(CC_NE, stub);
        self.op_rr(0, true, &[0x3B], 0, t); // cmp rax, t
        self.mov_ri(t, spc);
        self.mov_rm(0, 0, cil::SAVEDPC as i32);
        // (the `savedpc` of a C frame is not maintained)
        self.jcc(CC_NE, stub);
        self.put(&(rn_core::state::CIST_C as i32).to_le_bytes());
        self.op_rm(0, false, &[0xF7], 0, 0, cil::CALLSTATUS as i32); // test dword [rax + callstatus], CIST_C
        self.mov_rm(0, 13, cil::PREVIOUS as i32);
        // the returning frame was called for `nresults` by a Lua instruction of this interpreter loop (no fresh / metamethod / hook state)
        self.jcc(CC_NE, stub);
        self.alu_ri(7, 0, cs as i32);
        self.alu_ri(4, 0, crate::tr::ir::RETF_CS_MASK as i32);
        self.op_rm(0, false, &[0x8B], 0, 13, cil::CALLSTATUS as i32); // mov eax, [r13 + callstatus]
    }

    /// 142C: `TAILF` (see `ir::TAILF`), written backwards.
    pub(super) fn tailf(&mut self, ir: &Ir, i: Ins) {
        use rn_core::jit_layout::callinfo as cil;
        let pp = self.kbits(ir, i.op2 as u32);
        // SAFETY: the prototype is a dependency of the trace (registered at the compile), alive while it is assembled.
        let p = unsafe { &*(pp as *const rn_core::func::Proto) };
        let (code, kp, ms) = (
            p.code_ptr() as u64,
            p.k_ptr() as u64,
            i32::from(p.maxstacksize),
        );
        let g = self.opreg(ir, i.op1 as u32, 0);
        let off = self.slot_off(0);
        let rb = self.abi.base;
        // (backwards) `CIST_TAIL`, the constants, `savedpc`, `top`, the function slot
        self.put(&(rn_core::state::CIST_TAIL as i32).to_le_bytes());
        self.op_rm(0, false, &[0x81], 1, 13, cil::CALLSTATUS as i32); // or dword [r13 + callstatus], CIST_TAIL
        self.op_rr(0, true, &[0x8B], 14, 0); // mov r14, rax
        self.mov_mr(13, cil::KCACHE as i32, 0);
        self.mov_ri(0, kp);
        self.mov_mr(13, cil::SAVEDPC as i32, 0);
        self.mov_ri(0, code);
        let top = ms + 1;
        self.mov_mr(13, cil::TOP as i32, 0);
        self.alu_ri(0, 0, top); // add rax, 1 + maxstacksize
        self.mov_rm(0, 13, cil::FUNC as i32);
        self.mov_mi32(rb, off + lay::value::TAG as i32, i32::from(tag_of(T_LFN)));
        self.mov_mr(rb, off + lay::value::PAYLOAD as i32, g);
    }

    /// `CALLN args cid`: a pure call whose result is unused is dead.
    pub(super) fn calln(&mut self, ir: &Ir, r: u32, i: Ins, stub: usize) {
        let cid = i.op2;
        if cid <= super::super::call::CI_TLEN
            && !t_isguard(i.t)
            && ix!(self.reg, Self::ri(r)) == RID_NONE
            && ix!(self.spill, Self::ri(r)) == SPS_NONE
        {
            return;
        }
        let mut args = [0u32; 4];
        let mut n = 0;
        Self::call_args(ir, i.op1 as u32, &mut args, &mut n);
        if n > 4 {
            self.err = Some(AsmErr::Nyi(CALLN));
            return;
        }
        // (142C: a guarded call returns 0 for "nothing done": the trace exits before the bytecode)
        self.call(ir, r, cid, &args[..n], t_isguard(i.t).then_some(stub), true);
    }

    /// A cold bracket around a call of `cid` (thread, `args`): every live register is saved on the stack and restored after it. The
    /// arguments are read from those saves (registers) or are constants, so no argument move clobbers another. Written backwards: the
    /// caller writes the fast-path test and the jump over the bracket in front of it.
    fn cold_call(&mut self, cid: u16, args: &[(Reg, u64)]) {
        let desc = CALLS[cid as usize];
        let live =
            (self.abi.gmask | FPR_MASK) & !self.free | self.tmp & (self.abi.gmask | FPR_MASK);
        let n = live.count_ones() as i32;
        let frame = (8 * n + 15) & !15;
        // restore (executed last) and the frame
        if frame != 0 {
            self.alu_ri(0, 4, frame);
        }
        let mut k = 0;
        let mut m = live;
        let mut off = [0i32; 32];
        while m != 0 {
            let g = m.trailing_zeros() as Reg;
            m &= m - 1;
            off[g as usize] = 8 * k;
            self.mov_rm(g, 4, 8 * k);
            k += 1;
        }
        self.put(&[0xFF, 0xD0]); // call rax
        self.mov_ri(0, (desc.addr)());
        for (j, &(g, v)) in args.iter().enumerate() {
            let target = ARG_GPR[j + 1];
            if g == RID_NONE {
                self.mov_ri(target, v);
            } else {
                self.op_rm(0, true, &[0x8B], target, 4, off[g as usize]);
            }
        }
        self.op_rr(0, true, &[0x8B], 7, 12); // mov rdi, r12
        let mut m = live;
        while m != 0 {
            let g = m.trailing_zeros() as Reg;
            m &= m - 1;
            self.mov_mr(4, off[g as usize], g);
        }
        if frame != 0 {
            self.alu_ri(5, 4, frame);
        }
    }

    /// `TBAR t v` (`USTORE`'s barrier: `ubar`): when the container `t` is black, the slow path calls the barrier helper with the value
    /// (its payload and tag); the helper tests the value's colour itself.
    pub(super) fn barrier(&mut self, ir: &Ir, i: Ins, ubar: bool) {
        // (MUTANT `v3_tbar_skip`: a table's barrier assembles to nothing; 143I: 143F's guard form of `TBAR` gave way to this one)
        if !ubar && crate::tr::mutants::active("v3_tbar_skip") {
            return;
        }
        let (a, b) = (i.op1 as u32, i.op2 as u32);
        let t = self.opreg(ir, a, 0);
        let v = if is_k(b) {
            RID_NONE
        } else {
            self.opreg(ir, b, 0)
        };
        let tag = u64::from(tag_of(ir.at(b).t));
        let skip = self.mcp;
        let pay = if v == RID_NONE {
            (RID_NONE, self.kbits(ir, b))
        } else {
            (v, 0)
        };
        self.cold_call(
            if ubar { CI_UBAR } else { CI_TBAR },
            &[(t, 0), pay, (RID_NONE, tag)],
        );
        self.jcc(CC_E, skip);
        self.put(&[rn_core::gc::BLACKBIT]);
        self.op_rm(0, false, &[0xF6], 0, t, lay::table::MARKED as i32); // test byte [t + marked], BLACKBIT
    }

    /// The tag and payload stores of value `v` at `[base + disp]` (payload) / `[base + tdisp]` (the tag: a byte when `byte`).
    fn store_val(&mut self, ir: &Ir, v: u32, base: Reg, disp: i32, tdisp: i32, byte: bool) {
        let t = ir.at(v).t & T_MASK;
        let tag = tag_of(t);
        if byte {
            self.put(&[tag]);
            self.op_rm(0, false, &[0xC6], 0, base, tdisp);
        } else {
            self.mov_mi32(base, tdisp, i32::from(tag));
        }
        if t > T_TRUE {
            let g = self.opreg(ir, v, 1 << base);
            self.mov_mr(base, disp, g);
        }
    }

    /// `HSTORE ref v`: the node's value (payload, tag byte).
    pub(super) fn hstore(&mut self, ir: &Ir, i: Ins) {
        let p = self.opreg(ir, i.op1 as u32, 0);
        self.store_val(
            ir,
            i.op2 as u32,
            p,
            lay::node::VAL as i32,
            lay::node::VAL_TT as i32,
            true,
        );
    }

    /// `USTORE uref v`: the upvalue's value (through its `v` pointer).
    pub(super) fn ustore(&mut self, ir: &Ir, i: Ins) {
        let u = self.opreg(ir, i.op1 as u32, 0);
        let p = self.pick(self.abi.gmask, 1 << u);
        self.store_val(
            ir,
            i.op2 as u32,
            p,
            lay::value::PAYLOAD as i32,
            lay::value::TAG as i32,
            false,
        );
        self.mov_rm(p, u, lay::upval::V as i32);
    }

    /// Unary float / integer ops: `NEG`, `ABS`, `FSQRT`, `BNOT`.
    pub(super) fn unary(&mut self, ir: &Ir, r: u32, i: Ins) {
        let d = self.ra_dest(ir, r);
        if d == RID_NONE {
            return;
        }
        let a = i.op1 as u32;
        let s = if !is_k(a) && ix!(self.reg, Self::ri(a)) == RID_NONE {
            self.take(a, d);
            d
        } else {
            self.opreg(ir, a, 0)
        };
        match (i.o, d >= FPR) {
            (FSQRT, _) => {
                self.op_rr(0xF2, false, &[0x0F, 0x51], d - FPR, s - FPR);
                return;
            }
            (NEG | ABS, true) => {
                // the sign bit through rax (free between instructions): `movq rax, d; btc/btr rax, 63; movq d, rax`
                self.mov_rr(d, 0);
                self.put(&[0x48, 0x0F, 0xBA, if i.o == NEG { 0xF8 } else { 0xF0 }, 63]);
                self.mov_rr(0, d);
            }
            (NEG, false) => self.op_rr(0, true, &[0xF7], 3, d),
            (BNOT, false) => self.op_rr(0, true, &[0xF7], 2, d),
            _ => self.err = Some(AsmErr::Nyi(i.o)),
        }
        self.mov_rr(d, s);
    }

    /// Binary ops: float `MIN` / `MAX` (`minsd` / `maxsd`: op1 when it is strictly smaller / larger, else op2: Lua's `math.min` /
    /// `math.max` with op1 the next argument), the integer bit operations.
    pub(super) fn binary(&mut self, ir: &Ir, r: u32, i: Ins) {
        let d = self.ra_dest(ir, r);
        if d == RID_NONE {
            return;
        }
        let (a, b) = (i.op1 as u32, i.op2 as u32);
        let shift = matches!(i.o, BSHL | BSHR);
        let kb = if (shift || d < FPR) && is_k(b) {
            let v = self.kbits(ir, b) as i64;
            (shift || v as i32 as i64 == v).then_some(v as i32)
        } else {
            None
        };
        let rb = if kb.is_some() {
            RID_NONE
        } else {
            self.opreg(ir, b, 1 << d)
        };
        let ra = if a == b && rb != RID_NONE {
            rb
        } else if !is_k(a) && ix!(self.reg, Self::ri(a)) == RID_NONE {
            self.take(a, d);
            d
        } else {
            self.opreg(ir, a, 1 << d)
        };
        match i.o {
            MIN | MAX => self.op_rr(
                0xF2,
                false,
                &[0x0F, if i.o == MIN { 0x5D } else { 0x5F }],
                d - FPR,
                rb - FPR,
            ),
            BSHL | BSHR => {
                let k = kb.unwrap_or(0);
                if !(0..64).contains(&k) {
                    self.err = Some(AsmErr::Nyi(i.o));
                    return;
                }
                let ext = if i.o == BSHL { 4 } else { 5 };
                self.put(&[
                    0x48 | (d >> 3 & 1),
                    0xC1,
                    0xC0 | ext << 3 | (d & 7),
                    k as u8,
                ]);
            }
            _ => {
                let (ext, opc) = match i.o {
                    BAND => (4, 0x23),
                    BOR => (1, 0x0B),
                    _ => (6, 0x33),
                };
                match kb {
                    Some(k) => self.alu_ri(ext, d, k),
                    None => self.op_rr(0, true, &[opc], d, rb),
                }
            }
        }
        self.mov_rr(d, ra);
    }

    /// `TOINT x` (guard): `cvttsd2si`, converted back and compared: a fraction, an out-of-range value or a NaN exits.
    pub(super) fn toint(&mut self, ir: &Ir, r: u32, i: Ins, stub: usize) {
        let d0 = self.ra_dest(ir, r);
        let s = self.opreg(ir, i.op1 as u32, 0);
        let d = if d0 == RID_NONE {
            self.pick(self.abi.gmask, 0)
        } else {
            d0
        };
        let t = self.pick(FPR_MASK, 1 << s);
        self.jcc(0xA, stub); // jp
        self.jcc(CC_NE, stub);
        self.op_rr(0x66, false, &[0x0F, 0x2E], t - FPR, s - FPR); // ucomisd t, s
        self.op_rr(0xF2, true, &[0x0F, 0x2A], t - FPR, d); // cvtsi2sd t, d
        self.op_rr(0x66, false, &[0x0F, 0x57], t - FPR, t - FPR); // xorpd t, t
        self.op_rr(0xF2, true, &[0x0F, 0x2C], d, s - FPR); // cvttsd2si d, s
    }
}
