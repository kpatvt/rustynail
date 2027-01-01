//! 2×4-wide AVX2 outer-loop SIMD for pure escape-time quadratic recurrence loops.
//!
//! When a root trace installs at a counted inner escape-time loop (`for _ = 1, K`) nested inside
//! an outer counted integer loop (`for x = ..., step 1`) that packs 1 result bit per outer
//! iteration (`bits = (bits << 1) | bit; nbits = nbits + 1; if nbits == M { ... }`), this module
//! verifies the exact bytecode shape and emits a 7-pixel (4 + 3 interleaved in 16 YMM registers)
//! AVX2 batch fast path right after the trace's entry checks.
//!
//! Because all 4+3 lanes execute the exact IEEE-754 operations in exact left-to-right order and
//! track escape monotonically via `alive &= vmovmskpd(vcmppd(sum, thresh, _CMP_LE_OQ))`, results
//! are 100% IEEE-754 bit-exact with zero scalar fallback on mixed escapes. After committing the
//! first 7 pixels into `(bits, nbits, outer_cnt, outer_idx, Cr)` and running `vzeroupper`,
//! execution falls straight through to the trace's normal scalar loop for the 8th pixel (which
//! triggers any `nbits == M` flush and side-trace link natively).

use crate::ir::{Base, Cc, FOp, Op, Src, L, M, V, W};
use rn_core::func::Proto;
use rn_core::instruction::Instruction;
use rn_core::jit_hooks::thread as thr;
use rn_core::value::{LUA_VNUMFLT, LUA_VNUMINT};
use rn_core::ver::active::OpCode;

/// Verified plan for a 2×4-wide AVX2 outer-loop escape-time batch.
#[derive(Clone, Debug)]
pub struct OuterSimdPlan {
    pub outer_base: u16,
    pub inner_base: u16,
    pub inner_trips: i32,
    pub cr_slot: u16,
    pub ci_slot: u16,
    pub scale_slot: u16,
    pub cr_sub_off: bool,
    pub cr_off: f64,
    pub bit_slot: u16,
    pub zr_slot: u16,
    pub zi_slot: u16,
    pub zr2_slot: u16,
    pub zi2_slot: u16,
    pub c_mul: f64,
    pub thresh: f64,
    /// `true` for `sum > thresh` (`_CMP_LE_OQ` keeps alive), `false` for `sum >= thresh` (`_CMP_LT_OS`).
    pub strict_gt: bool,
    pub bits_slot: u16,
    pub nbits_slot: u16,
    pub flush_n: i32,
    /// Instructions the interpreter fetches per pixel outside the inner loop (the outer body before it, and the bit packing).
    pub pixel_cost: i32,
    /// Instructions per inner iteration that does not escape (the body and its `FORLOOP`); an escaping one costs one more.
    pub iter_cost: i32,
}

#[cfg(rustynail_lua54)]
const CNT_OFF: u16 = 1;
#[cfg(rustynail_lua54)]
const STEP_OFF: u16 = 2;
#[cfg(rustynail_lua54)]
const IDX_OFF: u16 = 3;

#[cfg(not(rustynail_lua54))]
const CNT_OFF: u16 = 0;
#[cfg(not(rustynail_lua54))]
const STEP_OFF: u16 = 1;
#[cfg(not(rustynail_lua54))]
const IDX_OFF: u16 = 2;

fn is_mmbin(op: OpCode) -> bool {
    matches!(op, OpCode::Mmbin | OpCode::Mmbini | OpCode::Mmbink)
}

fn next_real(code: &[u32], mut pc: usize, end: usize) -> Option<(usize, Instruction, OpCode)> {
    while pc < end {
        let ins = Instruction(code[pc]);
        let op = ins.opcode()?;
        if !is_mmbin(op) {
            return Some((pc, ins, op));
        }
        pc += 1;
    }
    None
}

/// The instructions of the straight-line range `[from, to)` the interpreter fetches.
fn fetched(code: &[u32], from: usize, to: usize) -> i32 {
    code[from..to]
        .iter()
        .filter(|&&i| !Instruction(i).opcode().is_some_and(is_mmbin))
        .count() as i32
}

/// The bias of the inner iteration counter: `7 * inner_trips` (at most 14000) stays below it.
const BIAS_BITS: u8 = 20;
const BIAS: i32 = 1 << BIAS_BITS;

fn k_as_f64(proto: &Proto, idx: usize) -> Option<f64> {
    let v = proto.k().get(idx)?;
    if let Some(f) = v.as_float() {
        Some(f)
    } else {
        v.as_int().map(|i| i as f64)
    }
}

/// Analyze `proto` for an enclosing outer bit-packing loop around the inner loop at `inner_head_pc`.
pub fn analyze(proto: &Proto, inner_head_pc: u32) -> Option<OuterSimdPlan> {
    let code = proto.code();
    let n = code.len();
    let inner_head = inner_head_pc as usize;
    if inner_head == 0 || inner_head >= n {
        return None;
    }

    // 1. Inner loop must start with `FORPREP` at `inner_head - 1`.
    let inner_prep_pc = inner_head - 1;
    let inner_prep = Instruction(code[inner_prep_pc]);
    if inner_prep.opcode()? != OpCode::Forprep {
        return None;
    }
    let inner_base = inner_prep.a() as u16;
    let inner_forloop = inner_head + inner_prep.bx() as usize;
    if inner_forloop + 4 >= n {
        return None;
    }
    let inner_fl = Instruction(code[inner_forloop]);
    if inner_fl.opcode()? != OpCode::Forloop || inner_fl.a() as u16 != inner_base {
        return None;
    }

    // 2. Find the immediately enclosing outer `FORPREP .. FORLOOP`.
    let mut outer_found = None;
    for pc in (0..inner_prep_pc).rev() {
        let ins = Instruction(code[pc]);
        if ins.opcode() == Some(OpCode::Forprep) {
            let fl = pc + 1 + ins.bx() as usize;
            if fl > inner_forloop && fl < n {
                let fl_ins = Instruction(code[fl]);
                if fl_ins.opcode() == Some(OpCode::Forloop) && fl_ins.a() == ins.a() {
                    outer_found = Some((pc, ins.a() as u16, fl));
                    break;
                }
            }
        }
    }
    let (outer_prep_pc, outer_base, outer_forloop) = outer_found?;
    let outer_head = outer_prep_pc + 1;
    let outer_idx = outer_base + IDX_OFF;

    // 3. Parse outer pre-inner setup (`outer_head .. inner_prep_pc`):
    //    `Cr = x * scale +/- off`, `bit = 1`, `Zr=Zi=Zr2=Zi2=0.0`, `inner_base = (init, lim, 1)`.
    let mut pc = outer_head;
    let (p1, ins1, op1) = next_real(code, pc, inner_prep_pc)?;
    if op1 != OpCode::Mul {
        return None;
    }
    let cr_slot = ins1.a() as u16;
    let scale_slot = if ins1.b() as u16 == outer_idx {
        ins1.c() as u16
    } else if ins1.c() as u16 == outer_idx {
        ins1.b() as u16
    } else {
        return None;
    };
    pc = p1 + 1;

    let (p2, ins2, op2) = next_real(code, pc, inner_prep_pc)?;
    let (cr_sub_off, cr_off) = match op2 {
        OpCode::Subk if ins2.a() as u16 == cr_slot && ins2.b() as u16 == cr_slot => {
            (true, k_as_f64(proto, ins2.c() as usize)?)
        }
        OpCode::Addk if ins2.a() as u16 == cr_slot && ins2.b() as u16 == cr_slot => {
            (false, k_as_f64(proto, ins2.c() as usize)?)
        }
        _ => return None,
    };
    pc = p2 + 1;

    let mut bit_slot: Option<u16> = None;
    let mut zero_floats: Vec<u16> = Vec::new();
    let mut inner_init: Option<i32> = None;
    let mut inner_lim: Option<i32> = None;
    let mut inner_step: Option<i32> = None;

    while let Some((p, ins, op)) = next_real(code, pc, inner_prep_pc) {
        let a = ins.a() as u16;
        match op {
            OpCode::Loadi => {
                let v = ins.sbx();
                if a == inner_base {
                    inner_init = Some(v);
                } else if a == inner_base + 1 {
                    inner_lim = Some(v);
                } else if a == inner_base + 2 {
                    inner_step = Some(v);
                } else if v == 1 && bit_slot.is_none() {
                    bit_slot = Some(a);
                } else {
                    return None;
                }
            }
            OpCode::Loadf if ins.sbx() == 0 => {
                zero_floats.push(a);
            }
            _ => return None,
        }
        pc = p + 1;
    }

    let bit_slot = bit_slot?;
    let (init_k, lim_k, step_k) = (inner_init?, inner_lim?, inner_step?);
    if step_k != 1 || lim_k < init_k {
        return None;
    }
    let inner_trips = lim_k - init_k + 1;
    if !(8..=2000).contains(&inner_trips) {
        return None;
    }
    if zero_floats.len() != 4 {
        return None;
    }

    // 4. Parse inner loop body (`inner_head .. inner_forloop`):
    //    `tmp = c_mul * Zr; tmp = tmp * Zi; Zi = tmp + Ci;`
    //    `tmp = Zr2 - Zi2; Zr = tmp + Cr;`
    //    `Zi2 = Zi * Zi; Zr2 = Zr * Zr;`
    //    `tmp = Zi2 + Zr2; if tmp > thresh then bit = 0; break end`
    let mut ip = inner_head;
    // Step 4a: `tmp = c_mul * Zr`
    let (p, ins, op) = next_real(code, ip, inner_forloop)?;
    if op != OpCode::Mulk {
        return None;
    }
    let tmp_slot = ins.a() as u16;
    let zr_slot = ins.b() as u16;
    let c_mul = k_as_f64(proto, ins.c() as usize)?;
    if !zero_floats.contains(&zr_slot) {
        return None;
    }
    ip = p + 1;

    // Step 4b: `tmp = tmp * Zi`
    let (p, ins, op) = next_real(code, ip, inner_forloop)?;
    if op != OpCode::Mul || ins.a() as u16 != tmp_slot {
        return None;
    }
    let zi_slot = if ins.b() as u16 == tmp_slot {
        ins.c() as u16
    } else if ins.c() as u16 == tmp_slot {
        ins.b() as u16
    } else {
        return None;
    };
    if zi_slot == zr_slot || !zero_floats.contains(&zi_slot) {
        return None;
    }
    ip = p + 1;

    // Step 4c: `Zi = tmp + Ci`
    let (p, ins, op) = next_real(code, ip, inner_forloop)?;
    if op != OpCode::Add || ins.a() as u16 != zi_slot {
        return None;
    }
    let ci_slot = if ins.b() as u16 == tmp_slot {
        ins.c() as u16
    } else if ins.c() as u16 == tmp_slot {
        ins.b() as u16
    } else {
        return None;
    };
    ip = p + 1;

    // Step 4d: `tmp = Zr2 - Zi2`
    let (p, ins, op) = next_real(code, ip, inner_forloop)?;
    if op != OpCode::Sub || ins.a() as u16 != tmp_slot {
        return None;
    }
    let zr2_slot = ins.b() as u16;
    let zi2_slot = ins.c() as u16;
    if !zero_floats.contains(&zr2_slot)
        || !zero_floats.contains(&zi2_slot)
        || zr2_slot == zi2_slot
        || zr2_slot == zr_slot
        || zr2_slot == zi_slot
        || zi2_slot == zr_slot
        || zi2_slot == zi_slot
    {
        return None;
    }
    ip = p + 1;

    // Step 4e: `Zr = tmp + Cr`
    let (p, ins, op) = next_real(code, ip, inner_forloop)?;
    if op != OpCode::Add || ins.a() as u16 != zr_slot {
        return None;
    }
    let ok_cr = (ins.b() as u16 == tmp_slot && ins.c() as u16 == cr_slot)
        || (ins.c() as u16 == tmp_slot && ins.b() as u16 == cr_slot);
    if !ok_cr {
        return None;
    }
    ip = p + 1;

    // Step 4f: `Zi2 = Zi * Zi` and `Zr2 = Zr * Zr` (either order)
    let mut saw_zi2 = false;
    let mut saw_zr2 = false;
    for _ in 0..2 {
        let (p, ins, op) = next_real(code, ip, inner_forloop)?;
        if op != OpCode::Mul {
            return None;
        }
        let a = ins.a() as u16;
        if a == zi2_slot && ins.b() as u16 == zi_slot && ins.c() as u16 == zi_slot && !saw_zi2 {
            saw_zi2 = true;
        } else if a == zr2_slot
            && ins.b() as u16 == zr_slot
            && ins.c() as u16 == zr_slot
            && !saw_zr2
        {
            saw_zr2 = true;
        } else {
            return None;
        }
        ip = p + 1;
    }

    // Step 4g: `tmp = Zi2 + Zr2`
    let (p, ins, op) = next_real(code, ip, inner_forloop)?;
    if op != OpCode::Add || ins.a() as u16 != tmp_slot {
        return None;
    }
    let ok_sum = (ins.b() as u16 == zi2_slot && ins.c() as u16 == zr2_slot)
        || (ins.b() as u16 == zr2_slot && ins.c() as u16 == zi2_slot);
    if !ok_sum {
        return None;
    }
    ip = p + 1;

    // Step 4h: `if tmp > thresh then bit = 0; break end`
    let (p, ins, op) = next_real(code, ip, inner_forloop)?;
    if ins.a() as u16 != tmp_slot || ins.k() != 0 {
        return None;
    }
    let (strict_gt, thresh) = match op {
        OpCode::Gti => (true, f64::from(ins.sb())),
        OpCode::Gei => (false, f64::from(ins.sb())),
        _ => return None,
    };
    let jmp_pc = p + 1;
    let jmp = Instruction(code[jmp_pc]);
    if jmp.opcode()? != OpCode::Jmp {
        return None;
    }
    let skip_target = jmp_pc + 1 + jmp.sj() as usize;
    if skip_target != inner_forloop {
        return None;
    }
    // Inside escape branch: `LOADI bit_slot, 0; JMP -> inner_forloop + 1` (optional trailing CLOSE).
    let (p_set, ins_set, op_set) = next_real(code, jmp_pc + 1, inner_forloop)?;
    if op_set != OpCode::Loadi || ins_set.a() as u16 != bit_slot || ins_set.sbx() != 0 {
        return None;
    }
    let (p_brk, ins_brk, op_brk) = next_real(code, p_set + 1, inner_forloop)?;
    if op_brk != OpCode::Jmp {
        return None;
    }
    let brk_target = p_brk + 1 + ins_brk.sj() as usize;
    if brk_target != inner_forloop + 1 {
        return None;
    }

    // 5. Parse post-inner bit-packing (`inner_forloop + 1 .. outer_forloop`):
    //    `t = bits << 1` (`SHRI t, bits, -1`); `bits = t | bit`; `nbits = nbits + 1`;
    //    `if nbits == flush_n then ... end` (branch jumps directly to `outer_forloop` when `nbits != flush_n`!).
    let mut pp = inner_forloop + 1;
    let (p, ins, op) = next_real(code, pp, outer_forloop)?;
    if op != OpCode::Shri || ins.sc() != -1 {
        return None;
    }
    let shl_tmp = ins.a() as u16;
    let bits_slot = ins.b() as u16;
    pp = p + 1;

    let (p, ins, op) = next_real(code, pp, outer_forloop)?;
    if op != OpCode::Bor || ins.a() as u16 != bits_slot {
        return None;
    }
    let ok_bor = (ins.b() as u16 == shl_tmp && ins.c() as u16 == bit_slot)
        || (ins.c() as u16 == shl_tmp && ins.b() as u16 == bit_slot);
    if !ok_bor {
        return None;
    }
    pp = p + 1;

    let (p, ins, op) = next_real(code, pp, outer_forloop)?;
    if op != OpCode::Addi || ins.a() != ins.b() || ins.sc() != 1 {
        return None;
    }
    let nbits_slot = ins.a() as u16;
    pp = p + 1;

    let (p, ins, op) = next_real(code, pp, outer_forloop)?;
    if op != OpCode::Eqi || ins.a() as u16 != nbits_slot || ins.k() != 0 {
        return None;
    }
    let flush_n = ins.sb();
    if flush_n < 8 || flush_n > 60 {
        return None;
    }
    let eq_jmp_pc = p + 1;
    let eq_jmp = Instruction(code[eq_jmp_pc]);
    if eq_jmp.opcode()? != OpCode::Jmp {
        return None;
    }
    // When `nbits != flush_n`, jumps directly to `outer_forloop` (no other work in the outer loop!).
    if eq_jmp_pc + 1 + eq_jmp.sj() as usize != outer_forloop {
        return None;
    }

    // 6. Verify key slots are all distinct and outer-invariant slots (`scale`, `Ci`) are never
    //    written anywhere inside `outer_head .. outer_forloop`.
    let key_slots = [
        bits_slot, nbits_slot, bit_slot, cr_slot, ci_slot, scale_slot, zr_slot, zi_slot, zr2_slot,
        zi2_slot,
    ];
    for i in 0..key_slots.len() {
        for j in (i + 1)..key_slots.len() {
            if key_slots[i] == key_slots[j] {
                return None;
            }
        }
        if (outer_base..outer_base + IDX_OFF + 1).contains(&key_slots[i])
            || (inner_base..inner_base + IDX_OFF + 1).contains(&key_slots[i])
        {
            return None;
        }
    }

    Some(OuterSimdPlan {
        outer_base,
        inner_base,
        inner_trips,
        cr_slot,
        ci_slot,
        scale_slot,
        cr_sub_off,
        cr_off,
        bit_slot,
        zr_slot,
        zi_slot,
        zr2_slot,
        zi2_slot,
        c_mul,
        thresh,
        strict_gt,
        bits_slot,
        nbits_slot,
        flush_n,
        // (the `JMP` of a comparison is not fetched, `MMBIN*` is skipped)
        pixel_cost: fetched(code, outer_head, inner_prep_pc + 1)
            + fetched(code, inner_forloop + 1, eq_jmp_pc)
            + 1,
        iter_cost: fetched(code, inner_head, jmp_pc) + 1,
    })
}

fn fm(slot: u16, off: i32) -> M {
    M {
        base: Base::Frame,
        off: i32::from(slot) * 16 + off,
    }
}

/// Emit the 2×4-wide AVX2 batch (7 pixels: 4 + 3 interleaved) right after root `entry_checks`.
///
/// On entry: all GPRs `V0..V8` (except `budget_reg`) and all `X0..X15` are free.
/// On exit (both fast path and fallback): falls through to `done` (normal trace body) with
/// `vzeroupper` executed and `budget_reg` valid.
pub fn emit(
    plan: &OuterSimdPlan,
    alloc_label: &mut impl FnMut() -> L,
    out: &mut Vec<Op>,
    budget_reg: Option<V>,
    poll_off: Option<i32>,
    interrupt_addr: u64,
    iter_slot_m: Option<M>,
    exact: bool,
) {
    let done = alloc_label();
    let vloop = alloc_label();
    let vdone = alloc_label();

    let int_tag = i32::from(LUA_VNUMINT as i8);
    let flt_tag = i32::from(LUA_VNUMFLT as i8);
    let outer_cnt = plan.outer_base + CNT_OFF;
    let outer_step = plan.outer_base + STEP_OFF;
    let outer_idx = plan.outer_base + IDX_OFF;
    let inner_cnt = plan.inner_base + CNT_OFF;
    let inner_step = plan.inner_base + STEP_OFF;

    // ---- 1. Cheap guards (fall through to `done` on any mismatch) ----
    // Most common quick reject when `nbits != 0` (e.g. pixel 7): check `nbits == 0` first!
    out.push(Op::BrM {
        cc: Cc::Ne,
        w: W::B1,
        m: fm(plan.nbits_slot, 0),
        imm: int_tag,
        to: done,
    });
    out.push(Op::Ld {
        dst: 0,
        w: W::B8,
        m: fm(plan.nbits_slot, 8),
    });
    out.push(Op::Br {
        cc: Cc::Ne,
        a: 0,
        b: Src::Imm(0),
        to: done,
    });
    // Hookmask == 0 & interrupt == 0.
    out.push(Op::BrM {
        cc: Cc::Ne,
        w: W::B1,
        m: M {
            base: Base::Thread,
            off: thr::HOOKMASK as i32,
        },
        imm: 0,
        to: done,
    });
    if let Some(off) = poll_off {
        out.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: M {
                base: Base::Cnt,
                off,
            },
            imm: 0,
            to: done,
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
            to: done,
        });
    }

    // Check outer loop has >= 7 remaining iterations (`outer_cnt >= 7`) and `outer_step == 1`.
    for &s in &[
        outer_cnt,
        outer_step,
        outer_idx,
        inner_cnt,
        inner_step,
        plan.bits_slot,
        plan.bit_slot,
    ] {
        out.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: fm(s, 0),
            imm: int_tag,
            to: done,
        });
    }
    for &s in &[
        plan.cr_slot,
        plan.ci_slot,
        plan.scale_slot,
        plan.zr_slot,
        plan.zi_slot,
        plan.zr2_slot,
        plan.zi2_slot,
    ] {
        out.push(Op::BrM {
            cc: Cc::Ne,
            w: W::B1,
            m: fm(s, 0),
            imm: flt_tag,
            to: done,
        });
    }
    out.push(Op::Ld {
        dst: 1,
        w: W::B8,
        m: fm(outer_cnt, 8),
    });
    out.push(Op::Br {
        cc: Cc::Ult,
        a: 1,
        b: Src::Imm(7),
        to: done,
    });
    out.push(Op::Ld {
        dst: 0,
        w: W::B8,
        m: fm(outer_step, 8),
    });
    out.push(Op::Br {
        cc: Cc::Ne,
        a: 0,
        b: Src::Imm(1),
        to: done,
    });
    // Check fresh start of inner loop (`inner_cnt == K - 1`, `inner_step == 1`, `bit == 1`, `Zr..Zi2 == 0.0`).
    out.push(Op::Ld {
        dst: 0,
        w: W::B8,
        m: fm(inner_cnt, 8),
    });
    out.push(Op::Br {
        cc: Cc::Ne,
        a: 0,
        b: Src::Imm(plan.inner_trips - 1),
        to: done,
    });
    out.push(Op::Ld {
        dst: 0,
        w: W::B8,
        m: fm(inner_step, 8),
    });
    out.push(Op::Br {
        cc: Cc::Ne,
        a: 0,
        b: Src::Imm(1),
        to: done,
    });
    out.push(Op::Ld {
        dst: 0,
        w: W::B8,
        m: fm(plan.bit_slot, 8),
    });
    out.push(Op::Br {
        cc: Cc::Ne,
        a: 0,
        b: Src::Imm(1),
        to: done,
    });
    // Verify Zr, Zi, Zr2, Zi2 are bitwise +0.0 (zero bits -> exact match with `vxorpd`).
    for &s in &[plan.zr_slot, plan.zi_slot, plan.zr2_slot, plan.zi2_slot] {
        out.push(Op::Ld {
            dst: 0,
            w: W::B8,
            m: fm(s, 8),
        });
        out.push(Op::Br {
            cc: Cc::Ne,
            a: 0,
            b: Src::Imm(0),
            to: done,
        });
    }

    // Budget guard: the batch costs at most this (no pixel escapes, or all in the last iteration) and exactly this minus what the
    // escaped lanes did not run, so the budget never goes negative.
    // Without exact counting the batch is charged this flat estimate.
    let batch_budget = if exact {
        7 * (plan.pixel_cost + plan.inner_trips * plan.iter_cost + 1)
    } else {
        7 * (plan.inner_trips * 10 + 16)
    };
    let bias = if exact { BIAS } else { 0 };
    let breg = if let Some(r) = budget_reg {
        r
    } else {
        out.push(Op::Ld {
            dst: 5,
            w: W::B4,
            m: M {
                base: Base::Cnt,
                off: 0,
            },
        });
        5
    };
    out.push(Op::Br {
        cc: Cc::Lt,
        a: breg,
        b: Src::Imm(batch_budget),
        to: done,
    });

    // ---- 2. Prepare scalar constants BEFORE any 256-bit AVX2 op (zero AVX/SSE transitions) ----
    // V0 = x0, V1 = outer_cnt (already loaded)
    if exact {
        out.push(Op::Ld {
            dst: 0,
            w: W::B8,
            m: fm(outer_idx, 8),
        });
        // Compute scalar Cr for pixel x0 + 7 and store to R[cr_slot] while still in 128-bit SSE state.
        out.push(Op::Mov(7, plan.cr_off.to_bits()));
        out.push(Op::GtoF(11, 7));
        out.push(Op::Mov(7, plan.c_mul.to_bits()));
        out.push(Op::GtoF(14, 7));
        out.push(Op::Mov(7, plan.thresh.to_bits()));
        out.push(Op::GtoF(15, 7));
        let off_op = if plan.cr_sub_off { FOp::Sub } else { FOp::Add };
        out.push(Op::Lea(
            2,
            M {
                base: Base::Reg(0),
                off: 7,
            },
        ));
        out.push(Op::I2Fx(12, 2));
        out.push(Op::FBinM {
            op: FOp::Mul,
            dst: 12,
            m: fm(plan.scale_slot, 8),
        });
        out.push(Op::FBin {
            op: off_op,
            dst: 12,
            src: 11,
        });
        out.push(Op::StF {
            m: fm(plan.cr_slot, 8),
            src: 12,
        });

        // ---- 3. Enter 256-bit AVX2 region: broadcast constants and build 2×4 Cr vectors ----
        out.push(Op::VBroadcastSdM {
            dst: 10,
            m: fm(plan.scale_slot, 8),
        });
        out.push(Op::VBroadcastSd { dst: 11, src: 11 });
        out.push(Op::VBroadcastSdM {
            dst: 13,
            m: fm(plan.ci_slot, 8),
        });
        out.push(Op::VBroadcastSd { dst: 14, src: 14 });
        out.push(Op::VBroadcastSd { dst: 15, src: 15 });

        // Helper: pack [x0+o0, x0+o1, x0+o2, x0+o3] into YMM `dst` (pure VEX ops, clobbers V2, X0, X12).
        let mut build_xvec = |dst: u8, o0: i32, o1: i32, o2: i32, o3: i32| {
            // Low 128-bit lane: [x0 + o0, x0 + o1]
            out.push(Op::Lea(
                2,
                M {
                    base: Base::Reg(0),
                    off: o0,
                },
            ));
            out.push(Op::VCvtSi2Sd { dst, src: 10, g: 2 });
            out.push(Op::Lea(
                2,
                M {
                    base: Base::Reg(0),
                    off: o1,
                },
            ));
            out.push(Op::VCvtSi2Sd {
                dst: 12,
                src: 10,
                g: 2,
            });
            out.push(Op::VUnpckLPd { dst, a: dst, b: 12 });
            // High 128-bit lane: [x0 + o2, x0 + o3]
            out.push(Op::Lea(
                2,
                M {
                    base: Base::Reg(0),
                    off: o2,
                },
            ));
            out.push(Op::VCvtSi2Sd {
                dst: 0,
                src: 10,
                g: 2,
            });
            out.push(Op::Lea(
                2,
                M {
                    base: Base::Reg(0),
                    off: o3,
                },
            ));
            out.push(Op::VCvtSi2Sd {
                dst: 12,
                src: 10,
                g: 2,
            });
            out.push(Op::VUnpckLPd {
                dst: 0,
                a: 0,
                b: 12,
            });
            out.push(Op::VInsertF128 {
                dst,
                a: dst,
                b: 0,
                imm: 1,
            });
        };
        // Reverse lane order so lane 3 = x0+0 (MSB) .. lane 0 = x0+3 (LSB) for Group A,
        // and lane 2 = x0+4 .. lane 0 = x0+6 for Group B!
        build_xvec(4, 3, 2, 1, 0);
        build_xvec(9, 6, 5, 4, 4);

        // Cr_a = x_vec_a * scale +/- off; Cr_b = x_vec_b * scale +/- off.
        out.push(Op::VFBinPd {
            op: FOp::Mul,
            dst: 4,
            a: 4,
            b: 10,
        });
        out.push(Op::VFBinPd {
            op: FOp::Mul,
            dst: 9,
            a: 9,
            b: 10,
        });
        out.push(Op::VFBinPd {
            op: off_op,
            dst: 4,
            a: 4,
            b: 11,
        });
        out.push(Op::VFBinPd {
            op: off_op,
            dst: 9,
            a: 9,
            b: 11,
        });

        // Zero Zr_a(X0), Zi_a(X1), Zr2_a(X2), Zi2_a(X3) and Zr_b(X5), Zi_b(X6), Zr2_b(X7), Zi2_b(X8).
        for &xr in &[0u8, 1, 2, 3, 5, 6, 7, 8] {
            out.push(Op::VXorPd {
                dst: xr,
                a: xr,
                b: xr,
            });
        }

        // V2 = alive_a (0xF), V3 = alive_b (0x7), V4 = iter count (`K`).
        out.push(Op::Mov(2, 0xF));
        out.push(Op::Mov(3, 0x7));
        out.push(Op::Mov(4, (plan.inner_trips + bias) as u64));

        let cmp_imm = if plan.strict_gt {
            2u8 /* _CMP_LE_OQ */
        } else {
            1u8 /* _CMP_LT_OS */
        };

        // The count: an escaped lane did not run the `V4 - BIAS - 1` iterations left. V0 sums `V4` over the escaped lanes (the bias makes
        // its upper bits their number), V6 / V1 = the lane masks last seen. A change is rare (at most seven per batch) and handled out of
        // line, so the loop only compares.
        let (changed_a, changed_b) = (alloc_label(), alloc_label());
        let (back_a, back_b) = (alloc_label(), alloc_label());
        if exact {
            out.push(Op::Mov(0, 0));
            out.push(Op::Mov(6, 0xF));
            out.push(Op::Mov(1, 0x7));
        }

        // ---- 4. 2×4 interleaved AVX2 inner loop (100% IEEE-754 exact!) ----
        out.push(Op::Pad(16));
        out.push(Op::Bind(vloop));
        // tmp_a = c_mul * Zr_a; tmp_b = c_mul * Zr_b
        out.push(Op::VFBinPd {
            op: FOp::Mul,
            dst: 10,
            a: 0,
            b: 14,
        });
        out.push(Op::VFBinPd {
            op: FOp::Mul,
            dst: 11,
            a: 5,
            b: 14,
        });
        // tmp_a = tmp_a * Zi_a; tmp_b = tmp_b * Zi_b
        out.push(Op::VFBinPd {
            op: FOp::Mul,
            dst: 10,
            a: 10,
            b: 1,
        });
        out.push(Op::VFBinPd {
            op: FOp::Mul,
            dst: 11,
            a: 11,
            b: 6,
        });
        // Zi_a = tmp_a + Ci; Zi_b = tmp_b + Ci
        out.push(Op::VFBinPd {
            op: FOp::Add,
            dst: 1,
            a: 10,
            b: 13,
        });
        out.push(Op::VFBinPd {
            op: FOp::Add,
            dst: 6,
            a: 11,
            b: 13,
        });
        // tmp_a = Zr2_a - Zi2_a; tmp_b = Zr2_b - Zi2_b
        out.push(Op::VFBinPd {
            op: FOp::Sub,
            dst: 10,
            a: 2,
            b: 3,
        });
        out.push(Op::VFBinPd {
            op: FOp::Sub,
            dst: 11,
            a: 7,
            b: 8,
        });
        // Zr_a = tmp_a + Cr_a; Zr_b = tmp_b + Cr_b
        out.push(Op::VFBinPd {
            op: FOp::Add,
            dst: 0,
            a: 10,
            b: 4,
        });
        out.push(Op::VFBinPd {
            op: FOp::Add,
            dst: 5,
            a: 11,
            b: 9,
        });
        // Zi2_a = Zi_a * Zi_a; Zi2_b = Zi_b * Zi_b
        out.push(Op::VFBinPd {
            op: FOp::Mul,
            dst: 3,
            a: 1,
            b: 1,
        });
        out.push(Op::VFBinPd {
            op: FOp::Mul,
            dst: 8,
            a: 6,
            b: 6,
        });
        // Zr2_a = Zr_a * Zr_a; Zr2_b = Zr_b * Zr_b
        out.push(Op::VFBinPd {
            op: FOp::Mul,
            dst: 2,
            a: 0,
            b: 0,
        });
        out.push(Op::VFBinPd {
            op: FOp::Mul,
            dst: 7,
            a: 5,
            b: 5,
        });
        // sum_a = Zi2_a + Zr2_a; sum_b = Zi2_b + Zr2_b
        out.push(Op::VFBinPd {
            op: FOp::Add,
            dst: 10,
            a: 3,
            b: 2,
        });
        out.push(Op::VFBinPd {
            op: FOp::Add,
            dst: 11,
            a: 8,
            b: 7,
        });
        // alive_a &= vmovmskpd(vcmppd(sum_a, thresh, cmp_imm))
        out.push(Op::VCmpPd {
            dst: 12,
            a: 10,
            b: 15,
            imm: cmp_imm,
        });
        out.push(Op::VMovMskPd { dst: 7, src: 12 });
        out.push(Op::And(2, Src::V(7)));
        // alive_b &= vmovmskpd(vcmppd(sum_b, thresh, cmp_imm))
        out.push(Op::VCmpPd {
            dst: 12,
            a: 11,
            b: 15,
            imm: cmp_imm,
        });
        out.push(Op::VMovMskPd { dst: 7, src: 12 });
        out.push(Op::And(3, Src::V(7)));
        if exact {
            // A lane escaped: account for it (and break early when all 7 have).
            out.push(Op::Br {
                cc: Cc::Ne,
                a: 2,
                b: Src::V(6),
                to: changed_a,
            });
            out.push(Op::Bind(back_a));
            out.push(Op::Br {
                cc: Cc::Ne,
                a: 3,
                b: Src::V(1),
                to: changed_b,
            });
            out.push(Op::Bind(back_b));
        } else {
            // Early break when all 7 lanes have escaped: `(alive_a | alive_b) == 0`
            out.push(Op::MovR(7, 2));
            out.push(Op::Or(7, Src::V(3)));
            out.push(Op::Br {
                cc: Cc::Eq,
                a: 7,
                b: Src::Imm(0),
                to: vdone,
            });
        }
        // Decrement iteration count and loop if > 0.
        out.push(Op::Sub(4, Src::Imm(1)));
        out.push(Op::Br {
            cc: Cc::Ne,
            a: 4,
            b: Src::Imm(bias),
            to: vloop,
        });

        if exact {
            out.push(Op::Jmp(vdone));

            // Out of line: the lanes `saved ^ alive` escaped in this iteration.
            for (changed, back, saved, alive) in
                [(changed_a, back_a, 6u8, 2u8), (changed_b, back_b, 1u8, 3u8)]
            {
                out.push(Op::Bind(changed));
                out.push(Op::Xor(saved, Src::V(alive)));
                let lanes = alloc_label();
                out.push(Op::Bind(lanes));
                out.push(Op::Add(0, Src::V(4)));
                // (clear the lowest set bit)
                out.push(Op::Lea(
                    7,
                    M {
                        base: Base::Reg(saved),
                        off: -1,
                    },
                ));
                out.push(Op::And(saved, Src::V(7)));
                out.push(Op::Br {
                    cc: Cc::Ne,
                    a: saved,
                    b: Src::Imm(0),
                    to: lanes,
                });
                out.push(Op::MovR(saved, alive));
                // All seven escaped: leave, unless the second group's lanes of this iteration are still to be counted.
                out.push(Op::Br {
                    cc: Cc::Ne,
                    a: alive,
                    b: Src::Imm(0),
                    to: back,
                });
                if alive == 2 {
                    out.push(Op::Br {
                        cc: Cc::Ne,
                        a: 3,
                        b: Src::V(1),
                        to: back,
                    });
                    out.push(Op::Br {
                        cc: Cc::Ne,
                        a: 3,
                        b: Src::Imm(0),
                        to: back,
                    });
                } else {
                    out.push(Op::Br {
                        cc: Cc::Ne,
                        a: 2,
                        b: Src::Imm(0),
                        to: back,
                    });
                }
                out.push(Op::Jmp(vdone));
            }
        }

        out.push(Op::Bind(vdone));
        out.push(Op::VZeroUpper);
        // Charge the batch, then give back what the `E` escaped lanes did not run: `iter_cost * sum(V4 - BIAS) - (iter_cost + 1) * E`.
        out.push(Op::Sub(breg, Src::Imm(batch_budget)));
        if exact {
            out.push(Op::MovR(7, 0));
            out.push(Op::ShrI(7, BIAS_BITS));
            out.push(Op::Mul(7, Src::Imm(plan.iter_cost + 1)));
            out.push(Op::Sub(breg, Src::V(7)));
            out.push(Op::And(0, Src::Imm(BIAS - 1)));
            out.push(Op::Mul(0, Src::Imm(plan.iter_cost)));
            out.push(Op::Add(breg, Src::V(0)));
            out.push(Op::Add(breg, Src::Imm(7)));
        }
        if budget_reg.is_none() {
            out.push(Op::St {
                w: W::B4,
                m: M {
                    base: Base::Cnt,
                    off: 0,
                },
                src: Src::V(breg),
            });
        }
        out.push(Op::Ld {
            dst: 0,
            w: W::B8,
            m: fm(outer_idx, 8),
        });
        out.push(Op::Ld {
            dst: 1,
            w: W::B8,
            m: fm(outer_cnt, 8),
        });
    }

    // ---- 5. Commit 7 pixels to Lua frame slots and fall through to pixel x0 + 7 ----
    // packed7 = (alive_a << 3) | alive_b
    out.push(Op::Shl(2, 3));
    out.push(Op::Or(2, Src::V(3)));
    // bits = (bits << 7) | packed7
    out.push(Op::Ld {
        dst: 7,
        w: W::B8,
        m: fm(plan.bits_slot, 8),
    });
    out.push(Op::Shl(7, 7));
    out.push(Op::Or(7, Src::V(2)));
    out.push(Op::St {
        w: W::B8,
        m: fm(plan.bits_slot, 8),
        src: Src::V(7),
    });
    // nbits = 7
    out.push(Op::St {
        w: W::B8,
        m: fm(plan.nbits_slot, 8),
        src: Src::Imm(7),
    });
    // outer_cnt -= 7, outer_idx += 7
    out.push(Op::Sub(1, Src::Imm(7)));
    out.push(Op::St {
        w: W::B8,
        m: fm(outer_cnt, 8),
        src: Src::V(1),
    });
    out.push(Op::Add(0, Src::Imm(7)));
    out.push(Op::St {
        w: W::B8,
        m: fm(outer_idx, 8),
        src: Src::V(0),
    });
    #[cfg(rustynail_lua54)]
    out.push(Op::St {
        w: W::B8,
        m: fm(plan.outer_base, 8),
        src: Src::V(0),
    });

    if let Some(m) = iter_slot_m {
        out.push(Op::Ld {
            dst: 7,
            w: W::B8,
            m,
        });
        out.push(Op::Add(7, Src::Imm(7)));
        out.push(Op::St {
            w: W::B8,
            m,
            src: Src::V(7),
        });
    }

    out.push(Op::Bind(done));
}
