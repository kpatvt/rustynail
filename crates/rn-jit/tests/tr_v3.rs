//! Section 138P: the v3 core (`tr3`) in isolation.
//!
//! * `fold_cse_forwarding`: constant folding, CSE bounded by the operands, store-to-load forwarding and the may-alias limit.
//! * `snapshot_merge_and_skip`: unmodified `SLOAD` slots are skipped, the merge rule of `lj_snap_add` (no guard since the previous
//!   snapshot), snapshot 0 kept.
//! * `asm_arith_loop_runs`: the `arith` kernel's loop as v3 IR, assembled by the v3 back end, executed on a stack of values until its
//!   loop guard exits; the exit's snapshot restored from the exit area gives the values of a plain Rust loop.
//! * `asm_spills_restore`: the same with more live values than registers (spill slots and reloads).
#![cfg(feature = "trace")]

use rn_core::value::Value;
use rn_jit::tr3::asm::{exit_value, tag_of, Asm, ExitArea};
use rn_jit::tr3::ir::*;
use rn_jit::tr3::snap::{snap_ref, snap_slot, Snapper, Written, MAX_SLOTS};

const G: u8 = T_GUARD;

#[test]
fn fold_cse_forwarding() {
    let mut ir = Ir::new();
    let k2 = tref_ref(ir.kint(2));
    let k3 = tref_ref(ir.kint(3));
    assert_eq!(ir.emit(ADD, T_INT, k2, k3), ir.kint(5), "constant fold");
    let x = tref_ref(ir.emit(SLOAD, T_INT | G, 1, SL_TYPECHECK));
    let a1 = ir.emit(ADD, T_INT, x, k2);
    let n = ir.nins;
    assert_eq!(ir.emit(ADD, T_INT, x, k2), a1, "CSE");
    assert_eq!(ir.nins, n);
    let k0 = tref_ref(ir.kint(0));
    assert_eq!(tref_ref(ir.emit(ADD, T_INT, x, k0)), x, "x + 0");
    assert_eq!(ir.emit(EQ, T_INT | G, k2, k2), TREF_DROP);
    assert_eq!(ir.emit(EQ, T_INT | G, k2, k3), TREF_FAIL);
    // a table's two fields: a store to one forwards to its load, and does not limit the other's CSE
    let t = tref_ref(ir.emit(SLOAD, T_TAB | G, 2, SL_TYPECHECK));
    let node = tref_ref(ir.emit(FLOAD, T_P64, t, FL_TAB_NODE));
    let kx = ir.kgc(0x1000, T_STR);
    let ky = ir.kgc(0x2000, T_STR);
    let sx = tref_ref(ir.kslot(kx, 0));
    let sy = tref_ref(ir.kslot(ky, 1));
    let hx = tref_ref(ir.emit(HREFK, T_P64 | G, node, sx));
    let hy = tref_ref(ir.emit(HREFK, T_P64 | G, node, sy));
    let ly = ir.emit(HLOAD, T_NUM | G, hy, 0);
    let v = tref_ref(ir.knum(1.5));
    ir.emit_nofold(HSTORE, T_NUM, hx, v);
    assert_eq!(
        tref_ref(ir.emit(HLOAD, T_NUM | G, hx, 0)),
        v,
        "store forwarded"
    );
    assert_eq!(
        ir.emit(HLOAD, T_NUM | G, hy, 0),
        ly,
        "load CSE across a no-alias store"
    );
    // a store through a reference of a dynamic key may alias: the load of y is not CSE'd across it
    let hd = tref_ref(ir.emit(HREF, T_P64, t, x));
    ir.emit_nofold(HSTORE, T_NUM, hd, v);
    let l2 = ir.emit(HLOAD, T_NUM | G, hy, 0);
    assert!(
        l2 != ly && tref_ref(l2) != v,
        "a may-alias store limits the CSE and forwards nothing"
    );
}

#[test]
fn snapshot_merge_and_skip() {
    let mut ir = Ir::new();
    let mut sn = Snapper::new();
    let mut slots = Box::new([0u32; MAX_SLOTS]);
    let mut w = Written::default();
    for s in 1..6 {
        slots[s] = ir.emit(SLOAD, T_NUM | G, s as u32, SL_TYPECHECK);
        w.set(s as u32);
    }
    let a = tref_ref(slots[2]);
    let b = tref_ref(slots[3]);
    slots[2] = ir.emit(ADD, T_NUM, a, b);
    sn.add(&mut ir, &slots, &w, 6, 10, &[], true);
    assert_eq!(
        sn.entries(0).len(),
        1,
        "only the modified slot: {:x?}",
        sn.entries(0)
    );
    assert_eq!(snap_slot(sn.entries(0)[0]), 2);
    // no instruction since: replaced, but snapshot 0 is kept (a NOP separates them)
    sn.add(&mut ir, &slots, &w, 6, 11, &[], true);
    assert_eq!(sn.nsnap, 2);
    let c = tref_ref(slots[4]);
    slots[4] = ir.emit(MUL, T_NUM, c, c);
    // no guard since snapshot 1: merged into it
    sn.add(&mut ir, &slots, &w, 6, 12, &[], true);
    assert_eq!(sn.nsnap, 2);
    assert_eq!(sn.pc(1), 12);
    assert_eq!(sn.entries(1).len(), 2);
    // a guard since: a new snapshot
    ir.emit(LT, T_NUM | G, tref_ref(slots[4]), tref_ref(slots[5]));
    sn.add(&mut ir, &slots, &w, 6, 13, &[], true);
    assert_eq!(sn.nsnap, 3);
}

/// The `arith` kernel's loop as the v3 recorder records it (slots: 1 s, 2 x, 3 count, 4 step, 5 i).
fn arith_trace(ir: &mut Ir, sn: &mut Snapper) {
    let mut slots = Box::new([0u32; MAX_SLOTS]);
    let mut w = Written::default();
    sn.add(ir, &slots, &w, 7, 0, &[], true);
    ir.emit(POLL, T_INT | G, 0, 0);
    ir.emit(BUDGET, T_INT | G, 8, 0);
    let x = tref_ref(ir.emit(SLOAD, T_NUM | G, 2, SL_TYPECHECK));
    let k = tref_ref(ir.knum(1.0001));
    let x2 = tref_ref(ir.emit(MUL, T_NUM, x, k));
    let i = tref_ref(ir.emit(SLOAD, T_INT | G, 5, SL_TYPECHECK));
    let ci = tref_ref(ir.emit(CONV, T_NUM, i, 0));
    let x3 = ir.emit(ADD, T_NUM, x2, ci);
    let kh = tref_ref(ir.knum(0.5));
    let h = tref_ref(ir.emit(MUL, T_NUM, ci, kh));
    let u = tref_ref(ir.emit(SUB, T_NUM, tref_ref(x3), h));
    let k1 = tref_ref(ir.kint(1));
    let i1 = tref_ref(ir.emit(ADD, T_INT, i, k1));
    let c1 = tref_ref(ir.emit(CONV, T_NUM, i1, 0));
    let q = tref_ref(ir.emit(DIV, T_NUM, u, c1));
    let s = tref_ref(ir.emit(SLOAD, T_NUM | G, 1, SL_TYPECHECK));
    let s2 = ir.emit(ADD, T_NUM, s, q);
    slots[2] = x3;
    w.set(2);
    slots[1] = s2;
    w.set(1);
    let stp = tref_ref(ir.emit(SLOAD, T_INT | G, 4, SL_TYPECHECK));
    let cnt = tref_ref(ir.emit(SLOAD, T_INT | G, 3, SL_TYPECHECK));
    sn.add(ir, &slots, &w, 7, 20, &[], true);
    let k0 = tref_ref(ir.kint(0));
    ir.emit(NE, T_INT | G, cnt, k0);
    ir.emit(EQ, T_INT | G, stp, k1);
    let km = tref_ref(ir.kint(-1));
    slots[3] = ir.emit(ADD, T_INT, cnt, km);
    w.set(3);
    slots[5] = ir.emit(ADD, T_INT, i, k1);
    w.set(5);
    sn.add(ir, &slots, &w, 7, 6, &[], false);
}

/// Runs assembled code on `stack`; returns the exit's snapshot number and the exit area.
fn run(code: &[u8], stack: &mut [Value]) -> (u32, Box<ExitArea>) {
    let poll = Box::new(0u8);
    let mut ea = Box::new(ExitArea {
        gpr: [0; 16],
        xmm: [0; 16],
        spill: [0; 256],
        budget: 1 << 40,
        poll: &*poll as *const u8 as u64,
    });
    // SAFETY: a fresh anonymous mapping, written then made executable; the code reads and writes only `stack` and `ea`
    // (its addresses come in rdi / rsi) and returns through its exit.
    unsafe {
        let len = code.len().next_multiple_of(4096);
        let p = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(p, libc::MAP_FAILED);
        std::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len());
        assert_eq!(libc::mprotect(p, len, libc::PROT_READ | libc::PROT_EXEC), 0);
        let f: extern "C" fn(*mut Value, *mut ExitArea) -> u32 = std::mem::transmute(p);
        let n = f(stack.as_mut_ptr(), &mut *ea);
        libc::munmap(p, len);
        (n, ea)
    }
}

/// Restores snapshot `k` into `stack` (the exit handler's job).
fn restore(asm: &Asm, ir: &Ir, sn: &Snapper, ea: &ExitArea, k: u32, stack: &mut [Value]) {
    for &e in sn.entries(k) {
        let r = snap_ref(e);
        let bits = exit_value(asm, ir, ea, r);
        let t = ir.at(r).t & T_MASK;
        stack[snap_slot(e) as usize] = match t {
            T_INT => Value::int(bits as i64),
            T_NUM => Value::float(f64::from_bits(bits)),
            _ => panic!("type {t} tag {}", tag_of(t)),
        };
    }
}

fn arith_ref(n: i64) -> (f64, f64, i64) {
    let (mut s, mut x) = (0.0f64, 0.5f64);
    let mut i = 1i64;
    for _ in 0..n {
        x = x * 1.0001 + i as f64;
        s += (x - i as f64 * 0.5) / (i + 1) as f64;
        i += 1;
    }
    (s, x, i)
}

#[test]
fn asm_arith_loop_runs() {
    let mut ir = Ir::new();
    let mut sn = Snapper::new();
    arith_trace(&mut ir, &mut sn);
    let mut asm = Asm::new();
    asm.assemble(&ir, &sn).expect("assemble");
    // count 40: the loop body runs 40 times, then the count guard exits through snapshot 1 (slots 1 and 2 of that iteration)
    let mut stack = vec![Value::int(0); 8];
    stack[1] = Value::float(0.0);
    stack[2] = Value::float(0.5);
    stack[3] = Value::int(40);
    stack[4] = Value::int(1);
    stack[5] = Value::int(1);
    let (k, ea) = run(asm.code(), &mut stack);
    assert_eq!(k, 1, "the count guard's exit");
    restore(&asm, &ir, &sn, &ea, k, &mut stack);
    let (s, x, i) = arith_ref(41);
    assert_eq!(stack[1].as_float(), Some(s));
    assert_eq!(stack[2].as_float(), Some(x));
    assert_eq!(
        stack[5].as_int(),
        Some(i - 1),
        "i of the exiting iteration (written back by the previous one)"
    );
    assert_eq!(stack[3].as_int(), Some(0));
    // a type guard: slot 2 an integer exits through snapshot 0 at once
    stack[2] = Value::int(7);
    let (k, _) = run(asm.code(), &mut stack);
    assert_eq!(k, 0);
}

#[test]
fn asm_spills_restore() {
    // 40 float values live across the loop guard (more than 16 XMM registers): spilled and restored at the exit
    let mut ir = Ir::new();
    let mut sn = Snapper::new();
    let mut slots = Box::new([0u32; MAX_SLOTS]);
    let mut w = Written::default();
    sn.add(&mut ir, &slots, &w, 44, 0, &[], true);
    let x = tref_ref(ir.emit(SLOAD, T_NUM | G, 1, SL_TYPECHECK));
    for s in 2..42u32 {
        let k = tref_ref(ir.knum(f64::from(s)));
        slots[s as usize] = ir.emit(MUL, T_NUM, x, k);
        w.set(s);
    }
    let cnt = tref_ref(ir.emit(SLOAD, T_INT | G, 42, SL_TYPECHECK));
    sn.add(&mut ir, &slots, &w, 44, 5, &[], true);
    let k0 = tref_ref(ir.kint(0));
    ir.emit(NE, T_INT | G, cnt, k0);
    let km = tref_ref(ir.kint(-1));
    slots[42] = ir.emit(ADD, T_INT, cnt, km);
    w.set(42);
    let k = tref_ref(ir.knum(1.0));
    slots[1] = ir.emit(ADD, T_NUM, x, k);
    w.set(1);
    sn.add(&mut ir, &slots, &w, 44, 0, &[], false);
    let mut asm = Asm::new();
    asm.assemble(&ir, &sn).expect("assemble");
    let mut stack = vec![Value::int(0); 48];
    stack[1] = Value::float(1.0);
    stack[42] = Value::int(3);
    let (k, ea) = run(asm.code(), &mut stack);
    assert_eq!(k, 1);
    restore(&asm, &ir, &sn, &ea, k, &mut stack);
    // three iterations ran (x = 1, 2, 3), the fourth exits with x = 4
    for s in 2..42 {
        assert_eq!(stack[s].as_float(), Some(4.0 * s as f64), "slot {s}");
    }
}
