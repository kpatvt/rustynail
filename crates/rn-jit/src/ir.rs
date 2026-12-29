//! Micro-op IR of the template compiler (docs/JIT_DESIGN.md section 8).
//!
//! A template is a straight-line function from one bytecode to [`Op`]s; labels and branches connect
//! them. Two backends run the *same* [`Program`]: the x86-64 emitter (`x86`) and the Rust emulator
//! (`emu`, which Miri can execute). Machine state is a handful of base pointers (the frame's registers,
//! the `CallInfo`, the thread, the constants, the block counter), nine virtual 64-bit registers and sixteen
//! virtual doubles (`X0..X15`, tier 1.5 only).
//!
//! # Register file and clobbers (x86-64 mapping in `x86`)
//!
//! `V0..V8` = `rsi rdi r8 r9 r10 r11 rcx rax rdx`; `X0..X15` = `xmm0..xmm15`. Tier-1 templates use only
//! `V0..V6` and `X0/X1` (as hidden scratch); `V7`/`V8` (`rax`/`rdx`) and `X2..X15` are for region code.
//! Ops that clobber registers they do not name:
//!
//! * `SDivRem`, `UDiv`: `rax` and `rdx` (= `V7`, `V8`); every operand must be `V0..V6` (asserted by the emitter).
//!   The emulator poisons `V7`/`V8` (`emu::POISON`) afterwards, so nothing may read them.
//! * `MulHiU`: `rax` and `rdx` (`V7`, `V8`), operands `V0..V6` or `V8`.
//! * `ReloadFrame`: `V7`, `V8`. `Ret`: `V7`, `V8` (leaves compiled code anyway).
//! * `CallH`: every `V` and every `X` (SysV: all of them are caller-saved), result in `V0`.
//! * `FAdd FSub FMul FDiv I2F FBr`: `X0` and `X1`. `F2IExact`, `FNeg`, `FAbs`: `X0` (`X1` when the operand is `X0`); `FNeg`/`FAbs` also `V7`.
//! * `ShlV`/`ShrV`: the count is `V6`.
//! * `BrM`/`BrMi` with `W::B1` compare signed 8-bit values for every `Cc` (tested for all six).
//! * Every other op touches only the registers it names (flags are never live across ops). In particular
//!   `Mov MovR Ld St Lea Add.. Br Jmp CountSub LdF StF MovF FBin FBinM FSqrt GtoF FtoG I2Fx FBrX BrM BrMi LdI StI
//!   LdFi StFi` write only their destination (or memory), `SetFrame/SetCi/SetK` write the pinned register.
//!   (The tier-1 emitter helpers `copy_value`, `poll`, `set_const`, `ld_f` are compositions of these ops and
//!   clobber `V0..V2,V5,V6`; region code does not call them.)

/// Label id (index into the program's label table).
pub type L = u32;
/// Virtual register `0..NV`.
pub type V = u8;
/// Number of virtual registers. `V7` = `rax` and `V8` = `rdx` are allocatable by region code only (tier-1
/// templates never use them), see the module docs for the ops that clobber them. P2 bundle 1: `V9` = `rbp` and `V10` = `r14`
/// (callee-saved: [`Op::CallH`] keeps them) are allocatable by the trace compiler only (`RaOpts::xregs`); `V10` is the pinned
/// constants register of tier 1, so code that allocates it ends every `JmpR` with [`Op::ReloadK`].
pub const NV: usize = 11;
/// Virtual double register `0..NX` (`xmm0..xmm15`). The emulator keeps the bit pattern of the low lane.
pub type X = u8;
/// Number of virtual double registers. `X0`/`X1` are the hidden scratch of the tier-1 float ops.
pub const NX: usize = 16;

/// What a memory operand is relative to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Base {
    /// Register 0 of the running frame (`rbx`).
    Frame,
    /// The running `CallInfo` (`r13`).
    Ci,
    /// The `Thread` (`r12`).
    Thread,
    /// The constants array of the running closure (`r14`).
    K,
    /// The instruction-count budget word (`r15`).
    Cnt,
    /// A virtual register used as a pointer.
    Reg(V),
}

/// Memory operand `[base + off]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct M {
    /// Base.
    pub base: Base,
    /// Byte offset.
    pub off: i32,
}

/// Indexed memory operand `[base + idx * scale + off]` (`scale` is 1, 2, 4 or 8; `base` and `idx` are virtual
/// registers, address arithmetic wraps).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mi {
    /// Base register.
    pub base: V,
    /// Index register.
    pub idx: V,
    /// Scale factor.
    pub scale: u8,
    /// Byte offset.
    pub off: i32,
}

/// Binary double operation of [`Op::FBin`] / [`Op::FBinM`]: `dst = dst <op> src`. `Min`/`Max` have the exact
/// `minsd`/`maxsd` semantics: `min(a, b) = if a < b { a } else { b }` (the *second* operand is returned when
/// either is a NaN or both are equal, so `min(+0, -0) = -0` and `min(-0, +0) = +0`), `max` likewise with `>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FOp {
    /// `addsd`
    Add,
    /// `subsd`
    Sub,
    /// `mulsd`
    Mul,
    /// `divsd`
    Div,
    /// `minsd`
    Min,
    /// `maxsd`
    Max,
}

/// Access width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum W {
    /// 1 byte (loads zero-extend).
    B1,
    /// 4 bytes (loads zero-extend).
    B4,
    /// 8 bytes.
    B8,
}

/// Second operand: a register or a 32-bit immediate (sign-extended to 64 bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Src {
    /// Virtual register.
    V(V),
    /// Immediate.
    Imm(i32),
}

/// Branch conditions (comparing two 64-bit values).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cc {
    /// `==`
    Eq,
    /// `!=`
    Ne,
    /// signed `<`
    Lt,
    /// signed `<=`
    Le,
    /// signed `>`
    Gt,
    /// signed `>=`
    Ge,
    /// unsigned `<` (below; integer compares only: `FBr`/`FBrX` reject it)
    Ult,
    /// unsigned `>=` (above or equal; integer compares only)
    Uge,
}

/// One micro-op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// Define a label here.
    Bind(L),
    /// Section 113D (`be2`): the code between two cut positions of the program's [`Program::blob`] (machine code of a trace body encoded
    /// while it was selected; `benc::Blob::splice_into`).
    Blob {
        /// First cut position.
        from: u32,
        /// End cut position.
        to: u32,
    },
    /// Section 111B-P (`denc`): the compact generic exit stub of a trace as one op: with `nop` the 5-byte patchable `nop` of a deferred exit,
    /// then `mov V7, exitno; jmp to` (`to`: the trace's trampoline into the shared exit routine). The encoder writes it from one template: the
    /// bytes of `Pad(5); Mov(7, exitno); Jmp(to)`.
    ExitStub { exitno: u32, to: L, nop: bool },
    /// Pad with multi-byte NOPs to a multiple of `n` bytes (power of two; only the trace assembler emits it; a
    /// no-op for the emulator). Absolute alignment holds when the block is placed `n`-aligned.
    Align(u8),
    /// Emit `n` bytes of multi-byte NOPs.
    Pad(u8),
    /// Section 107 (`headadapt`): the selector of a trace loop's head variants. Always directly followed by `Align(n)` and `Pad(m)` (the head padding), whose
    /// bytes it takes over: a `jmp rel32` to the label, then NOPs. The program text of the emulator never has it.
    Sel(L),
    /// `dst = imm` (64 bits).
    Mov(V, u64),
    /// `dst = src`.
    MovR(V, V),
    /// `dst = zero_extend(load w [m])`.
    Ld {
        /// Destination.
        dst: V,
        /// Width.
        w: W,
        /// Address.
        m: M,
    },
    /// `store w [m] = src` (immediates are sign-extended to the width; `B1` stores the low byte).
    St {
        /// Width.
        w: W,
        /// Address.
        m: M,
        /// Value.
        src: Src,
    },
    /// `dst = address of m`.
    Lea(V, M),
    /// `dst += src` (wrapping).
    Add(V, Src),
    /// `dst -= src` (wrapping).
    Sub(V, Src),
    /// `dst &= src`.
    And(V, Src),
    /// `dst *= src` (wrapping, low 64 bits).
    Mul(V, Src),
    /// `dst |= src`.
    Or(V, Src),
    /// `dst ^= src`.
    Xor(V, Src),
    /// `dst = -dst` (wrapping).
    Neg(V),
    /// `dst = !dst`.
    Not(V),
    /// `dst <<= n` (`n < 64`).
    ShlI(V, u8),
    /// `dst >>= n` logical (`n < 64`).
    ShrI(V, u8),
    /// `dst >>= n` arithmetic (`n < 64`; P-N: floor division by a power of two).
    SarI(V, u8),
    /// `dst <<= (V6 & 63)` (the count lives in `V6` = `rcx`; `dst` must not be `V6`).
    ShlV(V),
    /// `dst >>= (V6 & 63)` logical (same contract as `ShlV`).
    ShrV(V),
    /// Section 120D (S4): `dst <<= (cnt & 63)` with BMI2 `shlx` (any count register; the caller checks the CPU).
    ShlX(V, V),
    /// Section 120D (S4): `dst >>= (cnt & 63)` logical with BMI2 `shrx` (any count register; the caller checks the CPU).
    ShrX(V, V),
    /// Signed truncating division: `q = a / b`, `r = a % b`; the template guarantees `b != 0` and
    /// `b != -1` (so no overflow trap). `q != r`.
    SDivRem {
        /// Quotient destination.
        q: V,
        /// Remainder destination.
        r: V,
        /// Dividend.
        a: V,
        /// Divisor.
        b: V,
    },
    /// B4-4: `dst = high 64 bits of (a * k)` (unsigned, 128-bit product); `a` and `dst` are `V0..V6` or `V8`. Clobbers `V7` and `V8`
    /// (`rax`, `rdx`) like `SDivRem`; the emulator poisons them (after writing `dst`). Magic-number division by a constant.
    MulHiU {
        /// Destination.
        dst: V,
        /// Multiplicand.
        a: V,
        /// The 64-bit constant multiplier.
        k: u64,
    },
    /// `dst = high 64 bits of (a * b)` (unsigned, 128-bit product); clobbers `V7` (`rax`) and `V8` (`rdx`).
    MulHiUR {
        /// Destination.
        dst: V,
        /// First multiplicand.
        a: V,
        /// Second multiplicand (must not be `V7`).
        b: V,
    },
    /// Float ops on the bit patterns held in virtual registers: `dst = dst <op> src` (IEEE double).
    FAdd(V, V),
    /// `dst = dst - src` (double).
    FSub(V, V),
    /// `dst = dst * src` (double).
    FMul(V, V),
    /// `dst = dst / src` (double).
    FDiv(V, V),
    /// `dst = (dst as i64) as f64` (bit pattern of the double).
    I2F(V),
    /// `if a <cc> b goto to` on doubles (bit patterns); every comparison with a NaN is false, including `Ne`
    /// being *true* for NaN as in IEEE (`!=`).
    FBr {
        /// Condition (`Lt`, `Le`, `Gt`, `Ge`, `Eq`, `Ne`).
        cc: Cc,
        /// Left operand.
        a: V,
        /// Right operand.
        b: V,
        /// Target.
        to: L,
    },
    /// `dst = a / b` (unsigned; `b != 0` is the template's obligation).
    UDiv {
        /// Destination.
        dst: V,
        /// Dividend.
        a: V,
        /// Divisor.
        b: V,
    },
    /// `if a <cc> b goto to`.
    Br {
        /// Condition.
        cc: Cc,
        /// Left operand.
        a: V,
        /// Right operand.
        b: Src,
        /// Target.
        to: L,
    },
    /// `d -= imm` (64-bit, wrapping); `goto to` if the result is negative as a signed 64-bit value (`sub d, imm; jl to`: one fused
    /// compare-and-branch). Used by the trace budget (P2-3a); the exit stub refunds `imm` before it reaches the real exit.
    SubJl {
        /// Register (updated).
        d: V,
        /// Immediate subtracted.
        imm: i32,
        /// Taken when the result is negative.
        to: L,
    },
    /// `d -= imm` (64-bit, wrapping); `goto to` if the subtraction did NOT borrow, i.e. `d >= imm` as unsigned numbers before it (`sub d, imm; jae to`).
    /// N1c (`cloop`): the counted-loop back-edge, `to` is the loop head; the fall-through undoes the subtraction.
    SubJae {
        /// Register (updated).
        d: V,
        /// Immediate subtracted (sign-extended to 64 bits).
        imm: i32,
        /// Taken when `d >= imm` (unsigned) before the subtraction.
        to: L,
    },
    /// `goto l`.
    Jmp(L),
    /// `*cnt -= n` (32-bit, wrapping); `goto exit` if the result is negative (C1 block counting).
    CountSub {
        /// Bytecodes of the block.
        n: u32,
        /// Taken when the budget is exhausted.
        exit: L,
    },
    /// Leave compiled code with this exit code (`JitExit as u32`).
    Ret(u32),
    // ---- tier 1.5 (docs/JIT_TIER15.md 4.2): doubles in X registers, memory-operand compares, indexed addressing ----
    /// `dst = load f64 [m]` (`movsd`; the bits are copied unchanged).
    LdF {
        /// Destination.
        dst: X,
        /// Address.
        m: M,
    },
    /// `store f64 [m] = src`.
    StF {
        /// Address.
        m: M,
        /// Source.
        src: X,
    },
    /// `dst = src` (`movaps`).
    MovF(X, X),
    /// `dst = dst <op> src` (IEEE double; see [`FOp`] for `Min`/`Max`). NaN results follow x86: a NaN first
    /// operand wins (quieted), else a NaN second operand (quieted), an invalid operation gives the default NaN
    /// `0xFFF8_0000_0000_0000`.
    FBin {
        /// Operation.
        op: FOp,
        /// Destination and first operand.
        dst: X,
        /// Second operand.
        src: X,
    },
    /// `dst = dst <op> load f64 [m]`.
    FBinM {
        /// Operation.
        op: FOp,
        /// Destination and first operand.
        dst: X,
        /// Second operand.
        m: M,
    },
    /// `dst = a <op> b` (AVX 3-operand scalar double; caller checks `avx`).
    FBin3 {
        /// Operation.
        op: FOp,
        /// Destination register.
        dst: X,
        /// First operand register.
        a: X,
        /// Second operand register.
        b: X,
    },
    /// `dst = a <op> load f64 [m]` (AVX 3-operand scalar double; caller checks `avx`).
    FBin3M {
        /// Operation.
        op: FOp,
        /// Destination register.
        dst: X,
        /// First operand register.
        a: X,
        /// Second operand memory location.
        m: M,
    },
    /// `vzeroupper` (AVX).
    VZeroUpper,
    /// `ymm_dst = ymm_a <op> ymm_b` (AVX 256-bit packed f64).
    VFBinPd {
        /// Operation.
        op: FOp,
        /// Destination YMM register.
        dst: X,
        /// First operand YMM register.
        a: X,
        /// Second operand YMM register.
        b: X,
    },
    /// `ymm_dst = sqrt(ymm_src)` (AVX 256-bit packed f64).
    VFSqrtPd {
        /// Destination YMM register.
        dst: X,
        /// Source YMM register.
        src: X,
    },
    /// `ymm_dst = load 4x f64 [base + idx*scale + off]` (AVX `vmovupd`).
    VLdPdI {
        /// Destination YMM register.
        dst: X,
        /// Indexed memory operand.
        m: Mi,
    },
    /// `store 256-bit [base + idx*scale + off] = ymm_src` (AVX `vmovupd`).
    VStPdI {
        /// Indexed memory operand.
        m: Mi,
        /// Source YMM register.
        src: X,
    },
    /// `ymm_dst = ymm_a + ymm_b` (AVX2 256-bit packed i64 `vpaddq`).
    VPAddQ {
        /// Destination YMM register.
        dst: X,
        /// First operand YMM register.
        a: X,
        /// Second operand YMM register.
        b: X,
    },
    /// `ymm_dst = ymm_a + load 4x i64 [m]` (AVX2 256-bit packed i64 `vpaddq`).
    VPAddQM {
        /// Destination YMM register.
        dst: X,
        /// First operand YMM register.
        a: X,
        /// Indexed memory operand.
        m: Mi,
    },
    /// `xmm_dst = xmm_a + xmm_b` (AVX 128-bit packed i64 `vpaddq`).
    VPAddQ128 {
        /// Destination XMM register.
        dst: X,
        /// First operand XMM register.
        a: X,
        /// Second operand XMM register.
        b: X,
    },
    /// `ymm_dst = (ymm_a > ymm_b)` signed 4x i64 mask (AVX2 `vpcmpgtq`).
    VPCmpGtQ {
        /// Destination YMM register.
        dst: X,
        /// First operand YMM register.
        a: X,
        /// Second operand YMM register.
        b: X,
    },
    /// `dst_gpr = movmskpd(ymm_src)` (4-bit mask of qword sign bits, AVX `vmovmskpd`).
    VMovMskPd {
        /// Destination GPR.
        dst: V,
        /// Source YMM register.
        src: X,
    },
    /// `ymm_dst = vcmppd(ymm_a, ymm_b, imm)` (AVX 256-bit packed double compare).
    VCmpPd {
        /// Destination YMM register.
        dst: X,
        /// First operand YMM register.
        a: X,
        /// Second operand YMM register.
        b: X,
        /// Predicate immediate (e.g. `2` = `_CMP_LE_OQ`).
        imm: u8,
    },
    /// `ymm_dst = broadcast(xmm_src)` (AVX2 `vbroadcastsd`).
    VBroadcastSd {
        /// Destination YMM register.
        dst: X,
        /// Source XMM register.
        src: X,
    },
    /// `ymm_dst = broadcast(f64 [m])` (AVX `vbroadcastsd`).
    VBroadcastSdM {
        /// Destination YMM register.
        dst: X,
        /// Source memory operand.
        m: M,
    },
    /// `ymm_dst = permute_qwords(ymm_src, imm)` (AVX2 `vpermq`).
    VPermQ {
        /// Destination YMM register.
        dst: X,
        /// Source YMM register.
        src: X,
        /// 8-bit lane permutation immediate.
        imm: u8,
    },
    /// `xmm_dst = (g as i64) as f64` (low lane) | upper lane from `src` (AVX `vcvtsi2sd`).
    VCvtSi2Sd {
        /// Destination XMM register.
        dst: X,
        /// Source XMM register (upper lane).
        src: X,
        /// 64-bit integer GPR.
        g: V,
    },
    /// `xmm_dst = [a[0], b[0]]` (AVX `vunpcklpd`).
    VUnpckLPd {
        /// Destination XMM register.
        dst: X,
        /// First operand XMM register.
        a: X,
        /// Second operand XMM register.
        b: X,
    },
    /// `xmm_dst = [a[1], b[1]]` (AVX `vunpckhpd`).
    VUnpckHPd {
        /// Destination XMM register.
        dst: X,
        /// First operand XMM register.
        a: X,
        /// Second operand XMM register.
        b: X,
    },
    /// `ymm_dst = insert_128(ymm_a, xmm_b, imm)` (AVX `vinsertf128`).
    VInsertF128 {
        /// Destination YMM register.
        dst: X,
        /// Base YMM register.
        a: X,
        /// 128-bit XMM lane source.
        b: X,
        /// Lane half index (0 or 1).
        imm: u8,
    },
    /// `xmm_dst = extract_128(ymm_src, imm)` (AVX `vextractf128`).
    VExtractF128 {
        /// Destination XMM register.
        dst: X,
        /// Source YMM register.
        src: X,
        /// Lane half index (0 or 1).
        imm: u8,
    },
    /// `ymm_dst = ymm_a ^ ymm_b` (AVX `vxorpd`).
    VXorPd {
        /// Destination YMM register.
        dst: X,
        /// First operand YMM register.
        a: X,
        /// Second operand YMM register.
        b: X,
    },
    /// `ymm_dst = ymm_a & ymm_b` (AVX `vandpd`).
    VAndPd {
        /// Destination YMM register.
        dst: X,
        /// First operand YMM register.
        a: X,
        /// Second operand YMM register.
        b: X,
    },
    /// `dst = +0.0` (`xorps dst, dst`; zero-latency register zeroing).
    FZero(X),
    /// `dst = sqrt(src)` (`sqrtsd`; `sqrt(-0) = -0`, negative gives the default NaN).
    FSqrt(X, X),
    /// F1: `dst = floor(src)` (`roundsd` mode 9, SSE4.1: the caller checks the CPU; NaN stays NaN, `floor(-0) = -0`).
    FFloor(X, X),
    /// `x = -x` (sign bit flipped, also for NaN and zero). Clobbers `X0` (`X1` if `x` is `X0`) and `V7`.
    FNeg(X),
    /// `x = |x|` (sign bit cleared). Clobbers `X0` (`X1` if `x` is `X0`) and `V7`.
    FAbs(X),
    /// `x = f64::from_bits(v)` (`movq xmm, r64`).
    GtoF(X, V),
    /// `v = x.to_bits()` (`movq r64, xmm`).
    FtoG(V, X),
    /// `x = (v as i64) as f64` with a dependency-breaking `xorps` first.
    I2Fx(X, V),
    /// `dst = (src as i64)` if `src` is an integral value in `[-2^63, 2^63)` (so `-0.0` gives 0), else
    /// `goto to`. On the failing path `dst` holds what `cvttsd2si` left there (the truncation, or
    /// `i64::MIN` for NaN/out of range). Clobbers `X0` (`X1` if `src` is `X0`).
    /// BUNDLE-P P2: [`Op::F2IExact`] for a source that is already integral or NaN / inf / out of range (a `FFLOOR` result): `dst = cvttsd2si(src)`, `goto to` when that is
    /// `i64::MIN` (NaN, +-inf, out of range, and also an exact `-2^63`: conservative). `cmp dst, 1; jo` (`i64::MIN - 1` overflows), no scratch, no `X0`.
    F2IFloor { dst: V, src: X, to: L },
    F2IExact {
        /// Integer destination.
        dst: V,
        /// Float source.
        src: X,
        /// Taken if `src` is not exactly an `i64`.
        to: L,
    },
    /// Section 111A-L (`farr`): `if a is a NaN goto to` on a double held in an X register (`ucomisd a, a; jp to`). No scratch.
    FNanX {
        /// The value.
        a: X,
        /// Target.
        to: L,
    },
    /// `if a <cc> b goto to` on doubles held in X registers; NaN rules exactly as [`Op::FBr`]. No scratch.
    FBrX {
        /// Condition (`Lt`, `Le`, `Gt`, `Ge`, `Eq`, `Ne`).
        cc: Cc,
        /// Left operand.
        a: X,
        /// Right operand.
        b: X,
        /// Target.
        to: L,
    },
    /// `if !(a <cc> b) goto to` on doubles held in X registers (taken on NaN too); single-branch `ucomisd` + `jbe`/`jb`. No scratch.
    FBrNotX {
        /// Condition (`Lt`, `Le`, `Gt`, `Ge`).
        cc: Cc,
        /// Left operand.
        a: X,
        /// Right operand.
        b: X,
        /// Target.
        to: L,
    },
    /// `if load_w[m] <cc> imm goto to` (`cmp byte/dword/qword [m], imm` + `jcc`). Both sides are compared as
    /// *signed* `w`-bit integers; `imm` is truncated to the width (`B1`: low byte, `B4`: low 32 bits, `B8`:
    /// sign-extended 32-bit immediate).
    BrM {
        /// Condition.
        cc: Cc,
        /// Width of the memory operand.
        w: W,
        /// Address.
        m: M,
        /// Immediate.
        imm: i32,
        /// Target.
        to: L,
    },
    /// B4-3: `if load16[m] <cc> imm goto to` (`cmp word [m], imm16` + `jcc`), `cc` is `Eq` or `Ne`: two adjacent tag bytes at once.
    BrM16 {
        /// Condition (`Eq` / `Ne`).
        cc: Cc,
        /// Address.
        m: M,
        /// Immediate (compared as a 16-bit pattern).
        imm: u16,
        /// Target.
        to: L,
    },
    /// Section 93.1: `if (load8[m] & imm) <cc> 0 goto to` (`test byte [m], imm8` + `jcc`), `cc` is `Eq` or `Ne`.
    TstM {
        /// Condition (`Eq`: no bit of `imm` set; `Ne`: some).
        cc: Cc,
        /// Address.
        m: M,
        /// Bit mask.
        imm: u8,
        /// Target.
        to: L,
    },
    /// H3-F: `if load64[m] <cc> V[src] goto to` (`cmp [m], r64` + `jcc`); any `cc` (H7c: signed / unsigned order tests, memory on the left).
    BrMR {
        /// Condition.
        cc: Cc,
        /// Address.
        m: M,
        /// The register compared with the quadword.
        src: V,
        /// Target.
        to: L,
    },
    /// `*(uw*)m += imm` (`w` = `B4` or `B8`, wrapping; `imm` sign-extended to the width). J5 allocation sinking: the
    /// virtual-allocation counter (`B8`); P-L: the exit counters (`B4`, memory form of the inline exit stub).
    AddM {
        /// Width of the memory operand (`B4` or `B8`).
        w: W,
        /// Address.
        m: M,
        /// Immediate.
        imm: i32,
    },
    /// [`Op::BrM`] with an indexed address.
    BrMi {
        /// Condition.
        cc: Cc,
        /// Width of the memory operand.
        w: W,
        /// Address.
        m: Mi,
        /// Immediate.
        imm: i32,
        /// Target.
        to: L,
    },
    /// `dst = zero_extend(load w [m])` with an indexed address.
    LdI {
        /// Destination.
        dst: V,
        /// Width.
        w: W,
        /// Address.
        m: Mi,
    },
    /// `store w [m] = src` with an indexed address (same immediate rules as [`Op::St`]).
    StI {
        /// Width.
        w: W,
        /// Address.
        m: Mi,
        /// Value.
        src: Src,
    },
    /// `dst = load f64 [m]` with an indexed address.
    LdFi {
        /// Destination.
        dst: X,
        /// Address.
        m: Mi,
    },
    /// `store f64 [m] = src` with an indexed address.
    StFi {
        /// Address.
        m: Mi,
        /// Source.
        src: X,
    },
    // ---- J1c: calls and returns (`SetFrame` is native only: the emulator reports `Stop::Unsupported`) ----
    /// `dst <<= n`.
    Shl(V, u8),
    /// Pinned `rbx` (frame base) `= V`.
    SetFrame(V),
    /// H7a: pinned `rbx` (frame base) `+= imm` bytes: the native push / pop of a frame (`add rbx, imm`, one instruction instead of
    /// `lea` + `SetFrame`). Native only like `SetFrame` (the emulator moves its frame base the same way).
    AddFrame(i32),
    /// Pinned `r13` (the `CallInfo`) `= V`.
    SetCi(V),
    /// Pinned `r14` (constants) `= V`.
    SetK(V),
    /// P2 bundle 1: pinned `r14 = *(r13 + CallInfo::kcache)` (the constants of the frame in `r13`). The emulator does nothing (its `k`
    /// is the one of the `Env`; trace code never reads it).
    ReloadK,
    /// `goto *V` (an absolute native address).
    JmpR(V),
    /// Pinned `rbx = *(thread + stack_off) + (ci.func << 4) + 16`: the frame base re-derived from the
    /// thread's stack pointer after anything that can move the stack. Clobbers `V7` and `V8` (`rax`, `rdx`).
    ReloadFrame {
        /// Offset of the stack data pointer inside the `Thread`.
        stack_off: i32,
    },
    /// `V0 = f(thread, ci, a, b)` (C ABI, 32-bit result zero-extended). Clobbers every virtual register except the callee-saved
    /// `V9` / `V10` (`rbp`, `r14`), including `V7`/`V8` and every `X`.
    CallH {
        /// Address of the `extern "C"` helper.
        f: u64,
        /// Third argument.
        a: u32,
        /// Fourth argument.
        b: u32,
    },
    /// Section 68 (`regcall`): `V7 = f(V1, V0, V8, V6, thread)` (C ABI: the arguments are already in `rdi`, `rsi`, `rdx`, `rcx`; the thread
    /// goes to `r8`; 64-bit result in `rax`). Clobbers what [`Op::CallH`] clobbers; the result is in `V7`, which no reload writes.
    CallD {
        /// Address of the `extern "C"` helper.
        f: u64,
    },
    /// Direct SysV C-ABI floating-point call: `xmm0 = f(xmm0)` (or `f(xmm0, xmm1)` when `two_args`).
    /// Clobbers all caller-saved GPRs and XMMs; preserves callee-saved `V9` / `V10` (`rbp`, `r14`).
    CallF {
        /// Address of the `extern "C"` helper.
        f: u64,
        /// Whether the helper takes a second `f64` argument in `xmm1`.
        two_args: bool,
    },
    /// Direct tier-1 coroutine entry into `thunk`: inputs `V1 = co`, `V0 = prev`, `V3 = co_base`, `V2 = target`,
    /// `V4 = thunk_addr`; returns `V0 = exit_code` (`eax` zero-extended) with all pinned registers restored.
    CallCo,
    /// Indirect call through `[r15 + disp]` (`JitData` slot) to a naked leaf Tier-1 helper stub.
    CallCnt(i32),
    /// Native stack push of GPR `v` (used by `pure_rec` native register recursion).
    Push(V),
    /// Native stack pop into GPR `v`.
    Pop(V),
    /// Adjust native stack pointer `rsp += imm`.
    AddSp(i32),
    /// Native `call rel32` to a local label.
    NCall(L),
    /// Native x86 `ret` (returns to `NCall` site, NOT leaving JIT thunk).
    NRet,
}

/// A lowered function: ops plus the number of labels.
#[derive(Clone, Debug, Default)]
pub struct Program {
    /// The ops in program order.
    pub ops: Vec<Op>,
    /// Number of labels allocated.
    pub nlabels: u32,
    /// Section 113D (`be2`): the code the [`Op::Blob`] ops of the program place.
    pub blob: Option<std::sync::Arc<crate::benc::Blob>>,
}

impl Op {
    /// Section 107 (`headadapt`): the label a branch op jumps to (every op with a target label except [`Op::Bind`]), for the code that copies a range of ops
    /// with fresh labels. A new op with a label field must be listed here.
    pub fn target_mut(&mut self) -> Option<&mut L> {
        match self {
            Op::FBr { to, .. }
            | Op::Br { to, .. }
            | Op::SubJl { to, .. }
            | Op::SubJae { to, .. }
            | Op::F2IFloor { to, .. }
            | Op::F2IExact { to, .. }
            | Op::FBrX { to, .. }
            | Op::FBrNotX { to, .. }
            | Op::FNanX { to, .. }
            | Op::BrM { to, .. }
            | Op::BrM16 { to, .. }
            | Op::TstM { to, .. }
            | Op::BrMR { to, .. }
            | Op::BrMi { to, .. } => Some(to),
            Op::Jmp(l) | Op::Sel(l) | Op::NCall(l) => Some(l),
            Op::ExitStub { to, .. } => Some(to),
            Op::CountSub { exit, .. } => Some(exit),
            _ => None,
        }
    }
}

impl Program {
    /// A fresh label.
    pub fn label(&mut self) -> L {
        self.nlabels += 1;
        self.nlabels - 1
    }
    /// Append an op.
    pub fn push(&mut self, op: Op) {
        self.ops.push(op);
    }
}
