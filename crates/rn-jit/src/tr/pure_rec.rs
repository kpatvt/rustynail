//! Pure integer self-recursion native fast path.
//!
//! When a root trace installs at `pc == 0` for a self-recursive Lua function (`rec_call.is_some()`),
//! this module statically verifies whether the entire prototype is a pure 64-bit integer
//! self-recursive function (no loops, no allocations, no table/global/upvalue writes, no division,
//! single self-upvalue, 1..=3 integer params, every reachable path returns 1 integer).
//!
//! If eligible, `emit` compiles the prototype directly into a tiny register-based native x86-64
//! routine invoked right after the root trace's entry checks:
//! - Parameters travel in `V0..V2` (`rsi, rdi, r8`), return value in `V7` (`rax`).
//! - Live locals across recursive calls live in `V0..V4` (graph-colored) and only slots live across
//!   a non-tail `CALL` are pushed/popped on the native stack (`rsp`).
//! - `Tailcall` is a zero-stack register jump back to the routine entry.
//! - `V5` (`r11`) holds remaining instruction budget and `V6` (`rcx`) holds remaining native depth.
//! - On any guard failure (non-int arg, active hook, rebound self-upvalue, interrupt, budget < 0,
//!   or depth == 0), the routine unwinds with zero side effects and falls through to the normal
//!   trace body. On success, it commits the remaining budget, stores the integer result into the
//!   prototype's return slot, sets `ci.savedpc` to that `RETURN1`/`RETURN` instruction, and leaves
//!   with `JitExit::Continue`.

use crate::ir::{Base, Cc, Op, Src, L, M, V, W};
use rn_core::func::Proto;
use rn_core::instruction::Instruction;
use rn_core::jit_hooks::thread as thr;
use rn_core::jit_layout::{callinfo as ci, lclosure, upval};
use rn_core::value::LUA_VNUMINT;
use rn_core::ver::active::OpCode;

/// Maximum Lua virtual stack size accepted for pure native recursion.
const MAX_SLOTS: usize = 16;
/// Maximum bytecode length accepted.
const MAX_CODE: usize = 64;
/// Maximum native recursion depth before atomic rollback to normal Lua frames.
/// 8192 frames * ~16..24 B/frame = ~128..192 KiB (covers `ackermann(3, 10)` depth 8191 safely).
const MAX_NATIVE_DEPTH: u64 = 8192;
/// Allocatable GPRs for live Lua integer slots (`V0..=V4`).
const NUM_REGS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotTy {
    Undef,
    Int,
    SelfFn,
}

/// Where the recursive function obtains its own closure reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelfSource {
    Upval(u8),
    Param(u8),
}

/// Verified compilation plan for a pure integer self-recursive Lua prototype.
#[derive(Clone, Debug)]
pub struct PureRecPlan {
    pub numparams: u8,
    pub n_int_params: u8,
    pub int_params: [u8; 3],
    pub self_src: SelfSource,
    pub ret_pc: u32,
    pub ret_slot: u16,
    pub ret_pc_ptr: u64,
    /// Per-Lua-slot register assignment (`V0..V4`), or `u8::MAX` if never live as `Int`.
    reg_of: [u8; MAX_SLOTS],
    /// Decoded reachable instructions + live-out bitmask at each PC.
    ops: Vec<Option<DecodedOp>>,
    /// Live integer slots at each PC (for spilling across non-tail calls).
    live_out: Vec<u16>,
    /// Instructions charged to the budget at each PC (0: nothing to charge there), [`block_charges`].
    charge: Vec<u32>,
}

#[derive(Clone, Copy, Debug)]
enum DecodedOp {
    Nop,
    Move {
        a: u8,
        b: u8,
    },
    Loadi {
        a: u8,
        imm: i64,
    },
    Addi {
        a: u8,
        b: u8,
        sc: i32,
    },
    Bin {
        op: BinOp,
        a: u8,
        b: u8,
        c: u8,
    },
    BinK {
        op: BinOp,
        a: u8,
        b: u8,
        imm: i64,
    },
    Unm {
        a: u8,
        b: u8,
    },
    Bnot {
        a: u8,
        b: u8,
    },
    Jmp {
        target: usize,
    },
    CmpReg {
        cc: Cc,
        a: u8,
        b: u8,
        target: usize,
    },
    CmpImm {
        cc: Cc,
        a: u8,
        imm: i64,
        target: usize,
    },
    Call {
        a: u8,
    },
    Tailcall {
        a: u8,
    },
    Return {
        a: u8,
    },
}

#[derive(Clone, Copy, Debug)]
enum BinOp {
    Add,
    Sub,
    Mul,
    Band,
    Bor,
    Bxor,
}

fn invert_cc(cc: Cc) -> Cc {
    match cc {
        Cc::Eq => Cc::Ne,
        Cc::Ne => Cc::Eq,
        Cc::Lt => Cc::Ge,
        Cc::Le => Cc::Gt,
        Cc::Gt => Cc::Le,
        Cc::Ge => Cc::Lt,
        Cc::Ult => Cc::Uge,
        Cc::Uge => Cc::Ult,
    }
}

/// Statically verify and build a [`PureRecPlan`] for `proto`, if eligible.
pub fn analyze(proto: &Proto) -> Option<PureRecPlan> {
    if let Some(plan) = analyze_with(proto, None) {
        return Some(plan);
    }
    if (2..=4).contains(&proto.numparams) {
        for sp in 0..proto.numparams {
            if let Some(plan) = analyze_with(proto, Some(sp)) {
                return Some(plan);
            }
        }
    }
    None
}

fn analyze_with(proto: &Proto, self_param: Option<u8>) -> Option<PureRecPlan> {
    if proto.is_vararg() {
        return None;
    }
    let numparams = proto.numparams;
    let mut int_params = [0u8; 3];
    let mut n_int = 0usize;
    for p in 0..numparams {
        if Some(p) != self_param {
            if n_int >= 3 {
                return None;
            }
            int_params[n_int] = p;
            n_int += 1;
        }
    }
    if n_int == 0 {
        return None;
    }
    let maxstack = usize::from(proto.maxstacksize);
    if maxstack == 0 || maxstack > MAX_SLOTS || maxstack < usize::from(numparams) {
        return None;
    }
    let code = proto.code();
    let n = code.len();
    if n < 2 || n > MAX_CODE {
        return None;
    }
    let ks = proto.k();

    let mut states: Vec<Option<[SlotTy; MAX_SLOTS]>> = vec![None; n];
    let mut init = [SlotTy::Undef; MAX_SLOTS];
    for &p in &int_params[..n_int] {
        init[usize::from(p)] = SlotTy::Int;
    }
    if let Some(sp) = self_param {
        init[usize::from(sp)] = SlotTy::SelfFn;
    }
    states[0] = Some(init);

    let mut decoded: Vec<Option<DecodedOp>> = vec![None; n];
    let mut self_uv: Option<u8> = None;
    let mut call_count: u32 = 0;
    let mut ret_site: Option<(u32, u16)> = None;
    // Track PCs that are the `JMP` half of a comparison (skipped as standalone ops).
    let mut skip_pc = vec![false; n];
    // Track PCs where the previous instruction was an open-return `CALL a (np+1) 0` for `TAILCALL`.
    let mut open_call_at: Vec<Option<u8>> = vec![None; n];

    let merge = |states: &mut [Option<[SlotTy; MAX_SLOTS]>],
                 target: usize,
                 st: [SlotTy; MAX_SLOTS]|
     -> bool {
        if target >= states.len() {
            return false;
        }
        match &mut states[target] {
            None => states[target] = Some(st),
            Some(cur) => {
                for i in 0..MAX_SLOTS {
                    if cur[i] != st[i] {
                        cur[i] = SlotTy::Undef;
                    }
                }
            }
        }
        true
    };

    for pc in 0..n {
        if skip_pc[pc] {
            continue;
        }
        let Some(mut st) = states[pc] else {
            continue;
        };
        let ins = Instruction(code[pc]);
        let op = ins.opcode()?;
        let a = ins.a() as usize;
        let b = ins.b() as usize;
        let c = ins.c() as usize;

        match op {
            OpCode::Move => {
                if a >= maxstack || b >= maxstack {
                    return None;
                }
                match st[b] {
                    SlotTy::Int => {
                        st[a] = SlotTy::Int;
                        decoded[pc] = Some(DecodedOp::Move {
                            a: a as u8,
                            b: b as u8,
                        });
                    }
                    SlotTy::SelfFn => {
                        st[a] = SlotTy::SelfFn;
                        decoded[pc] = Some(DecodedOp::Nop);
                    }
                    SlotTy::Undef => return None,
                }
                if !merge(&mut states, pc + 1, st) {
                    return None;
                }
            }
            OpCode::Loadi => {
                if a >= maxstack {
                    return None;
                }
                st[a] = SlotTy::Int;
                decoded[pc] = Some(DecodedOp::Loadi {
                    a: a as u8,
                    imm: i64::from(ins.sbx()),
                });
                if !merge(&mut states, pc + 1, st) {
                    return None;
                }
            }
            OpCode::Loadk => {
                if a >= maxstack {
                    return None;
                }
                let bx = ins.bx() as usize;
                let k = ks.get(bx)?.as_int()?;
                st[a] = SlotTy::Int;
                decoded[pc] = Some(DecodedOp::Loadi { a: a as u8, imm: k });
                if !merge(&mut states, pc + 1, st) {
                    return None;
                }
            }
            OpCode::Getupval => {
                if self_param.is_some() || a >= maxstack || b > usize::from(u8::MAX) {
                    return None;
                }
                let uv = b as u8;
                if let Some(prev) = self_uv {
                    if prev != uv {
                        return None;
                    }
                } else {
                    self_uv = Some(uv);
                }
                st[a] = SlotTy::SelfFn;
                decoded[pc] = Some(DecodedOp::Nop);
                if !merge(&mut states, pc + 1, st) {
                    return None;
                }
            }
            OpCode::Addi => {
                if a >= maxstack || b >= maxstack || st[b] != SlotTy::Int {
                    return None;
                }
                st[a] = SlotTy::Int;
                decoded[pc] = Some(DecodedOp::Addi {
                    a: a as u8,
                    b: b as u8,
                    sc: ins.sc(),
                });
                if !merge(&mut states, pc + 1, st) {
                    return None;
                }
            }
            OpCode::Add | OpCode::Sub | OpCode::Mul | OpCode::Band | OpCode::Bor | OpCode::Bxor => {
                if a >= maxstack || b >= maxstack || c >= maxstack {
                    return None;
                }
                if st[b] != SlotTy::Int || st[c] != SlotTy::Int {
                    return None;
                }
                let bop = match op {
                    OpCode::Add => BinOp::Add,
                    OpCode::Sub => BinOp::Sub,
                    OpCode::Mul => BinOp::Mul,
                    OpCode::Band => BinOp::Band,
                    OpCode::Bor => BinOp::Bor,
                    OpCode::Bxor => BinOp::Bxor,
                    _ => unreachable!(),
                };
                st[a] = SlotTy::Int;
                decoded[pc] = Some(DecodedOp::Bin {
                    op: bop,
                    a: a as u8,
                    b: b as u8,
                    c: c as u8,
                });
                if !merge(&mut states, pc + 1, st) {
                    return None;
                }
            }
            OpCode::Addk
            | OpCode::Subk
            | OpCode::Mulk
            | OpCode::Bandk
            | OpCode::Bork
            | OpCode::Bxork => {
                if a >= maxstack || b >= maxstack || st[b] != SlotTy::Int {
                    return None;
                }
                let k = ks.get(c)?.as_int()?;
                let bop = match op {
                    OpCode::Addk => BinOp::Add,
                    OpCode::Subk => BinOp::Sub,
                    OpCode::Mulk => BinOp::Mul,
                    OpCode::Bandk => BinOp::Band,
                    OpCode::Bork => BinOp::Bor,
                    OpCode::Bxork => BinOp::Bxor,
                    _ => unreachable!(),
                };
                st[a] = SlotTy::Int;
                decoded[pc] = Some(DecodedOp::BinK {
                    op: bop,
                    a: a as u8,
                    b: b as u8,
                    imm: k,
                });
                if !merge(&mut states, pc + 1, st) {
                    return None;
                }
            }
            OpCode::Unm | OpCode::Bnot => {
                if a >= maxstack || b >= maxstack || st[b] != SlotTy::Int {
                    return None;
                }
                st[a] = SlotTy::Int;
                decoded[pc] = Some(if op == OpCode::Unm {
                    DecodedOp::Unm {
                        a: a as u8,
                        b: b as u8,
                    }
                } else {
                    DecodedOp::Bnot {
                        a: a as u8,
                        b: b as u8,
                    }
                });
                if !merge(&mut states, pc + 1, st) {
                    return None;
                }
            }
            OpCode::Mmbin | OpCode::Mmbini | OpCode::Mmbink => {
                decoded[pc] = Some(DecodedOp::Nop);
                if !merge(&mut states, pc + 1, st) {
                    return None;
                }
            }
            OpCode::Jmp => {
                let sj = ins.sj();
                if sj < 0 {
                    // Reject loops (backward jumps).
                    return None;
                }
                let target = pc + 1 + sj as usize;
                decoded[pc] = Some(DecodedOp::Jmp { target });
                if !merge(&mut states, target, st) {
                    return None;
                }
            }
            OpCode::Eq
            | OpCode::Lt
            | OpCode::Le
            | OpCode::Eqk
            | OpCode::Eqi
            | OpCode::Lti
            | OpCode::Lei
            | OpCode::Gti
            | OpCode::Gei => {
                // Must be followed by a forward JMP.
                if pc + 1 >= n || states[pc + 1].is_some() {
                    return None;
                }
                let jmp = Instruction(code[pc + 1]);
                if jmp.opcode() != Some(OpCode::Jmp) {
                    return None;
                }
                let sj = jmp.sj();
                if sj < 0 {
                    return None;
                }
                let fall = pc + 2;
                let target = pc + 2 + sj as usize;
                let k = ins.k() != 0;
                // In Lua: `if (cond as u32) != k { skip JMP -> fall } else { take JMP -> target }`.
                // So we jump to `target` when `cond == k`.
                let base_cc = match op {
                    OpCode::Eq | OpCode::Eqk | OpCode::Eqi => Cc::Eq,
                    OpCode::Lt | OpCode::Lti => Cc::Lt,
                    OpCode::Le | OpCode::Lei => Cc::Le,
                    OpCode::Gti => Cc::Gt,
                    OpCode::Gei => Cc::Ge,
                    _ => unreachable!(),
                };
                let jmp_cc = if k { base_cc } else { invert_cc(base_cc) };
                match op {
                    OpCode::Eq | OpCode::Lt | OpCode::Le => {
                        if a >= maxstack || b >= maxstack {
                            return None;
                        }
                        if st[a] != SlotTy::Int || st[b] != SlotTy::Int {
                            return None;
                        }
                        decoded[pc] = Some(DecodedOp::CmpReg {
                            cc: jmp_cc,
                            a: a as u8,
                            b: b as u8,
                            target,
                        });
                    }
                    OpCode::Eqk => {
                        if a >= maxstack || st[a] != SlotTy::Int {
                            return None;
                        }
                        let imm = ks.get(b)?.as_int()?;
                        decoded[pc] = Some(DecodedOp::CmpImm {
                            cc: jmp_cc,
                            a: a as u8,
                            imm,
                            target,
                        });
                    }
                    OpCode::Eqi | OpCode::Lti | OpCode::Lei | OpCode::Gti | OpCode::Gei => {
                        if a >= maxstack || st[a] != SlotTy::Int {
                            return None;
                        }
                        decoded[pc] = Some(DecodedOp::CmpImm {
                            cc: jmp_cc,
                            a: a as u8,
                            imm: i64::from(ins.sb()),
                            target,
                        });
                    }
                    _ => unreachable!(),
                }
                skip_pc[pc + 1] = true;
                if !merge(&mut states, fall, st) || !merge(&mut states, target, st) {
                    return None;
                }
            }
            OpCode::Call => {
                let np = usize::from(numparams);
                if a + np >= maxstack || st[a] != SlotTy::SelfFn || b != np + 1 {
                    return None;
                }
                for s in 0..np {
                    let want = if Some(s as u8) == self_param {
                        SlotTy::SelfFn
                    } else {
                        SlotTy::Int
                    };
                    if st[a + 1 + s] != want {
                        return None;
                    }
                }
                if c == 2 {
                    // Single fixed return value in R[a]; slots > a become undefined.
                    st[a] = SlotTy::Int;
                    for s in (a + 1)..maxstack {
                        st[s] = SlotTy::Undef;
                    }
                    call_count += 1;
                    decoded[pc] = Some(DecodedOp::Call { a: a as u8 });
                    if !merge(&mut states, pc + 1, st) {
                        return None;
                    }
                } else if c == 0 {
                    // Open-return CALL: only accepted if immediately consumed by an open TAILCALL.
                    // The inner call returns an `Int`, so it cannot land in `self_param`.
                    if self_param == Some((np - 1) as u8) {
                        return None;
                    }
                    if pc + 1 >= n || states[pc + 1].is_some() {
                        return None;
                    }
                    let next_ins = Instruction(code[pc + 1]);
                    if next_ins.opcode() != Some(OpCode::Tailcall) || next_ins.b() != 0 {
                        return None;
                    }
                    let a_out = next_ins.a() as usize;
                    if a != a_out + np {
                        return None;
                    }
                    st[a] = SlotTy::Int;
                    for s in (a + 1)..maxstack {
                        st[s] = SlotTy::Undef;
                    }
                    call_count += 1;
                    open_call_at[pc + 1] = Some(a as u8);
                    decoded[pc] = Some(DecodedOp::Call { a: a as u8 });
                    if !merge(&mut states, pc + 1, st) {
                        return None;
                    }
                } else {
                    return None;
                }
            }
            OpCode::Tailcall => {
                let np = usize::from(numparams);
                if ins.k() != 0 || a + np >= maxstack || st[a] != SlotTy::SelfFn {
                    return None;
                }
                let ok_b = b == np + 1 || (b == 0 && open_call_at[pc] == Some((a + np) as u8));
                if !ok_b {
                    return None;
                }
                for s in 0..np {
                    let want = if Some(s as u8) == self_param {
                        SlotTy::SelfFn
                    } else {
                        SlotTy::Int
                    };
                    if st[a + 1 + s] != want {
                        return None;
                    }
                }
                call_count += 1;
                decoded[pc] = Some(DecodedOp::Tailcall { a: a as u8 });
                // Tailcall terminates this path (following `RETURN a 0 0` is unreachable).
            }
            OpCode::Return1 => {
                if a >= maxstack || st[a] != SlotTy::Int {
                    return None;
                }
                if ret_site.is_none() {
                    ret_site = Some((pc as u32, a as u16));
                }
                decoded[pc] = Some(DecodedOp::Return { a: a as u8 });
            }
            OpCode::Return => {
                if ins.k() != 0 || b != 2 || a >= maxstack || st[a] != SlotTy::Int {
                    return None;
                }
                if ret_site.is_none() {
                    ret_site = Some((pc as u32, a as u16));
                }
                decoded[pc] = Some(DecodedOp::Return { a: a as u8 });
            }
            _ => return None,
        }
    }

    let self_src = match self_param {
        Some(sp) => SelfSource::Param(sp),
        None => SelfSource::Upval(self_uv?),
    };
    let (ret_pc, ret_slot) = ret_site?;
    // Require branching / nested self-recursion (>= 2 self-call sites), where native register
    // recursion avoids exponential Lua CallInfo churn (linear single-call loops stay on normal traces).
    if call_count < 2 {
        return None;
    }

    // Backward liveness pass over the DAG (exact in one reverse pass because all jumps are forward).
    let mut live_in = vec![0u16; n];
    let mut live_out = vec![0u16; n];

    for pc in (0..n).rev() {
        let Some(op) = decoded[pc] else {
            continue;
        };
        let mut out = 0u16;
        match op {
            DecodedOp::Jmp { target } => out = live_in[target],
            DecodedOp::CmpReg { target, .. } | DecodedOp::CmpImm { target, .. } => {
                out = live_in[pc + 2] | live_in[target];
            }
            DecodedOp::Tailcall { .. } | DecodedOp::Return { .. } => {}
            _ => {
                if pc + 1 < n {
                    out = live_in[pc + 1];
                }
            }
        }
        live_out[pc] = out;
        let (defs, uses) = match op {
            DecodedOp::Nop | DecodedOp::Jmp { .. } => (0u16, 0u16),
            DecodedOp::Move { a, b } | DecodedOp::Unm { a, b } | DecodedOp::Bnot { a, b } => {
                (1u16 << a, 1u16 << b)
            }
            DecodedOp::Loadi { a, .. } => (1u16 << a, 0u16),
            DecodedOp::Addi { a, b, .. } | DecodedOp::BinK { a, b, .. } => (1u16 << a, 1u16 << b),
            DecodedOp::Bin { a, b, c, .. } => (1u16 << a, (1u16 << b) | (1u16 << c)),
            DecodedOp::CmpReg { a, b, .. } => (0u16, (1u16 << a) | (1u16 << b)),
            DecodedOp::CmpImm { a, .. } => (0u16, 1u16 << a),
            DecodedOp::Call { a } => {
                let mut u = 0u16;
                for &p in &int_params[..n_int] {
                    u |= 1u16 << (usize::from(a) + 1 + usize::from(p));
                }
                // Clobbers slots >= a; writes slot a.
                let clob = !((1u16 << a) - 1);
                (clob, u)
            }
            DecodedOp::Tailcall { a } => {
                let mut u = 0u16;
                for &p in &int_params[..n_int] {
                    u |= 1u16 << (usize::from(a) + 1 + usize::from(p));
                }
                (0u16, u)
            }
            DecodedOp::Return { a } => (0u16, 1u16 << a),
        };
        live_in[pc] = (out & !defs) | uses;
    }

    // Build interference graph on used Int slots and color into V0..V4.
    let mut entry_mask = 0u16;
    for &p in &int_params[..n_int] {
        entry_mask |= 1u16 << p;
    }
    let mut used_slots = entry_mask;
    let mut adj = [0u16; MAX_SLOTS];
    let add_clique = |adj: &mut [u16; MAX_SLOTS], mask: u16| {
        let mut m = mask;
        while m != 0 {
            let s = m.trailing_zeros() as usize;
            adj[s] |= mask & !(1u16 << s);
            m &= m - 1;
        }
    };
    add_clique(&mut adj, entry_mask);
    for pc in 0..n {
        let Some(op) = decoded[pc] else {
            continue;
        };
        used_slots |= live_in[pc] | live_out[pc];
        add_clique(&mut adj, live_in[pc]);
        let def_slot = match op {
            DecodedOp::Move { a, .. }
            | DecodedOp::Loadi { a, .. }
            | DecodedOp::Addi { a, .. }
            | DecodedOp::Bin { a, .. }
            | DecodedOp::BinK { a, .. }
            | DecodedOp::Unm { a, .. }
            | DecodedOp::Bnot { a, .. }
            | DecodedOp::Call { a, .. } => Some(usize::from(a)),
            _ => None,
        };
        if let Some(d) = def_slot {
            used_slots |= 1u16 << d;
            // A defined slot interferes with every other slot live out of this instruction.
            let others = live_out[pc] & !(1u16 << d);
            adj[d] |= others;
            let mut m = others;
            while m != 0 {
                let s = m.trailing_zeros() as usize;
                adj[s] |= 1u16 << d;
                m &= m - 1;
            }
        }
    }

    // Collect coalescing hints from `Move` instructions.
    let mut hints = [u8::MAX; MAX_SLOTS];
    for pc in 0..n {
        if let Some(DecodedOp::Move { a, b }) = decoded[pc] {
            if let Some(idx) = int_params[..n_int].iter().position(|&p| p == b) {
                if hints[usize::from(a)] == u8::MAX {
                    hints[usize::from(a)] = idx as u8;
                }
            }
        }
    }

    let mut reg_of = [u8::MAX; MAX_SLOTS];
    // Pre-color integer params -> V0..V{n_int-1}; self_param stays uncolored.
    for (i, &p) in int_params[..n_int].iter().enumerate() {
        reg_of[usize::from(p)] = i as u8;
    }
    for s in 0..maxstack {
        if reg_of[s] != u8::MAX || (used_slots & (1u16 << s)) == 0 {
            continue;
        }
        let mut forbidden = 0u8;
        let mut m = adj[s];
        while m != 0 {
            let nb = m.trailing_zeros() as usize;
            if reg_of[nb] != u8::MAX {
                forbidden |= 1u8 << reg_of[nb];
            }
            m &= m - 1;
        }
        // Prefer coalesced hint if available, else lowest free color in 0..NUM_REGS.
        let hint = hints[s];
        if hint < NUM_REGS as u8 && (forbidden & (1u8 << hint)) == 0 {
            reg_of[s] = hint;
        } else {
            let mut chosen = u8::MAX;
            for r in 0..NUM_REGS as u8 {
                if (forbidden & (1u8 << r)) == 0 {
                    chosen = r;
                    break;
                }
            }
            if chosen == u8::MAX {
                return None;
            }
            reg_of[s] = chosen;
        }
    }

    let mmbin = |pc: usize| {
        matches!(
            Instruction(code[pc]).opcode(),
            Some(OpCode::Mmbin | OpCode::Mmbini | OpCode::Mmbink)
        )
    };
    let charge = block_charges(&decoded, &mmbin);

    let ret_pc_ptr = (code.as_ptr() as u64).wrapping_add(u64::from(ret_pc) * 4);

    Some(PureRecPlan {
        numparams,
        n_int_params: n_int as u8,
        int_params,
        self_src,
        ret_pc,
        ret_slot,
        ret_pc_ptr,
        reg_of,
        ops: decoded,
        live_out,
        charge,
    })
}

/// The exact instruction count of the native routine: the charge per basic block of the (forward-jumping) bytecode, at the block's first
/// PC. A block costs one per instruction the interpreter fetches in it (not the `MMBIN*` behind an integer operation, not the `JMP` of a
/// comparison: not fetched when taken, skipped when not). A block without a call that ends in a comparison whose successors have no other
/// predecessor charges nothing itself: both successors charge its cost with theirs, so a path charges as few times as possible.
fn block_charges(ops: &[Option<DecodedOp>], mmbin: &dyn Fn(usize) -> bool) -> Vec<u32> {
    let n = ops.len();
    let mut leader = vec![false; n];
    leader[0] = true;
    for (pc, op) in ops.iter().enumerate() {
        match *op {
            Some(DecodedOp::Jmp { target }) => leader[target] = true,
            Some(DecodedOp::CmpReg { target, .. } | DecodedOp::CmpImm { target, .. }) => {
                leader[target] = true;
                leader[pc + 2] = true;
            }
            _ => {}
        }
    }
    // (cost, has a call, last instruction) of the block at each leader.
    let block = |start: usize| {
        let (mut cost, mut call, mut pc) = (0u32, false, start);
        loop {
            if let Some(op) = ops[pc] {
                cost += u32::from(!mmbin(pc));
                call |= matches!(op, DecodedOp::Call { .. });
                if matches!(
                    op,
                    DecodedOp::Jmp { .. }
                        | DecodedOp::CmpReg { .. }
                        | DecodedOp::CmpImm { .. }
                        | DecodedOp::Tailcall { .. }
                        | DecodedOp::Return { .. }
                ) {
                    break;
                }
            }
            if pc + 1 >= n || leader[pc + 1] {
                break;
            }
            pc += 1;
        }
        (cost, call, pc)
    };
    let succ = |last: usize| -> [Option<usize>; 2] {
        match ops[last] {
            Some(DecodedOp::Jmp { target }) => [Some(target), None],
            Some(DecodedOp::CmpReg { target, .. } | DecodedOp::CmpImm { target, .. }) => {
                [Some(last + 2), Some(target)]
            }
            Some(DecodedOp::Tailcall { .. } | DecodedOp::Return { .. }) | None => [None, None],
            Some(_) => [(last + 1 < n).then_some(last + 1), None],
        }
    };
    let mut preds = vec![0u32; n];
    for pc in (0..n).filter(|&pc| leader[pc] && ops[pc].is_some()) {
        for s in succ(block(pc).2).into_iter().flatten() {
            preds[s] += 1;
        }
    }
    let mut charge = vec![0u32; n];
    for pc in 0..n {
        if !leader[pc] || ops[pc].is_none() {
            continue;
        }
        let (cost, call, last) = block(pc);
        let total = charge[pc] + cost;
        let cmp = matches!(
            ops[last],
            Some(DecodedOp::CmpReg { .. } | DecodedOp::CmpImm { .. })
        );
        let s = succ(last);
        if cmp && !call && s.iter().flatten().all(|&s| preds[s] == 1) && s[0] != s[1] {
            charge[pc] = 0;
            for s in s.into_iter().flatten() {
                charge[s] += total;
            }
        } else {
            charge[pc] = total;
        }
    }
    charge
}

/// Parallel move of `srcs[0..k]` into `V0..V{k-1}` using `V7` as cycle-break scratch.
fn emit_parallel_args(out: &mut Vec<Op>, srcs: &[V]) {
    let k = srcs.len();
    let mut cur: [Option<V>; 3] = [None; 3];
    for i in 0..k {
        if srcs[i] != i as V {
            cur[i] = Some(srcs[i]);
        }
    }
    loop {
        if let Some(i) =
            (0..k).find(|&i| cur[i].is_some() && !(0..k).any(|j| j != i && cur[j] == Some(i as V)))
        {
            let s = cur[i].take().unwrap();
            out.push(Op::MovR(i as V, s));
            continue;
        }
        if let Some(i) = (0..k).find(|&i| cur[i].is_some()) {
            out.push(Op::MovR(7, i as V));
            for c in cur.iter_mut().take(k) {
                if *c == Some(i as V) {
                    *c = Some(7);
                }
            }
            continue;
        }
        break;
    }
}

fn emit_bin_imm(out: &mut Vec<Op>, op: BinOp, dst: V, src: V, imm: i64) {
    if dst != src {
        if matches!(op, BinOp::Add) {
            if let Ok(im32) = i32::try_from(imm) {
                out.push(Op::Lea(
                    dst,
                    M {
                        base: Base::Reg(src),
                        off: im32,
                    },
                ));
                return;
            }
        }
        out.push(Op::MovR(dst, src));
    }
    if let Ok(im32) = i32::try_from(imm) {
        let s = Src::Imm(im32);
        match op {
            BinOp::Add => out.push(Op::Add(dst, s)),
            BinOp::Sub => out.push(Op::Sub(dst, s)),
            BinOp::Mul => out.push(Op::Mul(dst, s)),
            BinOp::Band => out.push(Op::And(dst, s)),
            BinOp::Bor => out.push(Op::Or(dst, s)),
            BinOp::Bxor => out.push(Op::Xor(dst, s)),
        }
    } else {
        out.push(Op::Mov(7, imm as u64));
        let s = Src::V(7);
        match op {
            BinOp::Add => out.push(Op::Add(dst, s)),
            BinOp::Sub => out.push(Op::Sub(dst, s)),
            BinOp::Mul => out.push(Op::Mul(dst, s)),
            BinOp::Band => out.push(Op::And(dst, s)),
            BinOp::Bor => out.push(Op::Or(dst, s)),
            BinOp::Bxor => out.push(Op::Xor(dst, s)),
        }
    }
}

fn emit_bin_reg(out: &mut Vec<Op>, op: BinOp, dst: V, lhs: V, rhs: V) {
    let apply = |out: &mut Vec<Op>, d: V, s: V| match op {
        BinOp::Add => out.push(Op::Add(d, Src::V(s))),
        BinOp::Sub => out.push(Op::Sub(d, Src::V(s))),
        BinOp::Mul => out.push(Op::Mul(d, Src::V(s))),
        BinOp::Band => out.push(Op::And(d, Src::V(s))),
        BinOp::Bor => out.push(Op::Or(d, Src::V(s))),
        BinOp::Bxor => out.push(Op::Xor(d, Src::V(s))),
    };
    if dst == lhs {
        apply(out, dst, rhs);
    } else if dst == rhs && !matches!(op, BinOp::Sub) {
        // Commutative: dst = rhs op lhs.
        apply(out, dst, lhs);
    } else if dst == rhs {
        // Non-commutative Sub with dst == rhs: save rhs in V7.
        out.push(Op::MovR(7, rhs));
        out.push(Op::MovR(dst, lhs));
        out.push(Op::Sub(dst, Src::V(7)));
    } else {
        out.push(Op::MovR(dst, lhs));
        apply(out, dst, rhs);
    }
}

/// Emit the entry wrapper AND out-of-line native routine for `plan`.
///
/// The wrapper checks hooks, interrupt flag, integer parameter tags, and self-upvalue identity,
/// calls the native routine, commits budget + return slot + `ci.savedpc` + `Op::Ret(Continue)`
/// on success, or restores `budget_reg` and jumps to `fallback` on any failure/bailout.
pub fn emit_wrapper_and_body(
    plan: &PureRecPlan,
    alloc_label: &mut impl FnMut() -> L,
    out: &mut Vec<Op>,
    fallback: L,
    budget_reg: Option<V>,
    poll_off: Option<i32>,
    interrupt_addr: u64,
    iter_slot_m: Option<M>,
    lcf_tag: u8,
    exact: bool,
) {
    let fn_label = alloc_label();
    let bail_label = alloc_label();
    let restore_budget_fallback = alloc_label();
    let mut unwind_labels: [Option<L>; NUM_REGS + 1] = [None; NUM_REGS + 1];

    // ---- 1. Entry guards (all V0..V4, V7, V8 free; V5 may hold budget_reg) ----
    // Hookmask must be 0.
    out.push(Op::BrM {
        cc: Cc::Ne,
        w: W::B1,
        m: M {
            base: Base::Thread,
            off: thr::HOOKMASK as i32,
        },
        imm: 0,
        to: fallback,
    });
    // Interrupt flag must be 0.
    if let Some(off) = poll_off {
        out.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: M {
                base: Base::Cnt,
                off,
            },
            imm: 0,
            to: fallback,
        });
    } else if interrupt_addr != 0 {
        out.push(Op::Mov(0, interrupt_addr));
        out.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: M {
                base: Base::Reg(0),
                off: 0,
            },
            imm: 0,
            to: fallback,
        });
    }
    // Check all integer parameters are integers (`LUA_VNUMINT`).
    let int_tag_i32 = i32::from(LUA_VNUMINT as i8);
    let n_int = usize::from(plan.n_int_params);
    for &p in &plan.int_params[..n_int] {
        out.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: M {
                base: Base::Frame,
                off: i32::from(p) * 16,
            },
            imm: int_tag_i32,
            to: fallback,
        });
    }
    // Check self-reference points to the running closure (`R[FUNC_SLOT] = Frame[-16]`).
    out.push(Op::Ld {
        dst: 0,
        w: W::B8,
        m: M {
            base: Base::Frame,
            off: -8,
        },
    });
    match plan.self_src {
        SelfSource::Upval(uv) => {
            out.push(Op::Ld {
                dst: 1,
                w: W::B8,
                m: M {
                    base: Base::Reg(0),
                    off: lclosure::UPVALS as i32 + 8 * i32::from(uv),
                },
            });
            out.push(Op::Ld {
                dst: 1,
                w: W::B8,
                m: M {
                    base: Base::Reg(1),
                    off: upval::V as i32,
                },
            });
            out.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: M {
                    base: Base::Reg(1),
                    off: 0,
                },
                imm: i32::from(lcf_tag as i8),
                to: fallback,
            });
            out.push(Op::BrMR {
                cc: Cc::Ne,
                m: M {
                    base: Base::Reg(1),
                    off: 8,
                },
                src: 0,
                to: fallback,
            });
        }
        SelfSource::Param(sp) => {
            out.push(Op::BrM {
                cc: Cc::Ne,
                w: W::B1,
                m: M {
                    base: Base::Frame,
                    off: i32::from(sp) * 16,
                },
                imm: i32::from(lcf_tag as i8),
                to: fallback,
            });
            out.push(Op::BrMR {
                cc: Cc::Ne,
                m: M {
                    base: Base::Frame,
                    off: i32::from(sp) * 16 + 8,
                },
                src: 0,
                to: fallback,
            });
        }
    }

    // ---- 2. Load arguments, check non-trivial work threshold, load budget (V5) & depth (V6) ----
    for (i, &p) in plan.int_params[..n_int].iter().enumerate() {
        out.push(Op::Ld {
            dst: i as V,
            w: W::B8,
            m: M {
                base: Base::Frame,
                off: i32::from(p) * 16 + 8,
            },
        });
    }
    // For single-argument recursions (e.g. `fib(n)`), tiny inputs (`n < 8`) are cheaper to keep
    // in-trace than paying a `JitExit::Continue` return bounce per call.
    if plan.n_int_params == 1 {
        out.push(Op::Br {
            cc: Cc::Lt,
            a: 0,
            b: Src::Imm(8),
            to: fallback,
        });
    }
    if budget_reg != Some(5) {
        out.push(Op::Ld {
            dst: 5,
            w: W::B4,
            m: M {
                base: Base::Cnt,
                off: 0,
            },
        });
    }
    out.push(Op::Mov(6, MAX_NATIVE_DEPTH));
    out.push(Op::NCall(fn_label));

    // If V5 < 0, native routine bailed out with zero side effects: restore budget_reg and fallback.
    out.push(Op::Br {
        cc: Cc::Lt,
        a: 5,
        b: Src::Imm(0),
        to: restore_budget_fallback,
    });

    // ---- 3. Success! Commit budget, result value, ci.savedpc, and return to interpreter ----
    // (the outermost `RETURN` is executed by the interpreter, which counts it)
    if exact {
        out.push(Op::Add(5, Src::Imm(1)));
    }
    out.push(Op::St {
        w: W::B4,
        m: M {
            base: Base::Cnt,
            off: 0,
        },
        src: Src::V(5),
    });
    if let Some(m) = iter_slot_m {
        out.push(Op::Ld {
            dst: 0,
            w: W::B8,
            m,
        });
        out.push(Op::Add(0, Src::Imm(1)));
        out.push(Op::St {
            w: W::B8,
            m,
            src: Src::V(0),
        });
    }
    let ret_off = i32::from(plan.ret_slot) * 16;
    out.push(Op::St {
        w: W::B1,
        m: M {
            base: Base::Frame,
            off: ret_off,
        },
        src: Src::Imm(i32::from(LUA_VNUMINT)),
    });
    out.push(Op::St {
        w: W::B8,
        m: M {
            base: Base::Frame,
            off: ret_off + 8,
        },
        src: Src::V(7),
    });
    out.push(Op::Mov(0, plan.ret_pc_ptr));
    out.push(Op::St {
        w: W::B8,
        m: M {
            base: Base::Ci,
            off: ci::SAVEDPC as i32,
        },
        src: Src::V(0),
    });
    out.push(Op::Ret(rn_core::jit_hooks::JitExit::Continue as u32));

    // ---- 4. Native recursive subroutine body (jumped over by fallback path) ----
    out.push(Op::Pad(16));
    out.push(Op::Bind(fn_label));
    if !exact {
        // Single budget charge per call / tailcall entry.
        out.push(Op::SubJl {
            d: 5,
            imm: 4,
            to: bail_label,
        });
    }
    let n = plan.ops.len();
    let mut pc_labels: Vec<Option<L>> = vec![None; n];
    // Pre-allocate labels for jump targets.
    for op in plan.ops.iter().flatten() {
        match *op {
            DecodedOp::Jmp { target }
            | DecodedOp::CmpReg { target, .. }
            | DecodedOp::CmpImm { target, .. }
                if pc_labels[target].is_none() =>
            {
                pc_labels[target] = Some(alloc_label());
            }
            _ => {}
        }
    }

    let mut pc = 0usize;
    while pc < n {
        if let Some(l) = pc_labels[pc] {
            out.push(Op::Bind(l));
        }
        // The budget: the exact count of the block that starts here (every path to a call charges before it, so the recursion is
        // bounded by the budget).
        if exact && plan.charge[pc] != 0 {
            out.push(Op::SubJl {
                d: 5,
                imm: plan.charge[pc] as i32,
                to: bail_label,
            });
        }
        let Some(op) = plan.ops[pc] else {
            pc += 1;
            continue;
        };
        let r = |slot: u8| -> V { plan.reg_of[usize::from(slot)] };
        match op {
            DecodedOp::Nop => {}
            DecodedOp::Move { a, b } => {
                let (ra, rb) = (r(a), r(b));
                if ra != u8::MAX && ra != rb {
                    out.push(Op::MovR(ra, rb));
                }
            }
            DecodedOp::Loadi { a, imm } => {
                let ra = r(a);
                if ra != u8::MAX {
                    out.push(Op::Mov(ra, imm as u64));
                }
            }
            DecodedOp::Addi { a, b, sc } => {
                let ra = r(a);
                if ra != u8::MAX {
                    emit_bin_imm(out, BinOp::Add, ra, r(b), i64::from(sc));
                }
            }
            DecodedOp::Bin { op: bop, a, b, c } => {
                let ra = r(a);
                if ra != u8::MAX {
                    emit_bin_reg(out, bop, ra, r(b), r(c));
                }
            }
            DecodedOp::BinK { op: bop, a, b, imm } => {
                let ra = r(a);
                if ra != u8::MAX {
                    emit_bin_imm(out, bop, ra, r(b), imm);
                }
            }
            DecodedOp::Unm { a, b } => {
                let (ra, rb) = (r(a), r(b));
                if ra != u8::MAX {
                    if ra != rb {
                        out.push(Op::MovR(ra, rb));
                    }
                    out.push(Op::Neg(ra));
                }
            }
            DecodedOp::Bnot { a, b } => {
                let (ra, rb) = (r(a), r(b));
                if ra != u8::MAX {
                    if ra != rb {
                        out.push(Op::MovR(ra, rb));
                    }
                    out.push(Op::Not(ra));
                }
            }
            DecodedOp::Jmp { target } => {
                out.push(Op::Jmp(pc_labels[target].unwrap()));
            }
            DecodedOp::CmpReg { cc, a, b, target } => {
                out.push(Op::Br {
                    cc,
                    a: r(a),
                    b: Src::V(r(b)),
                    to: pc_labels[target].unwrap(),
                });
            }
            DecodedOp::CmpImm { cc, a, imm, target } => {
                let to = pc_labels[target].unwrap();
                if let Ok(im32) = i32::try_from(imm) {
                    out.push(Op::Br {
                        cc,
                        a: r(a),
                        b: Src::Imm(im32),
                        to,
                    });
                } else {
                    out.push(Op::Mov(7, imm as u64));
                    out.push(Op::Br {
                        cc,
                        a: r(a),
                        b: Src::V(7),
                        to,
                    });
                }
            }
            DecodedOp::Call { a } => {
                // Depth check before pushing anything (SubJl decrements V6 and bails if < 0).
                out.push(Op::SubJl {
                    d: 6,
                    imm: 1,
                    to: bail_label,
                });

                // Collect unique registers of slots < a that remain live after the call.
                let live_after = plan.live_out[pc] & ((1u16 << a) - 1);
                let mut save_regs: [V; NUM_REGS] = [0; NUM_REGS];
                let mut nsave = 0usize;
                let mut seen_reg = 0u8;
                let mut m = live_after;
                while m != 0 {
                    let s = m.trailing_zeros() as usize;
                    let rv = plan.reg_of[s];
                    if (seen_reg & (1u8 << rv)) == 0 {
                        seen_reg |= 1u8 << rv;
                        save_regs[nsave] = rv;
                        nsave += 1;
                    }
                    m &= m - 1;
                }
                for &rv in save_regs.iter().take(nsave) {
                    out.push(Op::Push(rv));
                }

                let mut arg_srcs = [0u8; 3];
                for (i, &p) in plan.int_params[..n_int].iter().enumerate() {
                    arg_srcs[i] = r(a + 1 + p);
                }
                emit_parallel_args(out, &arg_srcs[..n_int]);

                out.push(Op::NCall(fn_label));

                // Check bailout (`V5 < 0`).
                let unw = *unwind_labels[nsave].get_or_insert_with(&mut *alloc_label);
                out.push(Op::Br {
                    cc: Cc::Lt,
                    a: 5,
                    b: Src::Imm(0),
                    to: unw,
                });

                out.push(Op::Add(6, Src::Imm(1)));
                for &rv in save_regs.iter().take(nsave).rev() {
                    out.push(Op::Pop(rv));
                }

                // Peephole: `CALL a` -> commutative `Bin { op, dst, lhs, rhs }` (using `a`) -> `Return { dst }`
                // avoids moving V7 -> r(a) -> r(dst) -> V7!
                let mut fused_ret = false;
                if pc + 1 < n && pc_labels[pc + 1].is_none() {
                    if let Some(DecodedOp::Bin {
                        op: bop,
                        a: dst,
                        b: lhs,
                        c: rhs,
                    }) = plan.ops[pc + 1]
                    {
                        let comm = !matches!(bop, BinOp::Sub);
                        let uses_res = (lhs == a && rhs != a) || (rhs == a && lhs != a);
                        if comm && uses_res {
                            let other = if lhs == a { rhs } else { lhs };
                            // Skip optional MMBIN Nop between Bin and Return.
                            let mut ret_idx = pc + 2;
                            while ret_idx < n
                                && pc_labels[ret_idx].is_none()
                                && matches!(plan.ops[ret_idx], Some(DecodedOp::Nop))
                            {
                                ret_idx += 1;
                            }
                            if ret_idx < n && pc_labels[ret_idx].is_none() {
                                if let Some(DecodedOp::Return { a: ra }) = plan.ops[ret_idx] {
                                    if ra == dst {
                                        let ro = r(other);
                                        match bop {
                                            BinOp::Add => out.push(Op::Add(7, Src::V(ro))),
                                            BinOp::Mul => out.push(Op::Mul(7, Src::V(ro))),
                                            BinOp::Band => out.push(Op::And(7, Src::V(ro))),
                                            BinOp::Bor => out.push(Op::Or(7, Src::V(ro))),
                                            BinOp::Bxor => out.push(Op::Xor(7, Src::V(ro))),
                                            BinOp::Sub => unreachable!(),
                                        }
                                        out.push(Op::NRet);
                                        pc = ret_idx + 1;
                                        fused_ret = true;
                                    }
                                }
                            }
                        }
                    }
                }
                if fused_ret {
                    continue;
                }

                // Move result from V7 into slot `a`'s register (only if slot `a` is live after).
                if (plan.live_out[pc] & (1u16 << a)) != 0 {
                    let ra = r(a);
                    out.push(Op::MovR(ra, 7));
                }
            }
            DecodedOp::Tailcall { a } => {
                let mut arg_srcs = [0u8; 3];
                for (i, &p) in plan.int_params[..n_int].iter().enumerate() {
                    arg_srcs[i] = r(a + 1 + p);
                }
                emit_parallel_args(out, &arg_srcs[..n_int]);
                out.push(Op::Jmp(fn_label));
            }
            DecodedOp::Return { a } => {
                out.push(Op::MovR(7, r(a)));
                out.push(Op::NRet);
            }
        }
        pc += 1;
    }

    // ---- 5. Bailout & unwind stubs ----
    out.push(Op::Bind(bail_label));
    out.push(Op::Mov(5, u64::MAX));
    out.push(Op::NRet);
    for (k, lab) in unwind_labels.iter().enumerate() {
        if let Some(l) = *lab {
            out.push(Op::Bind(l));
            if k > 0 {
                out.push(Op::AddSp((k as i32) * 8));
            }
            out.push(Op::NRet);
        }
    }

    // ---- 6. Restore budget_reg before falling through to normal trace body ----
    out.push(Op::Bind(restore_budget_fallback));
    if let Some(br) = budget_reg {
        out.push(Op::Ld {
            dst: br,
            w: W::B4,
            m: M {
                base: Base::Cnt,
                off: 0,
            },
        });
    }
    out.push(Op::Bind(fallback));
}
