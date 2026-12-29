//! Section 138P S1 / S2: the v3 emitter and snapshot builder in isolation, on the IR sequence of the `dot` kernel as LuaJIT
//! records it (the same sequence as the C harness that drives LuaJIT's `lj_opt_fold` / `lj_snap_add`, 138P.1).
//!
//! `tr3_bench N MODE`: MODE 0 = N x (reset + the sequence), 2 = N x reset, 3 = N x (reset + sequence + 1 store and 10 loads that
//! forward), 1 = N x 8 snapshots of a 15-slot frame with 3 modified slots. Count with `perf stat -e instructions:u` and subtract
//! the N = 0 run.

use rn_jit::tr3::ir::*;
use rn_jit::tr3::snap::{Snapper, Written, MAX_SLOTS};
use std::hint::black_box;

const G: u8 = T_GUARD;

struct Keys {
    x: u64,
    y: u64,
    z: u64,
    dot: u64,
    idx: u64,
    niltv: u64,
    fnp: u64,
}

#[inline(never)]
fn field(ir: &mut Ir, tab: u32, k: u64, slot: u32, t: u8) -> (u32, u32) {
    let hm = tref_ref(ir.emit(FLOAD, T_INT, tab, FL_TAB_LSIZENODE));
    let k3 = tref_ref(ir.kint(3));
    ir.emit(EQ, T_INT | G, hm, k3);
    let nd = tref_ref(ir.emit(FLOAD, T_P64, tab, FL_TAB_NODE));
    let ks = ir.kgc(k, T_STR);
    let kk = tref_ref(ir.kslot(ks, slot));
    let hr = tref_ref(ir.emit(HREFK, T_P64 | G, nd, kk));
    (hr, tref_ref(ir.emit(HLOAD, t | G, hr, 0)))
}

/// Returns the six field references and the accumulator.
#[inline(never)]
fn seq(ir: &mut Ir, k: &Keys) -> ([u32; 6], u32) {
    let i1 = tref_ref(ir.emit(SLOAD, T_INT, 7, SL_CONVERT | SL_INHERIT));
    let a = tref_ref(ir.emit(SLOAD, T_TAB | G, 4, SL_TYPECHECK));
    let kd = tref_ref(ir.kgc(k.dot, T_STR));
    let h = tref_ref(ir.emit(HREF, T_P64, a, kd));
    let kn = tref_ref(ir.kptr(k.niltv));
    ir.emit(EQ, T_P64 | G, h, kn);
    let mt = tref_ref(ir.emit(FLOAD, T_TAB, a, FL_TAB_META));
    let knul = tref_ref(ir.knull(T_TAB));
    ir.emit(NE, T_TAB | G, mt, knul);
    let hm = tref_ref(ir.emit(FLOAD, T_INT, mt, FL_TAB_LSIZENODE));
    let k1 = tref_ref(ir.kint(1));
    ir.emit(EQ, T_INT | G, hm, k1);
    let nd = tref_ref(ir.emit(FLOAD, T_P64, mt, FL_TAB_NODE));
    let ki = ir.kgc(k.idx, T_STR);
    let ks = tref_ref(ir.kslot(ki, 0));
    let hr = tref_ref(ir.emit(HREFK, T_P64 | G, nd, ks));
    let cls = tref_ref(ir.emit(HLOAD, T_TAB | G, hr, 0));
    let hm = tref_ref(ir.emit(FLOAD, T_INT, cls, FL_TAB_LSIZENODE));
    let k1 = tref_ref(ir.kint(1));
    ir.emit(EQ, T_INT | G, hm, k1);
    let nd = tref_ref(ir.emit(FLOAD, T_P64, cls, FL_TAB_NODE));
    let kd = ir.kgc(k.dot, T_STR);
    let ks = tref_ref(ir.kslot(kd, 1));
    let hr = tref_ref(ir.emit(HREFK, T_P64 | G, nd, ks));
    let f = tref_ref(ir.emit(HLOAD, T_LFN | G, hr, 0));
    let b = tref_ref(ir.emit(SLOAD, T_TAB | G, 5, SL_TYPECHECK));
    let kf = tref_ref(ir.kgc(k.fnp, T_LFN));
    ir.emit(EQ, T_LFN | G, f, kf);
    let (rax, ax) = field(ir, a, k.x, 2, T_NUM);
    let (rbx, bx) = field(ir, b, k.x, 2, T_NUM);
    let m1 = tref_ref(ir.emit(MUL, T_NUM, bx, ax));
    let (ray, ay) = field(ir, a, k.y, 1, T_NUM);
    let (rby, by) = field(ir, b, k.y, 1, T_NUM);
    let m2 = tref_ref(ir.emit(MUL, T_NUM, by, ay));
    let s1 = tref_ref(ir.emit(ADD, T_NUM, m2, m1));
    let (raz, az) = field(ir, a, k.z, 3, T_NUM);
    let (rbz, bz) = field(ir, b, k.z, 3, T_NUM);
    let m3 = tref_ref(ir.emit(MUL, T_NUM, bz, az));
    let s2 = tref_ref(ir.emit(ADD, T_NUM, m3, s1));
    let acc = tref_ref(ir.emit(SLOAD, T_NUM | G, 6, SL_TYPECHECK));
    let s3 = tref_ref(ir.emit(ADD, T_NUM, acc, s2));
    let one = tref_ref(ir.kint(1));
    let i2 = tref_ref(ir.emit(ADD, T_INT, i1, one));
    let lim = tref_ref(ir.kint(100000));
    ir.emit(LE, T_INT | G, i2, lim);
    ([rax, rbx, ray, rby, raz, rbz], s3)
}

#[inline(never)]
fn fwd(ir: &mut Ir, r: &[u32; 6], v: u32) -> u32 {
    let mut acc = 0;
    for &h in r {
        acc ^= ir.emit(HLOAD, T_NUM | G, h, 0);
    }
    ir.emit_nofold(HSTORE, T_NIL, r[0], v);
    for &h in &r[..4] {
        acc ^= ir.emit(HLOAD, T_NUM | G, h, 0);
    }
    acc
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let mode: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let keys = Keys {
        x: 0x1000,
        y: 0x1040,
        z: 0x1080,
        dot: 0x10c0,
        idx: 0x1100,
        niltv: 0x2000,
        fnp: 0x3000,
    };
    let k = black_box(&keys);
    let mut ir = Ir::new();
    let (refs, s3) = seq(&mut ir, k);
    match mode {
        0 | 2 | 3 => {
            for _ in 0..n {
                ir.reset();
                if mode != 2 {
                    let (refs, s3) = seq(&mut ir, k);
                    if mode == 3 {
                        black_box(fwd(&mut ir, &refs, s3));
                    }
                }
                black_box(&ir.ins[..]);
            }
            println!("nins {} nk {}", ir.nins - REF_FIRST, BIAS - ir.nk);
            for r in REF_FIRST..ir.nins {
                if std::env::var_os("TR3_DUMP").is_some() {
                    println!("{}", ir.fmt_ins(r));
                }
            }
        }
        1 => {
            let _ = (refs, s3);
            let mut slots = Box::new([0u32; MAX_SLOTS]);
            let mut written = Written::default();
            for s in 0..15u32 {
                slots[s as usize] = ir.emit(SLOAD, T_NUM | G, s, SL_TYPECHECK);
            }
            for (d, x, y) in [(2u32, 2u32, 3u32), (6, 6, 7), (11, 11, 2)] {
                let (a, b) = (tref_ref(slots[x as usize]), tref_ref(slots[y as usize]));
                slots[d as usize] = ir.emit(ADD, T_NUM, a, b);
                written.set(d);
            }
            // the loaded-but-unmodified slots are also marked written in this test: the worst case of the scan (15 visits)
            if std::env::var_os("TR3_ALLW").is_some() {
                for s in 0..15 {
                    written.set(s);
                }
            }
            let mut sn = Snapper::new();
            let frames = [0x1234u32];
            let mut nent = 0;
            for _ in 0..n {
                sn.reset();
                for _ in 0..8 {
                    // a guard since the previous snapshot and no merge by position: every snapshot is a new one
                    ir.guardemit = T_GUARD;
                    if sn.nsnap > 0 {
                        sn.snaps[sn.nsnap as usize - 1].r = 0;
                    }
                    sn.add(
                        &mut ir,
                        black_box(&slots),
                        black_box(&written),
                        15,
                        21,
                        &frames,
                        true,
                    );
                }
                nent = sn.snaps[0].nent;
                black_box(&sn.map[..]);
            }
            println!("snapshots {} nent {}", n * 8, nent);
        }
        _ => {}
    }
}
