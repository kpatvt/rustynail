//! Direct interpreter-to-native-x86 fast path for pure 64-bit integer `FORLOOP` bodies.
//!
//! When an uncompiled prototype triggers `debt_loop` or `hot_loop` in the interpreter on a
//! straight-line numeric `for` loop whose body contains only integer arithmetic, bitwise ops,
//! shifts, modulo/idiv by positive constants, `Move`, `Loadi`, and `MMBIN*`, this module compiles
//! the loop directly into a small System V AMD64 leaf routine (~60-180 B, zero `lower`/`live`/
//! `opt_loop`/`ra`/`asm`/`exit`/`lazystub` overhead), runs `rem` iterations in registers (leaving
//! the final iteration for the interpreter so loop exit semantics are untouched), writes back the
//! live-out integer slots, and skips both Tier-1 and trace compilation for that firing.
//!
//! On any refusal (unsupported opcode, non-int operand, active hook, trap, `rem == 0`, step not
//! an integer, >7 live slots), `try_run` returns `false` with zero side effects so execution falls
//! straight through to the normal Tier-1 + trace pipeline.

use rn_core::func::Proto;
use rn_core::instruction::Instruction;
use rn_core::jit_layout::LUA54;
use rn_core::state::{Ci, State};
use rn_core::value::LUA_VNUMINT;
use rn_core::ver::active::OpCode;

/// Maximum bytecode length of a pure integer loop body (including `FORLOOP`).
const MAX_BODY: usize = 32;
/// Maximum Lua stack slots supported inside a pure integer loop.
const MAX_SLOTS: usize = 32;
/// Maximum live Lua integer slots assigned to dedicated x86-64 GPRs.
/// Fixed regs: `r12` = slots ptr, `r13` = rem, `r14` = step.
/// Scratch regs: `rax` (0), `rcx` (1), `rdx` (2), `rsi` (6), `rdi` (7).
const POOL: [u8; 7] = [8, 9, 10, 11, 3, 5, 15]; // r8, r9, r10, r11, rbx, rbp, r15

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinOp {
    Add,
    Sub,
    Mul,
    Band,
    Bor,
    Bxor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Move { a: u8, b: u8 },
    Loadi { a: u8, imm: i64 },
    Addi { a: u8, b: u8, imm: i64 },
    Bin { op: BinOp, a: u8, b: u8, c: u8 },
    BinK { op: BinOp, a: u8, b: u8, imm: i64 },
    ModK { a: u8, b: u8, c: i64 },
    IdivK { a: u8, b: u8, c: i64 },
    Shri { a: u8, b: u8, sh: i64 },
    Shl { a: u8, b: u8, c: u8 },
    Shr { a: u8, b: u8, c: u8 },
    Unm { a: u8, b: u8 },
    Bnot { a: u8, b: u8 },
}

struct Plan {
    ops: [Op; MAX_BODY],
    nops: usize,
    /// `Forloop` base register `a`.
    for_a: u8,
    /// Control variable slot read by the loop body (`a + 2` in 5.5, `a + 3` in 5.4).
    idx_slot: u8,
    /// Slot -> index in `POOL`, or `u8::MAX`.
    reg_of: [u8; MAX_SLOTS],
    /// Bitmask of slots whose initial integer value must be verified and loaded at entry.
    live_in: u32,
    /// Bitmask of slots written inside the loop body (stored back with `LUA_VNUMINT`).
    written: u32,
    /// Instructions the interpreter fetches per iteration (the body and the `FORLOOP`; `MMBIN*` behind an integer operation is skipped).
    cost: u64,
}

#[inline]
fn k_int(p: &Proto, idx: u32) -> Option<i64> {
    let ks = p.k();
    ks.get(idx as usize)?.as_int()
}

/// Analyze whether `[loop_pc..=forloop_pc]` in `p` is a straight-line pure 64-bit integer `FORLOOP`.
fn analyze(p: &Proto, loop_pc: usize) -> Option<Plan> {
    let code = p.code();
    if loop_pc >= code.len() || usize::from(p.maxstacksize) > MAX_SLOTS {
        return None;
    }
    // Find the matching `FORLOOP` targeting `loop_pc`.
    let limit = (loop_pc + MAX_BODY).min(code.len());
    let mut for_pc = None;
    for pc in loop_pc..limit {
        let ins = Instruction(code[pc]);
        if ins.opcode() == Some(OpCode::Forloop) {
            let tgt = pc as i64 + 1 - i64::from(ins.bx());
            if tgt == loop_pc as i64 {
                for_pc = Some((pc, ins.a()));
                break;
            }
        }
    }
    let (for_pc, for_a) = for_pc?;
    let for_a_u8 = u8::try_from(for_a).ok()?;
    let (ctrl_end, idx_slot) = if LUA54 {
        (for_a_u8.checked_add(3)?, for_a_u8.checked_add(3)?)
    } else {
        (for_a_u8.checked_add(2)?, for_a_u8.checked_add(2)?)
    };
    if usize::from(ctrl_end) >= MAX_SLOTS || usize::from(ctrl_end) >= usize::from(p.maxstacksize) {
        return None;
    }
    // Disallow overwriting the internal `FORLOOP` control registers inside the body.
    let prot_hi = if LUA54 { for_a_u8 + 2 } else { ctrl_end };

    let mut ops = [Op::Move { a: 0, b: 0 }; MAX_BODY];
    let mut nops = 0usize;
    let mut written = 0u32;
    let mut live_in = 0u32;
    let mut used = 0u32;

    let mark_use = |s: u8, written: u32, live_in: &mut u32, used: &mut u32| -> Option<()> {
        if usize::from(s) >= MAX_SLOTS {
            return None;
        }
        let bit = 1u32 << s;
        *used |= bit;
        if written & bit == 0 {
            *live_in |= bit;
        }
        Some(())
    };
    let mark_def = |s: u8, written: &mut u32, used: &mut u32| -> Option<()> {
        if usize::from(s) >= MAX_SLOTS || (s >= for_a_u8 && s <= prot_hi) {
            return None;
        }
        let bit = 1u32 << s;
        *written |= bit;
        *used |= bit;
        Some(())
    };

    for pc in loop_pc..for_pc {
        if nops >= MAX_BODY {
            return None;
        }
        let i = Instruction(code[pc]);
        let op = i.opcode()?;
        let a = u8::try_from(i.a()).ok()?;
        let b = u8::try_from(i.b()).ok()?;
        let c = u8::try_from(i.c()).ok()?;
        let decoded = match op {
            OpCode::Mmbin | OpCode::Mmbini | OpCode::Mmbink => continue,
            OpCode::Move => {
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                Op::Move { a, b }
            }
            OpCode::Loadi => {
                mark_def(a, &mut written, &mut used)?;
                Op::Loadi {
                    a,
                    imm: i64::from(i.sbx()),
                }
            }
            OpCode::Addi => {
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                Op::Addi {
                    a,
                    b,
                    imm: i64::from(i.sc()),
                }
            }
            OpCode::Add | OpCode::Sub | OpCode::Mul | OpCode::Band | OpCode::Bor | OpCode::Bxor => {
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_use(c, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                let bop = match op {
                    OpCode::Add => BinOp::Add,
                    OpCode::Sub => BinOp::Sub,
                    OpCode::Mul => BinOp::Mul,
                    OpCode::Band => BinOp::Band,
                    OpCode::Bor => BinOp::Bor,
                    OpCode::Bxor => BinOp::Bxor,
                    _ => unreachable!(),
                };
                Op::Bin { op: bop, a, b, c }
            }
            OpCode::Addk
            | OpCode::Subk
            | OpCode::Mulk
            | OpCode::Bandk
            | OpCode::Bork
            | OpCode::Bxork => {
                let imm = k_int(p, i.c())?;
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                let bop = match op {
                    OpCode::Addk => BinOp::Add,
                    OpCode::Subk => BinOp::Sub,
                    OpCode::Mulk => BinOp::Mul,
                    OpCode::Bandk => BinOp::Band,
                    OpCode::Bork => BinOp::Bor,
                    OpCode::Bxork => BinOp::Bxor,
                    _ => unreachable!(),
                };
                Op::BinK { op: bop, a, b, imm }
            }
            OpCode::Modk => {
                let kv = k_int(p, i.c())?;
                if kv <= 0 {
                    return None;
                }
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                Op::ModK { a, b, c: kv }
            }
            OpCode::Idivk => {
                let kv = k_int(p, i.c())?;
                if kv <= 0 {
                    return None;
                }
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                Op::IdivK { a, b, c: kv }
            }
            OpCode::Shli => return None, // Shli is `shiftl(ic, rb)` (const shifted by reg); leave to trace/T1.
            OpCode::Shri => {
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                Op::Shri {
                    a,
                    b,
                    sh: i64::from(i.sc()),
                }
            }
            OpCode::Shl => {
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_use(c, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                Op::Shl { a, b, c }
            }
            OpCode::Shr => {
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_use(c, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                Op::Shr { a, b, c }
            }
            OpCode::Unm => {
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                Op::Unm { a, b }
            }
            OpCode::Bnot => {
                mark_use(b, written, &mut live_in, &mut used)?;
                mark_def(a, &mut written, &mut used)?;
                Op::Bnot { a, b }
            }
            _ => return None,
        };
        ops[nops] = decoded;
        nops += 1;
    }
    if nops == 0 {
        return None;
    }
    // Always include `idx_slot` so the loop header keeps it in a dedicated GPR.
    used |= 1u32 << idx_slot;
    live_in |= 1u32 << idx_slot;

    // Assign each used slot a dedicated GPR from `POOL`.
    let mut reg_of = [u8::MAX; MAX_SLOTS];
    let mut next_r = 0usize;
    let mut m = used;
    while m != 0 {
        let s = m.trailing_zeros() as usize;
        m &= m - 1;
        if next_r >= POOL.len() {
            return None;
        }
        reg_of[s] = POOL[next_r];
        next_r += 1;
    }
    // For Lua 5.4, keep internal index separate from `R[a+3]` if `R[a+3]` is overwritten in the body.
    if LUA54 && (written & (1u32 << idx_slot)) != 0 {
        return None;
    }
    let cost = (loop_pc..=for_pc)
        .filter(|&pc| {
            !matches!(
                Instruction(code[pc]).opcode(),
                Some(OpCode::Mmbin | OpCode::Mmbini | OpCode::Mmbink)
            )
        })
        .count() as u64;

    Some(Plan {
        cost,
        ops,
        nops,
        for_a: for_a_u8,
        idx_slot,
        reg_of,
        live_in,
        written,
    })
}

// ---- minimal zero-alloc x86-64 encoder --------------------------------------------------------

struct Buf {
    b: [u8; 512],
    n: usize,
}

impl Buf {
    const fn new() -> Self {
        Self { b: [0; 512], n: 0 }
    }
    #[inline]
    fn ok(&self, extra: usize) -> bool {
        self.n + extra <= self.b.len()
    }
    #[inline]
    fn push(&mut self, byte: u8) {
        self.b[self.n] = byte;
        self.n += 1;
    }
    #[inline]
    fn i32(&mut self, v: i32) {
        let bs = v.to_le_bytes();
        self.b[self.n..self.n + 4].copy_from_slice(&bs);
        self.n += 4;
    }
    #[inline]
    fn u64(&mut self, v: u64) {
        let bs = v.to_le_bytes();
        self.b[self.n..self.n + 8].copy_from_slice(&bs);
        self.n += 8;
    }
    #[inline]
    fn rex(&mut self, w: bool, r: u8, x: u8, b: u8) {
        let v = 0x40 | (u8::from(w) << 3) | ((r >> 3) << 2) | ((x >> 3) << 1) | (b >> 3);
        if v != 0x40 {
            self.push(v);
        }
    }
    #[inline]
    fn modrm(&mut self, m: u8, r: u8, rm: u8) {
        self.push((m << 6) | ((r & 7) << 3) | (rm & 7));
    }
    #[inline]
    fn push_r(&mut self, r: u8) {
        if r >= 8 {
            self.push(0x41);
        }
        self.push(0x50 + (r & 7));
    }
    #[inline]
    fn pop_r(&mut self, r: u8) {
        if r >= 8 {
            self.push(0x41);
        }
        self.push(0x58 + (r & 7));
    }
    /// `mov d, s` (64-bit)
    #[inline]
    fn mov_rr(&mut self, d: u8, s: u8) {
        if d == s {
            return;
        }
        self.rex(true, s, 0, d);
        self.push(0x89);
        self.modrm(3, s, d);
    }
    /// `mov d, imm64`
    #[inline]
    fn mov_ri64(&mut self, d: u8, imm: i64) {
        if imm == 0 {
            self.rex(false, d, 0, d);
            self.push(0x31);
            self.modrm(3, d, d);
            return;
        }
        if let Ok(v) = i32::try_from(imm) {
            if v >= 0 {
                self.rex(false, 0, 0, d);
                self.push(0xB8 + (d & 7));
                self.i32(v);
            } else {
                self.rex(true, 0, 0, d);
                self.push(0xC7);
                self.modrm(3, 0, d);
                self.i32(v);
            }
            return;
        }
        self.rex(true, 0, 0, d);
        self.push(0xB8 + (d & 7));
        self.u64(imm as u64);
    }
    /// `mov d, [base + disp]` (64-bit)
    #[inline]
    fn ld64(&mut self, d: u8, base: u8, disp: i32) {
        self.rex(true, d, 0, base);
        self.push(0x8B);
        self.mem_disp(d, base, disp);
    }
    /// `mov [base + disp], s` (64-bit)
    #[inline]
    fn st64(&mut self, base: u8, disp: i32, s: u8) {
        self.rex(true, s, 0, base);
        self.push(0x89);
        self.mem_disp(s, base, disp);
    }
    /// `mov qword [base + disp], imm32` (sign-extended)
    #[inline]
    fn st64_imm(&mut self, base: u8, disp: i32, imm: i32) {
        self.rex(true, 0, 0, base);
        self.push(0xC7);
        self.mem_disp(0, base, disp);
        self.i32(imm);
    }
    #[inline]
    fn mem_disp(&mut self, r: u8, base: u8, disp: i32) {
        let sib = (base & 7) == 4; // r12 / rsp
        if disp == 0 && (base & 7) != 5 {
            self.modrm(0, r, base);
            if sib {
                self.push(0x24);
            }
        } else if (-128..=127).contains(&disp) {
            self.modrm(1, r, base);
            if sib {
                self.push(0x24);
            }
            self.push(disp as u8);
        } else {
            self.modrm(2, r, base);
            if sib {
                self.push(0x24);
            }
            self.i32(disp);
        }
    }
    /// `alu d, s` where `ext` = 0(add), 1(or), 4(and), 5(sub), 6(xor).
    #[inline]
    fn alu_rr(&mut self, ext: u8, d: u8, s: u8) {
        self.rex(true, s, 0, d);
        self.push(ext << 3 | 0x01);
        self.modrm(3, s, d);
    }
    /// `alu d, imm` (uses `rsi` = 6 if immediate doesn't fit in i32).
    #[inline]
    fn alu_ri(&mut self, ext: u8, d: u8, imm: i64) {
        if (-128..=127).contains(&imm) {
            self.rex(true, 0, 0, d);
            self.push(0x83);
            self.modrm(3, ext, d);
            self.push(imm as u8);
        } else if let Ok(v) = i32::try_from(imm) {
            self.rex(true, 0, 0, d);
            self.push(0x81);
            self.modrm(3, ext, d);
            self.i32(v);
        } else {
            self.mov_ri64(6, imm);
            self.alu_rr(ext, d, 6);
        }
    }
    /// `imul d, s`
    #[inline]
    fn imul_rr(&mut self, d: u8, s: u8) {
        self.rex(true, d, 0, s);
        self.push(0x0F);
        self.push(0xAF);
        self.modrm(3, d, s);
    }
    /// `imul d, s, imm` (uses `rsi` = 6 if immediate doesn't fit in i32).
    #[inline]
    fn imul_rsi(&mut self, d: u8, s: u8, imm: i64) {
        if (-128..=127).contains(&imm) {
            self.rex(true, d, 0, s);
            self.push(0x6B);
            self.modrm(3, d, s);
            self.push(imm as u8);
        } else if let Ok(v) = i32::try_from(imm) {
            self.rex(true, d, 0, s);
            self.push(0x69);
            self.modrm(3, d, s);
            self.i32(v);
        } else {
            self.mov_ri64(6, imm);
            self.mov_rr(d, s);
            self.imul_rr(d, 6);
        }
    }
    #[inline]
    fn neg_r(&mut self, d: u8) {
        self.rex(true, 0, 0, d);
        self.push(0xF7);
        self.modrm(3, 3, d);
    }
    #[inline]
    fn not_r(&mut self, d: u8) {
        self.rex(true, 0, 0, d);
        self.push(0xF7);
        self.modrm(3, 2, d);
    }
    /// `shl/shr d, imm` (`ext` = 4 for shl, 5 for shr).
    #[inline]
    fn shift_ri(&mut self, ext: u8, d: u8, n: u8) {
        self.rex(true, 0, 0, d);
        self.push(0xC1);
        self.modrm(3, ext, d);
        self.push(n);
    }
    /// `shl/shr d, cl` (`ext` = 4 for shl, 5 for shr).
    #[inline]
    fn shift_cl(&mut self, ext: u8, d: u8) {
        self.rex(true, 0, 0, d);
        self.push(0xD3);
        self.modrm(3, ext, d);
    }
    /// `cqo`
    #[inline]
    fn cqo(&mut self) {
        self.push(0x48);
        self.push(0x99);
    }
    /// `idiv s`
    #[inline]
    fn idiv_r(&mut self, s: u8) {
        self.rex(true, 0, 0, s);
        self.push(0xF7);
        self.modrm(3, 7, s);
    }
    /// `test d, d` (64-bit)
    #[inline]
    fn test_rr(&mut self, d: u8) {
        self.rex(true, d, 0, d);
        self.push(0x85);
        self.modrm(3, d, d);
    }
    /// `jcc rel8` (returns patch offset).
    #[inline]
    fn jcc_rel8(&mut self, op2: u8) -> usize {
        self.push(op2);
        let p = self.n;
        self.push(0);
        p
    }
    #[inline]
    fn patch_rel8(&mut self, p: usize) {
        let d = self.n as isize - (p + 1) as isize;
        debug_assert!((-128..=127).contains(&d));
        self.b[p] = d as i8 as u8;
    }
    /// `jnz rel32` back to `target`.
    #[inline]
    fn jnz_back(&mut self, target: usize) {
        self.push(0x0F);
        self.push(0x85);
        let d = target as isize - (self.n + 4) as isize;
        self.i32(d as i32);
    }
}

/// Emit System V AMD64 machine code for `plan`:
/// `extern "C" fn(slots: *mut u64, rem: u64, step: i64)` (reads/writes `slots[s]`, runs `rem`
/// iterations, returns nothing — `rem` iterations leave the final iteration for the interpreter).
fn emit_x64(plan: &Plan) -> Option<Buf> {
    let mut b = Buf::new();
    const R_SLOTS: u8 = 12; // r12
    const R_REM: u8 = 13; // r13
    const R_STEP: u8 = 14; // r14
    const R_TMP: u8 = 6; // rsi
    const R_TMP2: u8 = 7; // rdi
    const R_RAX: u8 = 0;
    const R_RCX: u8 = 1;
    const R_RDX: u8 = 2;

    // Prologue: save callee-saved GPRs.
    for &r in &[3u8, 5, 12, 13, 14, 15] {
        b.push_r(r);
    }
    b.mov_rr(R_SLOTS, 7); // rdi -> r12
    b.mov_rr(R_REM, 6); // rsi -> r13
    b.mov_rr(R_STEP, 2); // rdx -> r14

    // Load live-in integer payloads from `slots[s].payload` (`s * 16 + 8`).
    let mut m = plan.live_in;
    while m != 0 {
        if !b.ok(16) {
            return None;
        }
        let s = m.trailing_zeros() as usize;
        m &= m - 1;
        b.ld64(plan.reg_of[s], R_SLOTS, (s as i32) * 16 + 8);
    }

    // Loop header (executes `rem` iterations).
    let loop_top = b.n;
    let r_idx = plan.reg_of[usize::from(plan.idx_slot)];
    for &op in &plan.ops[..plan.nops] {
        if !b.ok(64) {
            return None;
        }
        match op {
            Op::Move { a, b: src } => {
                b.mov_rr(plan.reg_of[usize::from(a)], plan.reg_of[usize::from(src)]);
            }
            Op::Loadi { a, imm } => {
                b.mov_ri64(plan.reg_of[usize::from(a)], imm);
            }
            Op::Addi { a, b: src, imm } => {
                let da = plan.reg_of[usize::from(a)];
                let sb = plan.reg_of[usize::from(src)];
                b.mov_rr(da, sb);
                if imm != 0 {
                    b.alu_ri(0, da, imm);
                }
            }
            Op::Bin {
                op: bop,
                a,
                b: lhs,
                c: rhs,
            } => {
                let da = plan.reg_of[usize::from(a)];
                let rb = plan.reg_of[usize::from(lhs)];
                let rc = plan.reg_of[usize::from(rhs)];
                let emit_alu = |b: &mut Buf, ext: u8| {
                    if da == rc && da != rb {
                        b.mov_rr(R_TMP, rb);
                        b.alu_rr(ext, R_TMP, rc);
                        b.mov_rr(da, R_TMP);
                    } else {
                        b.mov_rr(da, rb);
                        b.alu_rr(ext, da, rc);
                    }
                };
                match bop {
                    BinOp::Add => emit_alu(&mut b, 0),
                    BinOp::Bor => emit_alu(&mut b, 1),
                    BinOp::Band => emit_alu(&mut b, 4),
                    BinOp::Sub => emit_alu(&mut b, 5),
                    BinOp::Bxor => emit_alu(&mut b, 6),
                    BinOp::Mul => {
                        if da == rc && da != rb {
                            b.mov_rr(R_TMP, rb);
                            b.imul_rr(R_TMP, rc);
                            b.mov_rr(da, R_TMP);
                        } else {
                            b.mov_rr(da, rb);
                            b.imul_rr(da, rc);
                        }
                    }
                }
            }
            Op::BinK {
                op: bop,
                a,
                b: lhs,
                imm,
            } => {
                let da = plan.reg_of[usize::from(a)];
                let rb = plan.reg_of[usize::from(lhs)];
                match bop {
                    BinOp::Add => {
                        b.mov_rr(da, rb);
                        b.alu_ri(0, da, imm);
                    }
                    BinOp::Sub => {
                        b.mov_rr(da, rb);
                        b.alu_ri(5, da, imm);
                    }
                    BinOp::Mul => b.imul_rsi(da, rb, imm),
                    BinOp::Band => {
                        b.mov_rr(da, rb);
                        b.alu_ri(4, da, imm);
                    }
                    BinOp::Bor => {
                        b.mov_rr(da, rb);
                        b.alu_ri(1, da, imm);
                    }
                    BinOp::Bxor => {
                        b.mov_rr(da, rb);
                        b.alu_ri(6, da, imm);
                    }
                }
            }
            Op::ModK { a, b: lhs, c } => {
                let da = plan.reg_of[usize::from(a)];
                let rb = plan.reg_of[usize::from(lhs)];
                if c == 1 {
                    b.mov_ri64(da, 0);
                } else if (c as u64).is_power_of_two() {
                    b.mov_rr(da, rb);
                    b.alu_ri(4, da, c - 1);
                } else {
                    b.mov_rr(R_RAX, rb);
                    b.mov_ri64(R_TMP2, c);
                    b.cqo();
                    b.idiv_r(R_TMP2);
                    b.test_rr(R_RDX);
                    let skip = b.jcc_rel8(0x7D); // jge
                    b.alu_rr(0, R_RDX, R_TMP2); // Lua floor-mod fix: rem += c
                    b.patch_rel8(skip);
                    b.mov_rr(da, R_RDX);
                }
            }
            Op::IdivK { a, b: lhs, c } => {
                let da = plan.reg_of[usize::from(a)];
                let rb = plan.reg_of[usize::from(lhs)];
                if c == 1 {
                    b.mov_rr(da, rb);
                } else {
                    b.mov_rr(R_RAX, rb);
                    b.mov_ri64(R_TMP2, c);
                    b.cqo();
                    b.idiv_r(R_TMP2);
                    b.test_rr(R_RDX);
                    let skip = b.jcc_rel8(0x7D); // jge
                    b.alu_ri(5, R_RAX, 1); // Lua floor-div fix: q -= 1
                    b.patch_rel8(skip);
                    b.mov_rr(da, R_RAX);
                }
            }
            Op::Shri { a, b: lhs, sh } => {
                let da = plan.reg_of[usize::from(a)];
                let rb = plan.reg_of[usize::from(lhs)];
                let eff = sh.wrapping_neg();
                if eff == 0 {
                    b.mov_rr(da, rb);
                } else if (1..=63).contains(&eff) {
                    b.mov_rr(da, rb);
                    b.shift_ri(4, da, eff as u8);
                } else if (-63..=-1).contains(&eff) {
                    b.mov_rr(da, rb);
                    b.shift_ri(5, da, (-eff) as u8);
                } else {
                    b.mov_ri64(da, 0);
                }
            }
            Op::Shl { a, b: lhs, c: rhs } | Op::Shr { a, b: lhs, c: rhs } => {
                let da = plan.reg_of[usize::from(a)];
                let rb = plan.reg_of[usize::from(lhs)];
                let rc = plan.reg_of[usize::from(rhs)];
                let is_shr = matches!(op, Op::Shr { .. });
                b.mov_rr(R_TMP, rb);
                b.mov_rr(R_RCX, rc);
                if is_shr {
                    b.neg_r(R_RCX);
                }
                // Check shift amount >= 0 and < 64 (unsigned cmp catches negative and >= 64).
                // Use signed test for negative shift direction.
                b.test_rr(R_RCX);
                let lneg = b.jcc_rel8(0x78); // js
                                             // cmp rcx, 64
                b.push(0x48);
                b.push(0x83);
                b.push(0xF9);
                b.push(64);
                let lzero1 = b.jcc_rel8(0x73); // jae
                b.shift_cl(4, R_TMP);
                let lend1 = b.jcc_rel8(0xEB); // jmp
                b.patch_rel8(lneg);
                b.neg_r(R_RCX);
                // Handle i64::MIN (still negative after neg) or >= 64 via unsigned cmp rcx, 64.
                b.push(0x48);
                b.push(0x83);
                b.push(0xF9);
                b.push(64);
                let lzero2 = b.jcc_rel8(0x73); // jae
                b.shift_cl(5, R_TMP);
                let lend2 = b.jcc_rel8(0xEB); // jmp
                b.patch_rel8(lzero1);
                b.patch_rel8(lzero2);
                b.mov_ri64(R_TMP, 0);
                b.patch_rel8(lend1);
                b.patch_rel8(lend2);
                b.mov_rr(da, R_TMP);
            }
            Op::Unm { a, b: src } => {
                let da = plan.reg_of[usize::from(a)];
                b.mov_rr(da, plan.reg_of[usize::from(src)]);
                b.neg_r(da);
            }
            Op::Bnot { a, b: src } => {
                let da = plan.reg_of[usize::from(a)];
                b.mov_rr(da, plan.reg_of[usize::from(src)]);
                b.not_r(da);
            }
        }
    }

    // Advance control variable and loop counter (`add r_idx, r14; sub r13, 1; jnz loop_top`).
    if !b.ok(48) {
        return None;
    }
    b.alu_rr(0, r_idx, R_STEP);
    b.alu_ri(5, R_REM, 1);
    b.jnz_back(loop_top);

    // Store final `idx` and all written slots back with `LUA_VNUMINT`.
    let out_mask = plan.written | (1u32 << plan.idx_slot);
    let mut om = out_mask;
    while om != 0 {
        if !b.ok(24) {
            return None;
        }
        let s = om.trailing_zeros() as usize;
        om &= om - 1;
        let off = (s as i32) * 16;
        b.st64_imm(R_SLOTS, off, i32::from(LUA_VNUMINT));
        b.st64(R_SLOTS, off + 8, plan.reg_of[s]);
    }

    // Epilogue: restore callee-saved GPRs.
    for &r in &[15u8, 14, 13, 12, 5, 3] {
        b.pop_r(r);
    }
    b.push(0xC3); // ret
    Some(b)
}

/// Attempt to execute the remaining `rem` iterations of a pure integer `FORLOOP` at `pc` directly
/// in native x86-64 code, bypassing Tier-1 and trace compilation.
///
/// Returns `true` when the loop was executed down to its final iteration (`rem == 0`, so the
/// caller should return `false` from `debt_loop`/`hot_loop` and skip `ensure_compiled`, letting
/// the interpreter run the one final iteration and exit `FORLOOP` normally).
pub(crate) fn try_run(st: &mut State, ci: Ci, p: &Proto, pc: *const u32) -> bool {
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (st, ci, p, pc);
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if st.hook_mask() != 0 || ci.r().trap != 0 {
            return false;
        }
        let code_start = p.code_ptr() as usize;
        let pc_addr = pc as usize;
        if pc_addr < code_start || (pc_addr - code_start) & 3 != 0 {
            return false;
        }
        let loop_pc = (pc_addr - code_start) / 4;
        let Some(plan) = analyze(p, loop_pc) else {
            return false;
        };
        let base = ci.r().func.0 + 1;
        let fa = usize::from(plan.for_a);
        let (rem_slot, step_slot) = if LUA54 {
            (fa + 1, fa + 2)
        } else {
            (fa, fa + 1)
        };
        let rem_v = st.get(rn_core::state::StkId(base + rem_slot));
        let step_v = st.get(rn_core::state::StkId(base + step_slot));
        if rem_v.tag() != LUA_VNUMINT || step_v.tag() != LUA_VNUMINT {
            return false;
        }
        let rem = rem_v.as_int().unwrap_or(0) as u64;
        let step = step_v.as_int().unwrap_or(0);
        // Tiny inner loops (`rem < 64`) should be traced with their enclosing loop; huge hot loops
        // (`rem > 65_536`) benefit from the full trace optimizer (folding, CSE, LICM, unrolling).
        if !(64..=65_536).contains(&rem) {
            return false;
        }
        // The `rem` iterations are compiled work: they are charged to the instruction count, and a count budget that does not hold all of
        // them leaves the loop to tier 1 and the traces, which stop where it runs out.
        let executed = rem * plan.cost;
        {
            // SAFETY: the per-state data is live (the caller holds it for this state); read-only.
            let d = unsafe { &*crate::rt::data_ptr(st) };
            // (the loop-head experiment's budget is not a count budget of the state)
            if !d.adapt_owned() && executed > d.budget().max(0) as u64 {
                return false;
            }
        }
        // Verify every live-in slot holds `LUA_VNUMINT` right now.
        let mut m = plan.live_in;
        while m != 0 {
            let s = m.trailing_zeros() as usize;
            m &= m - 1;
            if st.get(rn_core::state::StkId(base + s)).tag() != LUA_VNUMINT {
                return false;
            }
        }
        let Some(buf) = emit_x64(&plan) else {
            return false;
        };
        let dp = crate::rt::data_ptr(st);
        let placed = match crate::rt::place_code_with(st, dp, buf.n, 16, |_base, dst| {
            dst.copy_from_slice(&buf.b[..buf.n]);
        }) {
            Ok(p) => p,
            Err(_) => return false,
        };
        let entry = placed.block.addr();
        // SAFETY: `entry` points to freshly placed valid System V AMD64 code with signature
        // `extern "C" fn(*mut u64, u64, i64)` matching `emit_x64`. `slots` points to the live Lua
        // stack starting at `base`, with at least `p.maxstacksize` 16-byte `Value` entries allocated.
        let slots_ptr = st.slot_ptr(rn_core::state::StkId(base)).cast::<u64>();
        unsafe {
            let f: extern "C" fn(*mut u64, u64, i64) = std::mem::transmute(entry);
            f(slots_ptr, rem, step);
        }
        // Free the one-shot block immediately (no leak, W^X preserved).
        // SAFETY: `f` has returned; nothing references `placed.block` again.
        unsafe {
            let _ = (*dp).arena.free(placed.block);
        }
        rn_core::jit_hooks::uncharge_code(st, placed.own);
        // SAFETY: as above; no other reference to the per-state data is live here.
        unsafe {
            (*dp).stats.insns += executed;
        }
        // Set remaining count to 0 (and sync Lua 5.4 internal index `R[a]`).
        st.set(
            rn_core::state::StkId(base + rem_slot),
            rn_core::value::Value::int(0),
        );
        if LUA54 {
            let final_idx = st.get(rn_core::state::StkId(base + usize::from(plan.idx_slot)));
            st.set(rn_core::state::StkId(base + fa), final_idx);
        }
        true
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    fn run_buf(buf: &Buf, slots: &mut [[u64; 2]], rem: u64, step: i64) {
        let len = (buf.n + 4095) & !4095;
        // SAFETY: anonymous mmap for unit test execution only.
        unsafe {
            let p = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            assert_ne!(p, libc::MAP_FAILED);
            std::ptr::copy_nonoverlapping(buf.b.as_ptr(), p.cast::<u8>(), buf.n);
            assert_eq!(libc::mprotect(p, len, libc::PROT_READ | libc::PROT_EXEC), 0);
            let f: extern "C" fn(*mut u64, u64, i64) = std::mem::transmute(p);
            f(slots.as_mut_ptr().cast::<u64>(), rem, step);
            libc::munmap(p, len);
        }
    }

    #[test]
    fn many_loops_shape_exact() {
        let mut reg_of = [u8::MAX; MAX_SLOTS];
        reg_of[3] = POOL[0]; // s
        reg_of[4] = POOL[1]; // i
        reg_of[5] = POOL[2]; // tmp1
        reg_of[6] = POOL[3]; // tmp2
        let plan = Plan {
            ops: {
                let mut ops = [Op::Move { a: 0, b: 0 }; MAX_BODY];
                ops[0] = Op::BinK {
                    op: BinOp::Mul,
                    a: 5,
                    b: 4,
                    imm: 17,
                };
                ops[1] = Op::ModK { a: 5, b: 5, c: 7 };
                ops[2] = Op::BinK {
                    op: BinOp::Band,
                    a: 6,
                    b: 4,
                    imm: 17,
                };
                ops[3] = Op::Bin {
                    op: BinOp::Add,
                    a: 5,
                    b: 5,
                    c: 6,
                };
                ops[4] = Op::Bin {
                    op: BinOp::Add,
                    a: 3,
                    b: 3,
                    c: 5,
                };
                ops
            },
            nops: 5,
            for_a: 2,
            idx_slot: 4,
            reg_of,
            cost: 0,
            live_in: (1 << 3) | (1 << 4),
            written: (1 << 3) | (1 << 5) | (1 << 6),
        };
        let buf = emit_x64(&plan).expect("emit");
        let mut slots = [[0u64; 2]; 8];
        slots[3] = [LUA_VNUMINT as u64, 0];
        slots[4] = [LUA_VNUMINT as u64, (-5i64) as u64]; // negative start tests Lua floor-mod!
        run_buf(&buf, &mut slots, 3000, 1);
        let mut s = 0i64;
        let mut i = -5i64;
        for _ in 0..3000 {
            let t1 = (i.wrapping_mul(17)).rem_euclid(7);
            let t2 = i & 17;
            s = s.wrapping_add(t1.wrapping_add(t2));
            i = i.wrapping_add(1);
        }
        assert_eq!(slots[3][0], LUA_VNUMINT as u64);
        assert_eq!(slots[3][1] as i64, s);
        assert_eq!(slots[4][1] as i64, i);
    }

    #[test]
    fn idiv_shift_neg_exact() {
        let mut reg_of = [u8::MAX; MAX_SLOTS];
        reg_of[3] = POOL[0]; // acc
        reg_of[4] = POOL[1]; // i
        reg_of[5] = POOL[2]; // t
        reg_of[6] = POOL[3]; // sh
        let plan = Plan {
            ops: {
                let mut ops = [Op::Move { a: 0, b: 0 }; MAX_BODY];
                ops[0] = Op::IdivK { a: 5, b: 4, c: 3 };
                ops[1] = Op::Unm { a: 5, b: 5 };
                ops[2] = Op::Bnot { a: 5, b: 5 };
                ops[3] = Op::Shri { a: 5, b: 5, sh: -2 };
                ops[4] = Op::Shr { a: 5, b: 5, c: 6 };
                ops[5] = Op::Bin {
                    op: BinOp::Bxor,
                    a: 3,
                    b: 3,
                    c: 5,
                };
                ops
            },
            nops: 6,
            for_a: 2,
            idx_slot: 4,
            reg_of,
            cost: 0,
            live_in: (1 << 3) | (1 << 4) | (1 << 6),
            written: (1 << 3) | (1 << 5),
        };
        let buf = emit_x64(&plan).expect("emit");
        let mut slots = [[0u64; 2]; 8];
        slots[3] = [LUA_VNUMINT as u64, 42];
        slots[4] = [LUA_VNUMINT as u64, (-10i64) as u64];
        slots[6] = [LUA_VNUMINT as u64, 1];
        run_buf(&buf, &mut slots, 25, 1);
        let mut acc = 42i64;
        let mut i = -10i64;
        for _ in 0..25 {
            let mut t = i.div_euclid(3);
            t = t.wrapping_neg();
            t = !t;
            t = (t as u64).wrapping_shl(2) as i64;
            t = ((t as u64) >> 1) as i64;
            acc ^= t;
            i += 1;
        }
        assert_eq!(slots[3][1] as i64, acc);
        assert_eq!(slots[4][1] as i64, i);
    }
}
