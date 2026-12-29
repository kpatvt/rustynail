//! x86-64 backend of the micro-op IR and the `jit_enter` thunk.
//!
//! Register assignment (docs/JIT_DESIGN.md section 1): `rbx` = frame base, `r12` = thread, `r13` = `CallInfo`,
//! `r14` = constants, `r15` = instruction budget word; virtual registers V0..V8 = `rsi rdi r8 r9 r10 r11
//! rcx rax rdx` (tier-1 templates use V0..V6 only; `rax`/`rdx` are also the implicit operands of division and the
//! exit-code register, see the clobber list in `ir`), `V9` = `rbp` and `V10` = `r14` (trace compiler only, see `ir::NV`), `X0..X15` = `xmm0..xmm15`.
//! `rbp` is the thunk's frame-pointer chain (nothing in generated code reads it; the thunk restores it).

use crate::arch::x86_64::*;
use crate::ir::{Base, Cc, FOp, Mi, Op, Program, Src, L, M, W, X};
use rn_core::jit_layout::callinfo;

pub(crate) const VREG: [Gpr; crate::ir::NV] = [RSI, RDI, R8, R9, R10, R11, RCX, RAX, RDX, RBP, R14];

thread_local! {
    /// Section 76.10 (`t1exit` bit 1): helper calls (`CallH`) go through one trampoline per helper and program (`mov rdi, r12; mov rsi, r13;
    /// movabs rax, f; jmp rax`, reached by `call rel32`: the helper sees the same stack and return address as with `call rax` at the site).
    static HTRAMP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// Section 132F (`RUSTYNAIL_JIT_ENC` bit 1): [`emit_ex`] relaxes the branches that fit to `rel8` ([`Assembler::relax_branches`]).
    static RELAX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Section 132F: runs `f` as a tier-1 encoding: the helper trampolines on or off ([`with_htramp`]) and, with `RUSTYNAIL_JIT_ENC` bit 1, the
/// branches relaxed to `rel8` (tier-1 code is never patched by offset; traces keep their `rel32` sites, which the exit and link patches rewrite).
pub fn with_tier1<T>(htramp: bool, f: impl FnOnce() -> T) -> T {
    let old = RELAX.with(|c| c.replace(crate::enc_bits() & 2 != 0));
    let r = with_htramp(htramp, f);
    RELAX.with(|c| c.set(old));
    r
}

/// Section 76.10: runs `f` with the helper trampolines on or off (the tier-1 compile sets them from `t1exit`).
pub fn with_htramp<T>(on: bool, f: impl FnOnce() -> T) -> T {
    let old = HTRAMP.with(|c| c.replace(on));
    let r = f();
    HTRAMP.with(|c| c.set(old));
    r
}

/// Stack bytes the thunk reserves after its six pushes (alignment).
const THUNK_PAD: i32 = 8;

fn vr(v: u8) -> Gpr {
    VREG[v as usize]
}

fn mem(m: &M) -> Mem {
    let b = match m.base {
        Base::Frame => RBX,
        Base::Ci => R13,
        Base::Thread => R12,
        Base::K => R14,
        Base::Cnt => R15,
        Base::Reg(v) => vr(v),
    };
    Mem::base_disp(b, m.off)
}

fn memi(m: &Mi) -> Mem {
    Mem::sib(vr(m.base), vr(m.idx), m.scale, m.off)
}

/// The scratch X register of ops that need one: `X0`, or `X1` when the operand itself is `X0`.
fn scratch(operand: X) -> X {
    if operand == 0 {
        1
    } else {
        0
    }
}

fn xr(x: X) -> Xmm {
    Xmm::new(x)
}

fn sse_op(op: FOp) -> SseOp {
    match op {
        FOp::Add => SseOp::Add,
        FOp::Sub => SseOp::Sub,
        FOp::Mul => SseOp::Mul,
        FOp::Div => SseOp::Div,
        FOp::Min => SseOp::Min,
        FOp::Max => SseOp::Max,
    }
}

fn cond(cc: Cc) -> Cond {
    match cc {
        Cc::Eq => Cond::E,
        Cc::Ne => Cond::Ne,
        Cc::Lt => Cond::L,
        Cc::Le => Cond::Le,
        Cc::Gt => Cond::G,
        Cc::Ge => Cond::Ge,
        Cc::Ult => Cond::B,
        Cc::Uge => Cond::Ae,
    }
}

/// Section 113D (`be2`): the encoding of the micro-ops that need no context (everything but `Bind`, the head padding ops, the helper
/// trampolines and blobs) as the arms of one `match`, behind the arms `$extra` of the user: [`emit_ex`] (its context ops) and
/// [`emit_plain`] (the direct body encoder, `benc::BodyEnc`). One `match`, so that the encoder of a program dispatches once per op.
macro_rules! op_match {
    ($a:ident, $lab:ident, $op:expr, { $($extra:tt)* }) => {
        match $op {
            $($extra)*
            Op::ExitStub { exitno, to, nop } => {
                debug_assert!(vr(7) == RAX, "the exit number travels in V7 = rax");
                $a.exit_stub(nop, exitno, $lab(to));
            }
            Op::Mov(v, i) => $a.mov_ri(vr(v), i as i64),
            Op::MovR(d, s) => $a.mov_rr(Size::S64, vr(d), vr(s)),
            Op::Ld { dst, w, m } => match w {
                W::B1 => $a.movzx_rm8(vr(dst), mem(&m)),
                W::B4 => $a.mov_rm(Size::S32, vr(dst), mem(&m)),
                W::B8 => $a.mov_rm(Size::S64, vr(dst), mem(&m)),
            },
            Op::St { w, m, src } => match (w, src) {
                (W::B1, Src::V(v)) => $a.mov_m8_r(mem(&m), vr(v)),
                (W::B4, Src::V(v)) => $a.mov_mr(Size::S32, mem(&m), vr(v)),
                (W::B8, Src::V(v)) => $a.mov_mr(Size::S64, mem(&m), vr(v)),
                (W::B1, Src::Imm(i)) => $a.mov_m8_i(mem(&m), i as i8),
                (W::B4, Src::Imm(i)) => $a.mov_mi(Size::S32, mem(&m), i),
                (W::B8, Src::Imm(i)) => $a.mov_mi(Size::S64, mem(&m), i),
            },
            Op::Lea(d, m) => $a.lea(Size::S64, vr(d), mem(&m)),
            Op::Add(d, s) => alu($a, Alu::Add, d, s),
            Op::Sub(d, s) => alu($a, Alu::Sub, d, s),
            Op::And(d, s) => alu($a, Alu::And, d, s),
            Op::Mul(d, s) => match s {
                Src::V(v) => $a.imul_rr(Size::S64, vr(d), vr(v)),
                Src::Imm(i) => $a.imul_rri(Size::S64, vr(d), vr(d), i),
            },
            Op::Or(d, s) => alu($a, Alu::Or, d, s),
            Op::Xor(d, s) => alu($a, Alu::Xor, d, s),
            Op::Neg(d) => $a.neg(Size::S64, vr(d)),
            Op::Not(d) => $a.not(Size::S64, vr(d)),
            Op::ShlI(d, n) => $a.shift_ri(Shift::Shl, Size::S64, vr(d), n),
            Op::ShrI(d, n) => $a.shift_ri(Shift::Shr, Size::S64, vr(d), n),
            Op::SarI(d, n) => $a.shift_ri(Shift::Sar, Size::S64, vr(d), n),
            Op::ShlV(d) => {
                assert_ne!(d, 6, "shift destination must not be the count register");
                $a.shift_cl(Shift::Shl, Size::S64, vr(d));
            }
            Op::ShlX(d, c) => $a.shiftx_rrr(0x66, vr(d), vr(d), vr(c)),
            Op::ShrX(d, c) => $a.shiftx_rrr(0xF2, vr(d), vr(d), vr(c)),
            Op::ShrV(d) => {
                assert_ne!(d, 6, "shift destination must not be the count register");
                $a.shift_cl(Shift::Shr, Size::S64, vr(d));
            }
            Op::SDivRem { q, r, a: x, b } => {
                assert!(
                    [q, r, x, b].iter().all(|&v| v < 7 || v >= 9),
                    "SDivRem operands must be V0..V6"
                );
                $a.mov_rr(Size::S64, RAX, vr(x));
                $a.cqo();
                $a.idiv(Size::S64, vr(b));
                $a.mov_rr(Size::S64, vr(q), RAX);
                $a.mov_rr(Size::S64, vr(r), RDX);
            }
            Op::MulHiU { dst, a: x, k } => {
                assert!(
                    [dst, x].iter().all(|&v| v < 7 || v >= 8),
                    "MulHiU operands must be V0..V6 or V8"
                );
                $a.mov_ri(RAX, k as i64);
                $a.mul1(Size::S64, vr(x));
                if dst != 8 {
                    $a.mov_rr(Size::S64, vr(dst), RDX);
                }
            }
            Op::MulHiUR { dst, a: x, b } => {
                assert!(b != 7, "MulHiUR multiplicand b must not be V7 (rax)");
                if x != 7 {
                    $a.mov_rr(Size::S64, RAX, vr(x));
                }
                $a.mul1(Size::S64, vr(b));
                if dst != 8 {
                    $a.mov_rr(Size::S64, vr(dst), RDX);
                }
            }
            Op::FAdd(d, s) => fop($a, SseOp::Add, d, s),
            Op::FSub(d, s) => fop($a, SseOp::Sub, d, s),
            Op::FMul(d, s) => fop($a, SseOp::Mul, d, s),
            Op::FDiv(d, s) => fop($a, SseOp::Div, d, s),
            Op::I2F(d) => {
                $a.cvtsi2sd_rr(Size::S64, XMM0, vr(d));
                $a.movq_rx(vr(d), XMM0);
            }
            Op::FBr { cc, a: x, b, to } => {
                $a.movq_xr(XMM0, vr(x));
                $a.movq_xr(XMM1, vr(b));
                fbr($a, cc, XMM0, XMM1, $lab(to));
            }
            Op::UDiv { dst, a: x, b } => {
                assert!(
                    [dst, x, b].iter().all(|&v| v < 7 || v >= 9),
                    "UDiv operands must be V0..V6"
                );
                $a.mov_rr(Size::S64, RAX, vr(x));
                $a.alu_rr(Alu::Xor, Size::S32, RDX, RDX);
                $a.div(Size::S64, vr(b));
                $a.mov_rr(Size::S64, vr(dst), RAX);
            }
            Op::Br { cc, a: x, b, to } => {
                match b {
                    Src::V(v) => $a.alu_rr(Alu::Cmp, Size::S64, vr(x), vr(v)),
                    // (section 132F: `test r, r` sets the flags of `cmp r, 0` (CF = OF = 0, ZF / SF / PF of r) in three bytes instead of four)
                    Src::Imm(0) if crate::cmp0_test() => $a.test_rr(Size::S64, vr(x), vr(x)),
                    Src::Imm(i) => $a.alu_ri(Alu::Cmp, Size::S64, vr(x), i),
                }
                $a.jcc_label(cond(cc), $lab(to));
            }
            Op::SubJl { d, imm, to } => {
                $a.alu_ri(Alu::Sub, Size::S64, vr(d), imm);
                $a.jcc_label(cond(Cc::Lt), $lab(to));
            }
            Op::SubJae { d, imm, to } => {
                $a.alu_ri(Alu::Sub, Size::S64, vr(d), imm);
                $a.jcc_label(cond(Cc::Uge), $lab(to));
            }
            Op::Jmp(l) => $a.jmp_label($lab(l)),
            Op::Push(v) => $a.push(vr(v)),
            Op::Pop(v) => $a.pop(vr(v)),
            Op::AddSp(imm) => $a.alu_ri(Alu::Add, Size::S64, RSP, imm),
            Op::NCall(l) => $a.call_label($lab(l)),
            Op::NRet => $a.ret(),
            Op::CountSub { n, exit } => {
                $a.alu_mi(Alu::Sub, Size::S32, Mem::base(R15), n as i32);
                $a.jcc_label(Cond::S, $lab(exit));
            }
            Op::Ret(c) => {
                $a.mov_ri(RAX, i64::from(c));
                epilogue($a);
            }
            Op::LdF { dst, m } => $a.movsd_rm(xr(dst), mem(&m)),
            Op::StF { m, src } => $a.movsd_mr(mem(&m), xr(src)),
            Op::MovF(d, s) => $a.movaps_rr(xr(d), xr(s)),
            Op::FBin { op, dst, src } => $a.sse_rr(sse_op(op), xr(dst), xr(src)),
            Op::FBinM { op, dst, m } => $a.sse_rm(sse_op(op), xr(dst), mem(&m)),
            Op::FBin3 { op, dst, a, b } => $a.vex_sd_rrr(sse_op(op), xr(dst), xr(a), xr(b)),
            Op::FBin3M { op, dst, a, m } => $a.vex_sd_rrm(sse_op(op), xr(dst), xr(a), mem(&m)),
            Op::VZeroUpper => $a.vzeroupper(),
            Op::VFBinPd { op, dst, a, b } => $a.vex_pd256_rrr(sse_op(op), xr(dst), xr(a), xr(b)),
            Op::VFSqrtPd { dst, src } => $a.vsqrtpd256_rr(xr(dst), xr(src)),
            Op::VLdPdI { dst, m } => $a.vmovupd256_rm(xr(dst), memi(&m)),
            Op::VStPdI { m, src } => $a.vmovupd256_mr(memi(&m), xr(src)),
            Op::VPAddQ { dst, a, b } => $a.vpaddq256_rrr(xr(dst), xr(a), xr(b)),
            Op::VPAddQM { dst, a, m } => $a.vpaddq256_rrm(xr(dst), xr(a), memi(&m)),
            Op::VPAddQ128 { dst, a, b } => $a.vpaddq128_rrr(xr(dst), xr(a), xr(b)),
            Op::VPCmpGtQ { dst, a, b } => $a.vpcmpgtq256_rrr(xr(dst), xr(a), xr(b)),
            Op::VMovMskPd { dst, src } => $a.vmovmskpd256_rr(vr(dst), xr(src)),
            Op::VCmpPd { dst, a, b, imm } => $a.vcmppd256_rrri(xr(dst), xr(a), xr(b), imm),
            Op::VBroadcastSd { dst, src } => $a.vbroadcastsd256_rr(xr(dst), xr(src)),
            Op::VBroadcastSdM { dst, m } => $a.vbroadcastsd256_rm(xr(dst), mem(&m)),
            Op::VPermQ { dst, src, imm } => $a.vpermq256_rri(xr(dst), xr(src), imm),
            Op::VCvtSi2Sd { dst, src, g } => $a.vcvtsi2sd64_rrr(xr(dst), xr(src), vr(g)),
            Op::VUnpckLPd { dst, a, b } => $a.vunpcklpd128_rrr(xr(dst), xr(a), xr(b)),
            Op::VUnpckHPd { dst, a, b } => $a.vunpckhpd128_rrr(xr(dst), xr(a), xr(b)),
            Op::VInsertF128 { dst, a, b, imm } => {
                $a.vinsertf128_rrri(xr(dst), xr(a), xr(b), imm);
            }
            Op::VExtractF128 { dst, src, imm } => $a.vextractf128_rri(xr(dst), xr(src), imm),
            Op::VXorPd { dst, a, b } => $a.vxorpd256_rrr(xr(dst), xr(a), xr(b)),
            Op::VAndPd { dst, a, b } => $a.vandpd256_rrr(xr(dst), xr(a), xr(b)),
            Op::FZero(d) => $a.xorps_rr(xr(d), xr(d)),
            Op::FSqrt(d, s) => $a.sse_rr(SseOp::Sqrt, xr(d), xr(s)),
            Op::FFloor(d, s) => $a.roundsd_rr(xr(d), xr(s), 9),
            Op::FNeg(x) => {
                let sc = xr(scratch(x));
                $a.mov_ri64(RAX, 0x8000_0000_0000_0000);
                $a.movq_xr(sc, RAX);
                $a.logic_rr(SseLogic::Xor, xr(x), sc);
            }
            Op::FAbs(x) => {
                let sc = xr(scratch(x));
                $a.mov_ri64(RAX, 0x7FFF_FFFF_FFFF_FFFF);
                $a.movq_xr(sc, RAX);
                $a.logic_rr(SseLogic::And, xr(x), sc);
            }
            Op::GtoF(x, v) => $a.movq_xr(xr(x), vr(v)),
            Op::FtoG(v, x) => $a.movq_rx(vr(v), xr(x)),
            Op::I2Fx(x, v) => {
                $a.xorps_rr(xr(x), xr(x));
                $a.cvtsi2sd_rr(Size::S64, xr(x), vr(v));
            }
            Op::F2IFloor { dst, src, to } => {
                $a.cvttsd2si(Size::S64, vr(dst), xr(src));
                $a.alu_ri(Alu::Cmp, Size::S64, vr(dst), 1);
                $a.jcc_label(Cond::O, $lab(to));
            }
            Op::F2IExact { dst, src, to } => {
                // cvttsd2si gives 0x8000.. for NaN / out of range; converting back and comparing exactly (the
                // unordered case is the parity flag) accepts exactly the integral values in [-2^63, 2^63)
                let sc = xr(scratch(src));
                $a.cvttsd2si(Size::S64, vr(dst), xr(src));
                $a.xorps_rr(sc, sc);
                $a.cvtsi2sd_rr(Size::S64, sc, vr(dst));
                $a.ucomisd_rr(sc, xr(src));
                $a.jcc_label(Cond::P, $lab(to));
                $a.jcc_label(Cond::Ne, $lab(to));
            }
            Op::FBrX { cc, a: x, b, to } => fbr($a, cc, xr(x), xr(b), $lab(to)),
            Op::FBrNotX { cc, a: x, b, to } => fbr_not($a, cc, xr(x), xr(b), $lab(to)),
            Op::FNanX { a: x, to } => {
                $a.ucomisd_rr(xr(x), xr(x));
                $a.jcc_label(Cond::P, $lab(to));
            }
            Op::BrM { cc, w, m, imm, to } => {
                cmp_mem_imm($a, w, mem(&m), imm);
                $a.jcc_label(cond(cc), $lab(to));
            }
            Op::BrM16 { cc, m, imm, to } => {
                debug_assert!(matches!(cc, Cc::Eq | Cc::Ne));
                $a.cmp_m16_i(mem(&m), imm);
                $a.jcc_label(cond(cc), $lab(to));
            }
            Op::TstM { cc, m, imm, to } => {
                debug_assert!(matches!(cc, Cc::Eq | Cc::Ne));
                $a.test_m8_i(mem(&m), imm);
                $a.jcc_label(cond(cc), $lab(to));
            }
            Op::BrMR { cc, m, src, to } => {
                $a.alu_mr(Alu::Cmp, Size::S64, mem(&m), vr(src));
                $a.jcc_label(cond(cc), $lab(to));
            }
            Op::AddM { w, m, imm } => {
                debug_assert!(matches!(w, W::B4 | W::B8));
                $a.alu_mi(
                    Alu::Add,
                    if w == W::B4 { Size::S32 } else { Size::S64 },
                    mem(&m),
                    imm,
                )
            }
            Op::BrMi { cc, w, m, imm, to } => {
                cmp_mem_imm($a, w, memi(&m), imm);
                $a.jcc_label(cond(cc), $lab(to));
            }
            Op::LdI { dst, w, m } => match w {
                W::B1 => $a.movzx_rm8(vr(dst), memi(&m)),
                W::B4 => $a.mov_rm(Size::S32, vr(dst), memi(&m)),
                W::B8 => $a.mov_rm(Size::S64, vr(dst), memi(&m)),
            },
            Op::StI { w, m, src } => match (w, src) {
                (W::B1, Src::V(v)) => $a.mov_m8_r(memi(&m), vr(v)),
                (W::B4, Src::V(v)) => $a.mov_mr(Size::S32, memi(&m), vr(v)),
                (W::B8, Src::V(v)) => $a.mov_mr(Size::S64, memi(&m), vr(v)),
                (W::B1, Src::Imm(i)) => $a.mov_m8_i(memi(&m), i as i8),
                (W::B4, Src::Imm(i)) => $a.mov_mi(Size::S32, memi(&m), i),
                (W::B8, Src::Imm(i)) => $a.mov_mi(Size::S64, memi(&m), i),
            },
            Op::LdFi { dst, m } => $a.movsd_rm(xr(dst), memi(&m)),
            Op::StFi { m, src } => $a.movsd_mr(memi(&m), xr(src)),
            Op::Shl(d, n) => $a.shift_ri(Shift::Shl, Size::S64, vr(d), n),
            Op::SetFrame(v) => $a.mov_rr(Size::S64, RBX, vr(v)),
            Op::AddFrame(i) => $a.alu_ri(Alu::Add, Size::S64, RBX, i),
            Op::SetCi(v) => $a.mov_rr(Size::S64, R13, vr(v)),
            Op::SetK(v) => $a.mov_rr(Size::S64, R14, vr(v)),
            Op::ReloadK => $a.mov_rm(Size::S64, R14, Mem::base_disp(R13, callinfo::KCACHE as i32)),
            Op::JmpR(v) => $a.jmp_r(vr(v)),
            Op::ReloadFrame { stack_off } => {
                $a.mov_rm(Size::S64, RAX, Mem::base_disp(R12, stack_off));
                $a.mov_rm(Size::S64, RDX, Mem::base_disp(R13, callinfo::FUNC as i32));
                $a.shift_ri(Shift::Shl, Size::S64, RDX, 4);
                $a.alu_rr(Alu::Add, Size::S64, RAX, RDX);
                $a.lea(Size::S64, RBX, Mem::base_disp(RAX, 16));
            }
            Op::CallH { f, a: x, b } => {
                $a.mov_rr(Size::S64, RDI, R12);
                $a.mov_rr(Size::S64, RSI, R13);
                $a.mov_ri(RDX, i64::from(x));
                $a.mov_ri(RCX, i64::from(b));
                $a.mov_ri64(RAX, f);
                $a.call_r(RAX);
                $a.mov_rr(Size::S32, RSI, RAX); // V0 = eax (zero-extended)
            }
            Op::CallD { f } => {
                $a.mov_rr(Size::S64, R8, R12);
                $a.mov_ri64(RAX, f);
                $a.call_r(RAX);
            }
            Op::CallF { f, .. } => {
                $a.mov_ri64(RAX, f);
                $a.call_r(RAX);
            }
            Op::CallCo => {
                $a.mov_rr(Size::S64, RDX, R9);
                $a.mov_rr(Size::S64, RCX, R15);
                $a.call_r(R10);
                $a.mov_rr(Size::S32, RSI, RAX);
            }
            Op::CallCnt(off) => {
                $a.call_m(Mem::base_disp(R15, off));
            }
        }
    };
}

/// Section 76.10: the helper trampoline of helper `f` (`mov rdi, r12; mov rsi, r13; movabs rax, f; jmp rax`).
pub(crate) fn tramp_body(a: &mut Assembler, f: u64) {
    a.mov_rr(Size::S64, RDI, R12);
    a.mov_rr(Size::S64, RSI, R13);
    // MUTANT `htramp_swap_args` (rn-jit `tr_mutants`): the trampoline passes `ci` and the thread exchanged
    if crate::tr_mut_htramp_swap() {
        a.mov_rr(Size::S64, RDI, R13);
        a.mov_rr(Size::S64, RSI, R12);
    }
    a.mov_ri64(RAX, f);
    a.jmp_r(RAX);
}

/// Section 76.10: a helper call through its trampoline `l` (`CallH` with the trampolines on).
pub(crate) fn callh_tramp(a: &mut Assembler, x: u32, b: u32, l: Label) {
    a.mov_ri(RDX, i64::from(x));
    a.mov_ri(RCX, i64::from(b));
    a.call_label(l);
    a.mov_rr(Size::S32, RSI, RAX); // V0 = eax (zero-extended)
}

/// Machine code of a program.
pub struct Emitted {
    /// The bytes (position independent except for nothing: all branches are relative).
    pub code: Vec<u8>,
    /// Offset of every label (`None` if the label was never bound).
    pub label_off: Vec<Option<usize>>,
    /// S1 (`lazystub`): with [`emit_ex`], the plain references (`jmp` / `jcc rel32`) to the labels it asked for: `(label, offset of the rel32 field,
    /// offset of the end of the instruction)`; empty otherwise.
    pub refs: Vec<(L, usize, usize)>,
}

/// Assemble `prog`.
pub fn emit(prog: &Program) -> Result<Emitted, AsmError> {
    emit_ex(prog, &[])
}

/// Section 193BB: the tier-1 encoding of `prog` (what `with_tier1(htramp, || emit(prog))` returns, byte for byte): through the direct forward
/// encoder ([`crate::benc::emit_program`]: the frequent micro-ops are written straight into the buffer) when the program is plain, else through
/// [`emit_ex`]. The re-derivations that check placed code keep using `emit`: they are the oracle of this one.
pub fn emit_t1(prog: &Program, htramp: bool) -> Result<Emitted, AsmError> {
    // (helper trampolines and the relaxation of branches are context of `emit_ex`: not the direct encoder's)
    if crate::enc_bits() & 2 == 0 {
        if let Some(em) = crate::benc::emit_program(prog, htramp) {
            return Ok(em);
        }
    }
    with_tier1(htramp, || emit(prog))
}

/// Assemble `prog`; [`Emitted::refs`] lists the references to the labels `l` with `refs[l]` (S1: the branches to a deferred exit stub are patched to
/// the stub once it exists; a deferred stub's jumps to absolute addresses are retargeted once it is placed).
pub fn emit_ex(prog: &Program, refs: &[bool]) -> Result<Emitted, AsmError> {
    // Section 49 (`ENC`): buffers sized from the program (about 4-5 bytes per op; the label count is known)
    // Section 112 (`ENC2`): the labels of the program are the assembler's first labels: no label vector, and the label offsets are the
    // assembler's own table (section 137K: the old paths are deleted)
    let mut asm = Assembler::with_labels(prog.ops.len() * 6 + 64, prog.nlabels as usize);
    let first = asm.label_at(0);
    if refs.is_empty() && RELAX.with(std::cell::Cell::get) {
        asm.track_binds(prog.nlabels as usize + 8);
    }
    // (MUTANT `enc2_label_shift`: a reference names the next label)
    let shift = u32::from(crate::tr_mut_enc2_label_shift());
    let nl = prog.nlabels;
    let lab = |l: L| {
        // (a label the program never allocated is reported by `finish`, as an out-of-range index was a panic)
        assert!(l < nl, "label {l} of {nl}");
        Label::renumber(first, (l + shift).min(nl - 1))
    };
    let htramp = HTRAMP.with(std::cell::Cell::get);
    let mut tramps: Vec<(u64, Label)> = Vec::new();
    let mut skip_pad = false;
    let mut skip_sel = 0u8;
    let a = &mut asm;
    for (oi, op) in prog.ops.iter().enumerate() {
        op_match!(a, lab, *op, {
            Op::Bind(l) => a.bind(lab(l)),
            // an `Align` directly followed by a `Pad` is one region (the head padding of a trace loop): a `jmp` skips it
            // Section 107: the selector takes over the head padding that follows it
            Op::Sel(l) => match (prog.ops.get(oi + 1), prog.ops.get(oi + 2)) {
                (Some(&Op::Align(n)), Some(&Op::Pad(m))) => {
                    a.align_pad_jmp(usize::from(n), usize::from(m), lab(l));
                    skip_sel = 2;
                }
                _ => return Err(AsmError::OutOfRange), // (a selector always precedes the head padding: `add_head_variants`)
            },
            Op::Align(_) | Op::Pad(_) if skip_sel > 0 => skip_sel -= 1,
            Op::Align(n) => {
                if let Some(Op::Pad(m)) = prog.ops.get(oi + 1) {
                    a.align_pad_skip(usize::from(n), usize::from(*m));
                    skip_pad = true;
                } else {
                    a.align(usize::from(n));
                }
            }
            Op::Pad(n) => {
                if skip_pad {
                    skip_pad = false;
                } else {
                    a.pad(usize::from(n));
                }
            }
            Op::CallH { f, a: x, b } if htramp => {
                let l = match tramps.iter().find(|t| t.0 == f) {
                    Some(t) => t.1,
                    None => {
                        let l = a.new_label();
                        tramps.push((f, l));
                        l
                    }
                };
                callh_tramp(a, x, b, l);
            }
            Op::Blob { from, to } => {
                let Some(bl) = prog.blob.as_deref() else {
                    return Err(AsmError::OutOfRange);
                };
                bl.splice_into(a, from, to, &lab);
            }
        });
    }
    for (f, l) in tramps {
        a.bind(l);
        tramp_body(a, f);
    }
    if refs.is_empty() && RELAX.with(std::cell::Cell::get) {
        #[cfg(feature = "trace")]
        let pt = crate::tr::phase::p0();
        asm.relax_branches();
        #[cfg(feature = "trace")]
        crate::tr::phase::p1(53, pt);
    }
    // (the labels were created first, in order: an assembler label's index is the program's label)
    let refs = if refs.is_empty() {
        Vec::new()
    } else {
        asm.label_refs(refs)
    };
    let (code, mut label_off) = asm.finish_labels()?;
    // (the helper trampolines' labels follow the program's)
    label_off.truncate(prog.nlabels as usize);
    Ok(Emitted {
        code,
        label_off,
        refs,
    })
}

/// Section 113D (`be2`): the encoding of one micro-op outside a program (the direct body encoder, `benc::BodyEnc`): not `Bind`, the head
/// padding of a loop or a blob.
#[inline(always)]
pub(crate) fn emit_plain(a: &mut Assembler, op: Op, lab: &impl Fn(L) -> Label) {
    op_match!(a, lab, op, {
        // (a `Pad` alone is so many bytes of `nop`; behind an `Align` it is part of the head padding: `emit_ex`)
        Op::Pad(n) => a.pad(usize::from(n)),
        Op::Bind(_) | Op::Sel(_) | Op::Align(_) | Op::Blob { .. } => {
            unreachable!("context op in emit_plain")
        }
    })
}

/// `ucomisd` + jump with the NaN rules of [`Op::FBr`] (never by negating a condition code).
fn fbr(a: &mut Assembler, cc: Cc, x: Xmm, y: Xmm, t: Label) {
    match cc {
        // ucomisd sets CF/ZF/PF = 111 when unordered: `ja`/`jae` after the right operand order are false
        Cc::Lt => {
            a.ucomisd_rr(y, x);
            a.jcc_label(Cond::A, t);
        }
        Cc::Le => {
            a.ucomisd_rr(y, x);
            a.jcc_label(Cond::Ae, t);
        }
        Cc::Gt => {
            a.ucomisd_rr(x, y);
            a.jcc_label(Cond::A, t);
        }
        Cc::Ge => {
            a.ucomisd_rr(x, y);
            a.jcc_label(Cond::Ae, t);
        }
        Cc::Eq => {
            let skip = a.new_label();
            a.ucomisd_rr(x, y);
            a.jcc_label(Cond::P, skip);
            a.jcc_label(Cond::E, t);
            a.bind(skip);
        }
        Cc::Ne => {
            a.ucomisd_rr(x, y);
            a.jcc_label(Cond::P, t);
            a.jcc_label(Cond::Ne, t);
        }
        Cc::Ult | Cc::Uge => unreachable!("unsigned condition on a float compare"),
    }
}

/// Single-branch `!(x <cc> y)` (taken on NaN too) for ordered inequalities (`Lt`, `Le`, `Gt`, `Ge`).
fn fbr_not(a: &mut Assembler, cc: Cc, x: Xmm, y: Xmm, t: Label) {
    match cc {
        // ucomisd sets CF/ZF/PF = 111 on NaN: `jbe` (CF|ZF) is `!(>)` and `jb` (CF) is `!(>=)`, both true on NaN.
        Cc::Lt => {
            a.ucomisd_rr(y, x);
            a.jcc_label(Cond::Be, t);
        }
        Cc::Le => {
            a.ucomisd_rr(y, x);
            a.jcc_label(Cond::B, t);
        }
        Cc::Gt => {
            a.ucomisd_rr(x, y);
            a.jcc_label(Cond::Be, t);
        }
        Cc::Ge => {
            a.ucomisd_rr(x, y);
            a.jcc_label(Cond::B, t);
        }
        _ => unreachable!("FBrNotX expects Lt/Le/Gt/Ge"),
    }
}

fn cmp_mem_imm(a: &mut Assembler, w: W, m: Mem, imm: i32) {
    match w {
        W::B1 => a.cmp_m8_i(m, imm as u8),
        W::B4 => a.alu_mi(Alu::Cmp, Size::S32, m, imm),
        W::B8 => a.alu_mi(Alu::Cmp, Size::S64, m, imm),
    }
}

fn fop(a: &mut Assembler, op: SseOp, d: u8, s: u8) {
    a.movq_xr(XMM0, vr(d));
    a.movq_xr(XMM1, vr(s));
    a.sse_rr(op, XMM0, XMM1);
    a.movq_rx(vr(d), XMM0);
}

fn alu(a: &mut Assembler, op: Alu, d: u8, s: Src) {
    match s {
        Src::V(v) => a.alu_rr(op, Size::S64, vr(d), vr(v)),
        Src::Imm(i) => a.alu_ri(op, Size::S64, vr(d), i),
    }
}

/// Pops what the thunk pushed and returns (`eax` holds the exit code).
fn epilogue(a: &mut Assembler) {
    a.mov_rr(Size::S64, RDX, R13); // second return value: the frame compiled code leaves in
    a.alu_ri(Alu::Add, Size::S64, RSP, THUNK_PAD);
    for r in [R15, R14, R13, R12, RBX, RBP] {
        a.pop(r);
    }
    a.ret();
}

/// What the thunk returns in `rax:rdx`: the exit code and the `CallInfo` that was current (`r13`) when compiled
/// code left, so the interpreter can tell "same frame" from "flat call / return changed it" even when the
/// thread's `ci` was reset behind the frame's back (closing a coroutine from its own `__close`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ThunkRet {
    /// The exit code.
    pub code: u64,
    /// The running `CallInfo` at exit.
    pub ci: usize,
}

/// [`Thunk`] as `rt` calls it (the same machine code; tests that only read `eax` use [`Thunk`]).
pub type ThunkEx = unsafe extern "C" fn(*mut u8, *mut u8, *mut u8, *mut i32, *const u8) -> ThunkRet;

/// Signature of the thunk: `(thread, ci, frame_base, cnt, target) -> exit code` (in `eax`).
pub type Thunk = unsafe extern "C" fn(*mut u8, *mut u8, *mut u8, *mut i32, *const u8) -> u32;

/// The `jit_enter` thunk: saves the callee-saved registers, loads the pinned registers
/// (`r12 = thread`, `r13 = ci`, `rbx = frame base`, `r15 = budget word`, `r14 = ci.kcache`) and jumps to
/// the target address; compiled code returns through `epilogue`.
pub fn thunk_code() -> Vec<u8> {
    let mut a = Assembler::new();
    // standard frame-pointer prologue first, so `rbp` chains through the thunk for unwinders
    a.push(RBP);
    a.mov_rr(Size::S64, RBP, RSP);
    for r in [RBX, R12, R13, R14, R15] {
        a.push(r);
    }
    a.alu_ri(Alu::Sub, Size::S64, RSP, THUNK_PAD);
    a.mov_rr(Size::S64, R12, RDI);
    a.mov_rr(Size::S64, R13, RSI);
    a.mov_rr(Size::S64, RBX, RDX);
    a.mov_rr(Size::S64, R15, RCX);
    a.mov_rm(Size::S64, R14, Mem::base_disp(R13, callinfo::KCACHE as i32));
    a.jmp_r(R8);
    a.finish().expect("thunk assembles")
}

/// Naked leaf Tier-1 table-lookup cold stubs (`ic_miss`, `chain`, `str_self`, `newkey`, `set_nil`)
/// plus the trace JIT `tbar_back` backward write-barrier leaf stub, packed into one small buffer.
/// All six preserve `RBX` and `R12..R15` (`tbar_back` preserves every GPR) and never touch the stack
/// beyond the caller's `call`/`ret` (plus 3 saved GPRs in `tbar_back`).
/// Returns `(bytes, [ic_miss_off, chain_off, str_self_off, newkey_off, set_nil_off, tbar_back_off])`.
pub fn t1_stubs_code(
    idx_name: u64,
    idx_hash: u32,
    str_mt: u64,
    grayagain: u64,
) -> (Vec<u8>, [usize; 6]) {
    use rn_core::gc::{AGEBITS, BLACKBIT, G_OLD0, G_TOUCHED1, G_TOUCHED2, WHITEBITS};
    use rn_core::jit_layout::{node, table};
    use rn_core::meta::{Tm, MASKFLAGS};
    use rn_core::value::{ctb, BIT_ISCOLLECTABLE, LUA_VSHRSTR, LUA_VTABLE};
    const TAG_SHRSTR: u8 = ctb(LUA_VSHRSTR);
    const TAG_TABLE: u8 = ctb(LUA_VTABLE);
    debug_assert_eq!(node::SIZE, 24);

    // Probe `table_reg` for short-string key `key_reg` with hash `hash_reg` (or `hash_imm` when `None`).
    // Clobbers `RCX`, `R8`, `RAX`, `R11`. Preserves `table_reg`, `key_reg`, `hash_reg`, `RDI`, `R9`, `RDX`.
    // Hit -> `found` (`R8 = *const Node`, `R11 = node_base`, `RCX = lsizenode`). Miss -> `miss`.
    let emit_probe = |a: &mut Assembler,
                      table_reg: Gpr,
                      key_reg: Gpr,
                      hash_reg: Option<Gpr>,
                      hash_imm: u32,
                      found: Label,
                      miss: Label| {
        let lp = a.new_label();
        let nx = a.new_label();
        a.movzx_rm8(RCX, Mem::base_disp(table_reg, table::LSIZENODE as i32));
        a.mov_ri(R8, 1);
        a.shift_cl(Shift::Shl, Size::S64, R8);
        a.dec(Size::S64, R8);
        match hash_reg {
            Some(hr) => a.alu_rr(Alu::And, Size::S64, R8, hr),
            None => a.alu_ri(Alu::And, Size::S32, R8, hash_imm as i32),
        }
        a.lea(Size::S64, R8, Mem::sib(R8, R8, 2, 0));
        a.mov_rm(
            Size::S64,
            R11,
            Mem::base_disp(table_reg, table::NODE as i32),
        );
        a.lea(Size::S64, R8, Mem::sib(R11, R8, 8, 0));
        a.bind(lp);
        a.cmp_m8_i(Mem::base_disp(R8, node::KEY_TT as i32), TAG_SHRSTR);
        a.jcc_label(Cond::Ne, nx);
        a.alu_mr(
            Alu::Cmp,
            Size::S64,
            Mem::base_disp(R8, node::KEY as i32),
            key_reg,
        );
        a.jcc_label(Cond::E, found);
        a.bind(nx);
        a.movsxd_rm32(RAX, Mem::base_disp(R8, node::NEXT as i32));
        a.test_rr(Size::S64, RAX, RAX);
        a.jcc_label(Cond::E, miss);
        a.lea(Size::S64, RAX, Mem::sib(RAX, RAX, 2, 0));
        a.lea(Size::S64, R8, Mem::sib(R8, RAX, 8, 0));
        a.jmp_label(lp);
    };

    let mut a = Assembler::new();

    // 0: `ic_miss`: in `RSI=table, RDI=key, R9=hash, RDX=cell`.
    // Out: `R8=node` (with `cell[0]=node-node_base, cell[1]=lsizenode`) or `R8=0`. Preserves `RSI, RDI, R9, RDX`.
    let ic_miss_off = a.offset();
    {
        let hit = a.new_label();
        let miss = a.new_label();
        emit_probe(&mut a, RSI, RDI, Some(R9), 0, hit, miss);
        a.bind(hit);
        a.mov_rr(Size::S64, RAX, R8);
        a.alu_rr(Alu::Sub, Size::S64, RAX, R11);
        a.mov_mr(Size::S64, Mem::base(RDX), RAX);
        a.mov_mr(Size::S64, Mem::base_disp(RDX, 8), RCX);
        a.ret();
        a.bind(miss);
        a.alu_rr(Alu::Xor, Size::S32, R8, R8);
        a.ret();
    }

    // 1: `chain`: in `RSI=table, RDI=key, R9=hash, RDX=levels (>= 1)`.
    // Out: `R8=0` (final nil), `R8=1` (slow fallback), else `R8=node, R10=val_tt`.
    a.align(16);
    let chain_off = a.offset();
    {
        let lvl_lp = a.new_label();
        let got_idx = a.new_label();
        let got_val = a.new_label();
        let next_lvl = a.new_label();
        let ret_nil = a.new_label();
        let ret_slow = a.new_label();
        a.mov_ri64(R10, idx_name);
        a.bind(lvl_lp);
        a.mov_rm(Size::S64, RAX, Mem::base_disp(RSI, table::METATABLE as i32));
        a.test_rr(Size::S64, RAX, RAX);
        a.jcc_label(Cond::E, ret_nil);
        a.mov_rr(Size::S64, RSI, RAX);
        emit_probe(&mut a, RSI, R10, None, idx_hash, got_idx, ret_slow);
        a.bind(got_idx);
        a.cmp_m8_i(Mem::base_disp(R8, node::VAL_TT as i32), TAG_TABLE);
        a.jcc_label(Cond::Ne, ret_slow);
        a.mov_rm(Size::S64, RSI, Mem::base_disp(R8, node::VAL as i32));
        emit_probe(&mut a, RSI, RDI, Some(R9), 0, got_val, next_lvl);
        a.bind(got_val);
        a.movzx_rm8(R10, Mem::base_disp(R8, node::VAL_TT as i32));
        a.test_m8_i(Mem::base_disp(R8, node::VAL_TT as i32), 0x0F);
        a.jcc_label(Cond::E, next_lvl);
        a.ret();
        a.bind(next_lvl);
        a.dec(Size::S64, RDX);
        a.jcc_label(Cond::Ne, lvl_lp);
        a.mov_rm(Size::S64, RAX, Mem::base_disp(RSI, table::METATABLE as i32));
        a.test_rr(Size::S64, RAX, RAX);
        a.jcc_label(Cond::Ne, ret_slow);
        a.bind(ret_nil);
        a.alu_rr(Alu::Xor, Size::S32, R8, R8);
        a.ret();
        a.bind(ret_slow);
        a.mov_ri(R8, 1);
        a.ret();
    }

    // 2: `str_self`: in `RDI=key, R9=hash`.
    // Out: `R8=0` (miss -> slow) or `R8=node, R10=val_tt`.
    a.align(16);
    let str_self_off = a.offset();
    {
        let got_idx = a.new_label();
        let got_val = a.new_label();
        let ret_zero = a.new_label();
        a.mov_ri64(RSI, str_mt);
        a.mov_rm(Size::S64, RSI, Mem::base(RSI));
        a.test_rr(Size::S64, RSI, RSI);
        a.jcc_label(Cond::E, ret_zero);
        a.mov_ri64(R10, idx_name);
        emit_probe(&mut a, RSI, R10, None, idx_hash, got_idx, ret_zero);
        a.bind(got_idx);
        a.cmp_m8_i(Mem::base_disp(R8, node::VAL_TT as i32), TAG_TABLE);
        a.jcc_label(Cond::Ne, ret_zero);
        a.mov_rm(Size::S64, RSI, Mem::base_disp(R8, node::VAL as i32));
        emit_probe(&mut a, RSI, RDI, Some(R9), 0, got_val, ret_zero);
        a.bind(got_val);
        a.movzx_rm8(R10, Mem::base_disp(R8, node::VAL_TT as i32));
        a.test_m8_i(Mem::base_disp(R8, node::VAL_TT as i32), 0x0F);
        a.jcc_label(Cond::E, ret_zero);
        a.ret();
        a.bind(ret_zero);
        a.alu_rr(Alu::Xor, Size::S32, R8, R8);
        a.ret();
    }

    // 3: `newkey`: in `RSI=table, RDI=key, R9=hash, R10=val_tt, R11=val_pay`.
    // Out: `R8=1` (inserted) or `R8=0` (exit to helper, table untouched). Preserves `RSI, RDI, R9, R10, R11`.
    a.align(16);
    let newkey_off = a.offset();
    {
        let mt_ok = a.new_label();
        let skip_layout = a.new_label();
        let ret_zero = a.new_label();
        a.test_m8_i(Mem::base_disp(RSI, table::FLAGS as i32), table::BITDUMMY);
        a.jcc_label(Cond::Ne, ret_zero);
        a.test_m8_i(Mem::base_disp(RSI, table::MARKED as i32), BLACKBIT);
        a.jcc_label(Cond::Ne, ret_zero);
        a.test_ri(Size::S32, R10, 0x0F);
        a.jcc_label(Cond::E, ret_zero);
        a.mov_rm(Size::S64, RAX, Mem::base_disp(RSI, table::METATABLE as i32));
        a.test_rr(Size::S64, RAX, RAX);
        a.jcc_label(Cond::E, mt_ok);
        a.test_m8_i(
            Mem::base_disp(RAX, table::FLAGS as i32),
            1 << (Tm::NewIndex as u8),
        );
        a.jcc_label(Cond::E, ret_zero);
        a.bind(mt_ok);
        // mainpos = node_base + (hash & ((1 << lsizenode) - 1)) * 24
        a.movzx_rm8(RCX, Mem::base_disp(RSI, table::LSIZENODE as i32));
        a.mov_ri(R8, 1);
        a.shift_cl(Shift::Shl, Size::S64, R8);
        a.dec(Size::S64, R8);
        a.alu_rr(Alu::And, Size::S64, R8, R9);
        a.lea(Size::S64, R8, Mem::sib(R8, R8, 2, 0));
        a.mov_rm(Size::S64, RAX, Mem::base_disp(RSI, table::NODE as i32));
        a.lea(Size::S64, R8, Mem::sib(RAX, R8, 8, 0));
        a.test_m8_i(Mem::base_disp(R8, node::VAL_TT as i32), 0x0F);
        a.jcc_label(Cond::Ne, ret_zero);
        // commit
        a.mov_m8_i(Mem::base_disp(R8, node::KEY_TT as i32), TAG_SHRSTR as i8);
        a.mov_mr(Size::S64, Mem::base_disp(R8, node::KEY as i32), RDI);
        a.mov_m8_r(Mem::base_disp(R8, node::VAL_TT as i32), R10);
        a.mov_mr(Size::S64, Mem::base_disp(R8, node::VAL as i32), R11);
        a.movzx_rm8(RDX, Mem::base_disp(RSI, table::FLAGS as i32));
        a.alu_ri(Alu::And, Size::S32, RDX, i32::from(!MASKFLAGS));
        a.mov_m8_r(Mem::base_disp(RSI, table::FLAGS as i32), RDX);
        a.alu_ri(Alu::Cmp, Size::S32, RCX, 3);
        a.jcc_label(Cond::L, skip_layout);
        a.mov_mi(
            Size::S64,
            Mem::base_disp(RAX, -(node::LAYOUT_ID_BYTES as i32)),
            0,
        );
        a.bind(skip_layout);
        a.mov_ri(R8, 1);
        a.ret();
        a.bind(ret_zero);
        a.alu_rr(Alu::Xor, Size::S32, R8, R8);
        a.ret();
    }

    // 4: `set_nil`: in `RSI=table, R8=node, R10=val_tt, R11=val_pay`.
    // Out: `RAX=0` (exit to helper), `RAX=1` (nil->nil no-op, done), `RAX=2` (flags cleared, store).
    // Preserves `RSI, R8, R10, R11`.
    a.align(16);
    let set_nil_off = a.offset();
    {
        let mt_ok = a.new_label();
        let bar_ok = a.new_label();
        let ret_zero = a.new_label();
        let ret_one = a.new_label();
        a.mov_rm(Size::S64, RAX, Mem::base_disp(RSI, table::METATABLE as i32));
        a.test_rr(Size::S64, RAX, RAX);
        a.jcc_label(Cond::E, mt_ok);
        a.test_m8_i(
            Mem::base_disp(RAX, table::FLAGS as i32),
            1 << (Tm::NewIndex as u8),
        );
        a.jcc_label(Cond::E, ret_zero);
        a.bind(mt_ok);
        a.test_ri(Size::S32, R10, 0x0F);
        a.jcc_label(Cond::E, ret_one);
        a.test_m8_i(Mem::base_disp(RSI, table::MARKED as i32), BLACKBIT);
        a.jcc_label(Cond::E, bar_ok);
        a.test_ri(Size::S32, R10, i32::from(BIT_ISCOLLECTABLE));
        a.jcc_label(Cond::E, bar_ok);
        a.test_m8_i(Mem::base_disp(R11, table::MARKED as i32), WHITEBITS);
        a.jcc_label(Cond::Ne, ret_zero);
        a.bind(bar_ok);
        a.movzx_rm8(RCX, Mem::base_disp(RSI, table::FLAGS as i32));
        a.alu_ri(Alu::And, Size::S32, RCX, i32::from(!MASKFLAGS));
        a.mov_m8_r(Mem::base_disp(RSI, table::FLAGS as i32), RCX);
        a.mov_ri(RAX, 2);
        a.ret();
        a.bind(ret_one);
        a.mov_ri(RAX, 1);
        a.ret();
        a.bind(ret_zero);
        a.alu_rr(Alu::Xor, Size::S32, RAX, RAX);
        a.ret();
    }

    // 5: `tbar_back`: in `RSI=o` (`*mut Table`, guaranteed black). Preserves ALL registers.
    a.align(16);
    let tbar_back_off = a.offset();
    if grayagain != 0 {
        let linked = a.new_label();
        let store = a.new_label();
        a.push(RAX);
        a.push(RCX);
        a.push(RDX);
        a.movzx_rm8(RAX, Mem::base_disp(RSI, table::MARKED as i32));
        a.mov_rr(Size::S32, RCX, RAX);
        a.alu_ri(Alu::And, Size::S32, RCX, i32::from(AGEBITS));
        a.alu_ri(Alu::Cmp, Size::S32, RCX, i32::from(G_TOUCHED2));
        a.jcc_label(Cond::E, linked);
        a.mov_ri64(RDX, grayagain);
        a.mov_rm(Size::S64, RCX, Mem::base(RDX));
        a.mov_mr(Size::S64, Mem::base_disp(RSI, table::GCLIST as i32), RCX);
        a.mov_mr(Size::S64, Mem::base(RDX), RSI);
        a.mov_rr(Size::S32, RCX, RAX);
        a.alu_ri(Alu::And, Size::S32, RCX, i32::from(AGEBITS));
        a.bind(linked);
        a.alu_ri(Alu::And, Size::S32, RAX, 0xC7); // set2gray: clear BLACKBIT | WHITEBITS
        a.alu_ri(Alu::Cmp, Size::S32, RCX, i32::from(G_OLD0));
        a.jcc_label(Cond::B, store);
        a.alu_ri(Alu::And, Size::S32, RAX, 0xF8);
        a.alu_ri(Alu::Or, Size::S32, RAX, i32::from(G_TOUCHED1));
        a.bind(store);
        a.mov_m8_r(Mem::base_disp(RSI, table::MARKED as i32), RAX);
        a.pop(RDX);
        a.pop(RCX);
        a.pop(RAX);
        a.ret();
    }

    (
        a.finish().expect("t1 stubs assemble"),
        [
            ic_miss_off,
            chain_off,
            str_self_off,
            newkey_off,
            set_nil_off,
            tbar_back_off,
        ],
    )
}
