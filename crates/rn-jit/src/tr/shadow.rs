//! Section 219CB: the shadow back end (docs/COMPILE_CORE.md sections 9 and 12, step 1). Knobs builds only.
//!
//! `RUSTYNAIL_JIT_SHADOW=1` runs a candidate, cheaper back end on the final IR of every trace the pipeline built, next to the shipped back end,
//! and drops its result (nothing is installed, nothing the compiler decides changes). Its cost (user instructions, with
//! `RUSTYNAIL_JIT_PHASECTR=1`) goes to the `sh_*` columns of the cost log (`costlog::note_shadow`); the repeat counter `rep_tot` carries it so
//! that the `pipeline` column stays the shipped pipeline's. `RUSTYNAIL_JIT_SHADOW=census` only prints the op histogram and the structural
//! features of each trace; `RUSTYNAIL_JIT_SHADOW_DUMP=<dir>` writes the bytes of each covered trace (`sh-<n>.bin`, entry + body + stubs) for
//! `objdump -D -b binary -mi386:x86-64`.
//!
//! # The candidate (docs/JIT_TRACE.md section 219CB)
//!
//! * **One backward pass** over the IR allocates registers and emits machine code at once, straight into a byte buffer that grows downwards
//!   (the instruction bytes of one IR instruction are built forward in a small [`Seq`] and copied in front of the code behind them). No micro-op
//!   list, no allocation record, no second walk, no label table, no link step: a branch to a stub has its final displacement when it is
//!   emitted (the stubs sit behind the body, and a stub's offset in their region is known when it is made).
//! * **Allocation state** is two arrays per trace, `r[ref]` (virtual register) and `s[ref]` (spill slot): LuaJIT's `ir->r` / `ir->s`. They are
//!   the exit map: an exit restores a snapshot entry from `s[ref]` when it has a slot (the value is stored at its definition), else from `r[ref]`.
//!   A snapshot entry that has neither at the guard gets a slot (stored at the definition); nothing is computed per exit or per entry beyond
//!   that mark.
//! * **Constraints** are the per-op arms of one `match` (the destination class, the clobbers of a call, the 2-address hint): there is no pre-scan.
//! * **Exits**: one 15-byte deferred stub per snapshot (`nop5; mov eax, exitno | EXIT_DEFER; jmp shared`, the shipped deferred form), made when
//!   the first guard (the last in program order) of the snapshot is met; the sites that jump to it are listed for the handler's patching.
//!
//! Prototype limits (the coverage report names them): no `RETF` / `TAILF` / `LROOT`, no carried loads, no segments, no widened or dynamic
//! number loads, variable shifts. Helper calls (`TNEW`, `NEWREF`, `LIB`, ...) are the generic call form (no inline fast paths); the entry
//! sequence, the writeback / link tail and the native-recursion tails are modelled on the shipped eager sequences (same instruction mix), not
//! byte for byte.

use super::asm::AsmEnv;
use super::exit;
use super::ir::*;
use rn_core::jit_layout::{callinfo, lclosure, node, table, upval};

/// The mode of the knob: 0 off, 1 shadow, 2 census.
pub fn mode() -> u8 {
    static M: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *M.get_or_init(|| match std::env::var("RUSTYNAIL_JIT_SHADOW").as_deref() {
        Ok("1") => 1,
        Ok("census") => 2,
        _ => 0,
    })
}

fn dump_dir() -> Option<&'static str> {
    static D: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    D.get_or_init(|| std::env::var("RUSTYNAIL_JIT_SHADOW_DUMP").ok())
        .as_deref()
}

pub fn census(ir: &TraceIr, side: bool) {
    let mut h = std::collections::BTreeMap::<String, usize>::new();
    for i in &ir.ins {
        *h.entry(format!("{:?}", i.op)).or_default() += 1;
    }
    let ops: Vec<String> = h.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    let frames = ir.snaps.iter().any(|s| s.nframes > 0 || s.frame > 0);
    let sunk = ir.snapmap.iter().any(|e| e.flags & SNAP_SUNK_ANY != 0);
    let carry = !ir.carry.is_empty() || !ir.carry_in.is_empty() || !ir.carry_store.is_empty();
    eprintln!(
        "SHCEN side={} n={} snaps={} ents={} loop={} segs={} rc={} rr={} carry={} frames={} sunk={} fnroot={} ops={}",
        u8::from(side),
        ir.ins.len(),
        ir.snaps.len(),
        ir.snapmap.len(),
        u8::from(ir.loop_at.is_some()),
        ir.segs.len(),
        u8::from(ir.rec_call.is_some()),
        u8::from(ir.rec_ret.is_some()),
        u8::from(carry),
        u8::from(frames),
        u8::from(sunk),
        u8::from(ir.fn_root),
        ops.join(",")
    );
}

// ---- results ---------------------------------------------------------------------------------------------------------

/// Why the shadow could not handle a trace (the trace falls back to the shipped back end).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Op(TOp),
    Feature(&'static str),
    Slots,
}

/// What a covered trace produced.
#[derive(Clone, Copy, Debug, Default)]
pub struct Done {
    pub bytes: usize,
    pub stubs: usize,
    pub guards: usize,
    pub spills: usize,
}

/// The trace-level facts the shadow reads besides the IR.
pub struct In<'a> {
    pub ir: &'a TraceIr,
    pub env: &'a AsmEnv,
    pub writeback: &'a [SnapEntry],
    pub side: bool,
    pub no: u32,
}

// ---- the encoder ------------------------------------------------------------------------------------------------------

const NR: u8 = 0xFF;
const NS: u16 = 0xFFFF;
/// Hardware register of virtual `V0..V10` (`x86::VREG`): rsi rdi r8 r9 r10 r11 rcx rax rdx rbp r14.
const HW: [u8; 11] = [6, 7, 8, 9, 10, 11, 1, 0, 2, 5, 14];
const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBX: u8 = 3;
const R12: u8 = 12;
const R13: u8 = 13;
const R15: u8 = 15;
const XS: u8 = 15;
const XS2: u8 = 14;
/// The allocatable general registers (`ra::GPR_POOL` without `V10` and without the budget register `V5`).
const POOL_G: u16 = 0x35F;
const POOL_X: u16 = 0x3FFF;
/// The first spill slot of the shadow (below it the shipped extension slots live).
const SLOT0: u16 = 24;
const SLOT_MAX: u16 = 240;
const SEQ_MAX: usize = 256;

struct Seq {
    b: [u8; SEQ_MAX],
    n: usize,
    /// `(position of a rel32, region offset of its target, snapshot)`.
    p: [(u16, u32, u32); 4],
    np: usize,
}

impl Seq {
    #[inline(always)]
    fn new() -> Seq {
        Seq {
            b: [0; SEQ_MAX],
            n: 0,
            p: [(0, 0, 0); 4],
            np: 0,
        }
    }
    #[inline(always)]
    fn u8(&mut self, x: u8) {
        self.b[self.n] = x;
        self.n += 1;
    }
    #[inline(always)]
    fn u32(&mut self, x: u32) {
        self.b[self.n..self.n + 4].copy_from_slice(&x.to_le_bytes());
        self.n += 4;
    }
    #[inline(always)]
    fn u64(&mut self, x: u64) {
        self.b[self.n..self.n + 8].copy_from_slice(&x.to_le_bytes());
        self.n += 8;
    }
    #[inline(always)]
    fn rex(&mut self, w: bool, reg: u8, idx: u8, base: u8, force: bool) {
        let r = 0x40 | u8::from(w) << 3 | (reg >> 3) << 2 | (idx >> 3) << 1 | (base >> 3);
        if r != 0x40 || force {
            self.u8(r);
        }
    }
    /// `[base + disp]` ModRM (+ SIB / displacement).
    #[inline(always)]
    fn mem(&mut self, reg: u8, base: u8, disp: i32) {
        let rm = base & 7;
        let md = if disp == 0 && rm != 5 {
            0
        } else if (-128..128).contains(&disp) {
            1
        } else {
            2
        };
        self.u8(md << 6 | (reg & 7) << 3 | rm);
        if rm == 4 {
            self.u8(0x24);
        }
        match md {
            1 => self.u8(disp as u8),
            2 => self.u32(disp as u32),
            _ => {}
        }
    }
    /// `[base + idx * 2^sc + disp]`.
    #[inline(always)]
    fn sib(&mut self, reg: u8, base: u8, idx: u8, sc: u8, disp: i32) {
        let md = if disp == 0 && base & 7 != 5 {
            0
        } else if (-128..128).contains(&disp) {
            1
        } else {
            2
        };
        self.u8(md << 6 | (reg & 7) << 3 | 4);
        self.u8(sc << 6 | (idx & 7) << 3 | (base & 7));
        match md {
            1 => self.u8(disp as u8),
            2 => self.u32(disp as u32),
            _ => {}
        }
    }
    #[inline(always)]
    fn rr(&mut self, reg: u8, rm: u8) {
        self.u8(0xC0 | (reg & 7) << 3 | (rm & 7));
    }
    // ---- integer instructions (hardware register numbers) ----
    /// Load of `w` bytes (1 zero-extended, 4 zero-extended, 8).
    fn ld(&mut self, w: u8, d: u8, base: u8, disp: i32) {
        match w {
            1 => {
                self.rex(false, d, 0, base, false);
                self.u8(0x0F);
                self.u8(0xB6);
            }
            4 => {
                self.rex(false, d, 0, base, false);
                self.u8(0x8B);
            }
            _ => {
                self.rex(true, d, 0, base, false);
                self.u8(0x8B);
            }
        }
        self.mem(d, base, disp);
    }
    fn st(&mut self, w: u8, base: u8, disp: i32, s: u8) {
        match w {
            1 => {
                self.rex(false, s, 0, base, s >= 4);
                self.u8(0x88);
            }
            4 => {
                self.rex(false, s, 0, base, false);
                self.u8(0x89);
            }
            _ => {
                self.rex(true, s, 0, base, false);
                self.u8(0x89);
            }
        }
        self.mem(s, base, disp);
    }
    fn sti(&mut self, w: u8, base: u8, disp: i32, imm: i32) {
        match w {
            1 => {
                self.rex(false, 0, 0, base, false);
                self.u8(0xC6);
                self.mem(0, base, disp);
                self.u8(imm as u8);
            }
            4 => {
                self.rex(false, 0, 0, base, false);
                self.u8(0xC7);
                self.mem(0, base, disp);
                self.u32(imm as u32);
            }
            _ => {
                self.rex(true, 0, 0, base, false);
                self.u8(0xC7);
                self.mem(0, base, disp);
                self.u32(imm as u32);
            }
        }
    }
    fn mov_rr(&mut self, d: u8, s: u8) {
        if d != s {
            self.rex(true, s, 0, d, false);
            self.u8(0x89);
            self.rr(s, d);
        }
    }
    fn mov_ri(&mut self, d: u8, v: u64) {
        if v == 0 {
            self.rex(false, d, 0, d, false);
            self.u8(0x31);
            self.rr(d, d);
        } else if v <= u64::from(u32::MAX) {
            self.rex(false, 0, 0, d, false);
            self.u8(0xB8 | (d & 7));
            self.u32(v as u32);
        } else if i32::try_from(v as i64).is_ok() {
            self.rex(true, 0, 0, d, false);
            self.u8(0xC7);
            self.rr(0, d);
            self.u32(v as u32);
        } else {
            self.rex(true, 0, 0, d, false);
            self.u8(0xB8 | (d & 7));
            self.u64(v);
        }
    }
    /// `op d, s` for add(0) or(1) and(4) sub(5) xor(6) cmp(7), 64-bit.
    fn alu_rr(&mut self, op: u8, d: u8, s: u8) {
        self.rex(true, s, 0, d, false);
        self.u8(op << 3 | 1);
        self.rr(s, d);
    }
    fn alu_ri(&mut self, op: u8, d: u8, imm: i32) {
        self.rex(true, 0, 0, d, false);
        if (-128..128).contains(&imm) {
            self.u8(0x83);
            self.rr(op, d);
            self.u8(imm as u8);
        } else {
            self.u8(0x81);
            self.rr(op, d);
            self.u32(imm as u32);
        }
    }
    fn alu_rm(&mut self, op: u8, d: u8, base: u8, disp: i32) {
        self.rex(true, d, 0, base, false);
        self.u8(op << 3 | 3);
        self.mem(d, base, disp);
    }
    fn test_rr(&mut self, a: u8, b: u8) {
        self.rex(true, b, 0, a, false);
        self.u8(0x85);
        self.rr(b, a);
    }
    /// `cmp byte/dword/qword [m], imm`.
    fn cmp_mi(&mut self, w: u8, base: u8, disp: i32, imm: i32) {
        if w == 1 {
            self.rex(false, 0, 0, base, false);
            self.u8(0x80);
            self.mem(7, base, disp);
            self.u8(imm as u8);
        } else {
            self.rex(w == 8, 0, 0, base, false);
            if (-128..128).contains(&imm) {
                self.u8(0x83);
                self.mem(7, base, disp);
                self.u8(imm as u8);
            } else {
                self.u8(0x81);
                self.mem(7, base, disp);
                self.u32(imm as u32);
            }
        }
    }
    /// `test byte [m], imm8`.
    fn tst_mi(&mut self, base: u8, disp: i32, imm: u8) {
        self.rex(false, 0, 0, base, false);
        self.u8(0xF6);
        self.mem(0, base, disp);
        self.u8(imm);
    }
    fn lea(&mut self, d: u8, base: u8, disp: i32) {
        self.rex(true, d, 0, base, false);
        self.u8(0x8D);
        self.mem(d, base, disp);
    }
    fn imul_rr(&mut self, d: u8, s: u8) {
        self.rex(true, d, 0, s, false);
        self.u8(0x0F);
        self.u8(0xAF);
        self.rr(d, s);
    }
    /// `not` (2) / `neg` (3).
    fn un(&mut self, ext: u8, d: u8) {
        self.rex(true, 0, 0, d, false);
        self.u8(0xF7);
        self.rr(ext, d);
    }
    fn shi(&mut self, ext: u8, d: u8, n: u8) {
        self.rex(true, 0, 0, d, false);
        self.u8(0xC1);
        self.rr(ext, d);
        self.u8(n);
    }
    fn call_abs(&mut self, f: u64) {
        self.mov_ri(RAX, f);
        self.u8(0xFF);
        self.u8(0xD0);
    }
    fn jmp_rax(&mut self) {
        self.u8(0xFF);
        self.u8(0xE0);
    }
    fn push(&mut self, r: u8) {
        self.rex(false, 0, 0, r, false);
        self.u8(0x50 | (r & 7));
    }
    fn pop(&mut self, r: u8) {
        self.rex(false, 0, 0, r, false);
        self.u8(0x58 | (r & 7));
    }
    /// A forward `jcc rel8` over bytes to come: returns the position to bind.
    fn j8(&mut self, cc: u8) -> usize {
        self.u8(0x70 | cc);
        self.u8(0);
        self.n - 1
    }
    fn bind8(&mut self, at: usize) {
        self.b[at] = (self.n - at - 1) as u8;
    }
    /// `jcc rel32` to the region offset `off` (snapshot `snap`).
    fn jcc_stub(&mut self, cc: u8, off: u32, snap: u32) {
        self.u8(0x0F);
        self.u8(0x80 | cc);
        if self.np < 4 {
            self.p[self.np] = (self.n as u16, off, snap);
            self.np += 1;
        }
        self.u32(0);
    }
    // ---- SSE (xmm numbers) ----
    fn sse(&mut self, pfx: u8, op: u8, x: u8, base: u8, disp: i32, w: bool) {
        if pfx != 0 {
            self.u8(pfx);
        }
        self.rex(w, x, 0, base, false);
        self.u8(0x0F);
        self.u8(op);
        self.mem(x, base, disp);
    }
    fn sse_rr(&mut self, pfx: u8, op: u8, d: u8, s: u8, w: bool) {
        if pfx != 0 {
            self.u8(pfx);
        }
        self.rex(w, d, 0, s, false);
        self.u8(0x0F);
        self.u8(op);
        self.rr(d, s);
    }
    fn movsd_ld(&mut self, x: u8, base: u8, disp: i32) {
        self.sse(0xF2, 0x10, x, base, disp, false);
    }
    fn movsd_st(&mut self, base: u8, disp: i32, x: u8) {
        self.sse(0xF2, 0x11, x, base, disp, false);
    }
    fn movsd_rr(&mut self, d: u8, s: u8) {
        if d != s {
            self.sse_rr(0, 0x28, d, s, false);
        }
    }
}

/// Condition codes (x86 `cc` nibble).
const CC_E: u8 = 4;
const CC_NE: u8 = 5;
const CC_B: u8 = 2;
const CC_AE: u8 = 3;
const CC_BE: u8 = 6;
const CC_A: u8 = 7;
const CC_P: u8 = 0xA;
const CC_NS: u8 = 9;
const CC_L: u8 = 0xC;
const CC_GE: u8 = 0xD;
const CC_LE: u8 = 0xE;
const CC_G: u8 = 0xF;

/// The condition that FAILS the guard `op` asserts.
fn fail_cc(op: TOp) -> u8 {
    match op {
        TOp::Eq => CC_NE,
        TOp::Ne => CC_E,
        TOp::Lt => CC_GE,
        TOp::Le => CC_G,
        TOp::Gt => CC_LE,
        TOp::Ge => CC_L,
        TOp::Ult => CC_AE,
        _ => CC_B,
    }
}

/// The relation with the operands swapped.
fn swap_op(op: TOp) -> TOp {
    match op {
        TOp::Lt => TOp::Gt,
        TOp::Le => TOp::Ge,
        TOp::Gt => TOp::Lt,
        TOp::Ge => TOp::Le,
        TOp::Ult => TOp::Uge,
        TOp::Uge => TOp::Ult,
        o => o,
    }
}

// ---- the pass ---------------------------------------------------------------------------------------------------------

#[derive(Default)]
struct Scratch {
    /// The body, filled from its end.
    buf: Vec<u8>,
    /// The stubs and cold blocks behind the body (forward).
    region: Vec<u8>,
    r: Vec<u8>,
    s: Vec<u16>,
    stub_of: Vec<[u32; 4]>,
    seen: Vec<bool>,
    shape_dropped: Vec<Ref>,
    /// `(snapshot, distance of the end of the jump from the end of the body)`.
    sites: Vec<(u32, u32)>,
    free_slots: Vec<u16>,
    phis: Vec<(u16, u16)>,
}

thread_local! {
    static SCR: std::cell::RefCell<Option<Scratch>> = const { std::cell::RefCell::new(None) };
}

struct Sh<'a> {
    ir: &'a TraceIr,
    env: &'a AsmEnv,
    sc: Scratch,
    pos: usize,
    own_g: [u16; 11],
    own_x: [u16; 16],
    free_g: u16,
    free_x: u16,
    pinned_g: u16,
    nslot: u16,
    guards: usize,
    spills: usize,
    stubs: usize,
    /// The loop back-edge: (buffer index of its rel32, bytes behind it).
    back: Option<(usize, usize)>,
    side: bool,
}

type R<T> = Result<T, Why>;

#[inline(always)]
fn idx(r: Ref) -> usize {
    usize::from(r - REF_BIAS)
}

#[inline(always)]
fn nilish(t: Ty) -> bool {
    matches!(t, Ty::Nil | Ty::False | Ty::True)
}

impl<'a> Sh<'a> {
    // ---- the buffer ----
    #[inline(always)]
    fn len(&self) -> usize {
        self.sc.buf.len() - self.pos
    }

    /// Puts the bytes of `q` in front of the code emitted so far (patching its stub branches).
    fn flush(&mut self, q: &Seq) {
        let l = self.len();
        let mut b = q.b;
        for k in 0..q.np {
            let (p, off, snap) = q.p[k];
            let p = usize::from(p);
            let end = q.n - (p + 4);
            let rel = (end + l) as u32 + off;
            b[p..p + 4].copy_from_slice(&rel.to_le_bytes());
            if snap != u32::MAX {
                self.sc.sites.push((snap, (end + l) as u32));
            }
        }
        self.pos -= q.n;
        self.sc.buf[self.pos..self.pos + q.n].copy_from_slice(&b[..q.n]);
    }

    /// The stub of snapshot `k` of kind `kind` (0 plain, 1 entry check, 2 poll, 3 shape), made on first use.
    fn stub(&mut self, k: u32, kind: usize) -> u32 {
        let off = self.sc.stub_of[k as usize][kind];
        if off != u32::MAX {
            return off;
        }
        let off = self.sc.region.len() as u32;
        self.sc.stub_of[k as usize][kind] = off;
        let g = &mut self.sc.region;
        // `mov eax, exitno; jmp shared` (the displacement is relocated by the installer); the plain stub is the deferred form (a `nop5` in
        // front), the entry check restores the budget word first, the shape stub is followed by its cold block
        match kind {
            0 => {
                g.extend_from_slice(&[0x0F, 0x1F, 0x44, 0, 0, 0xB8]);
                g.extend_from_slice(&(k | exit::EXIT_DEFER).to_le_bytes());
            }
            1 => {
                // entry failure: the head's bookkeeping (a 16-byte `add dword [r15 + ..], imm; mov [..], r11d`), then the exit
                g.extend_from_slice(&[
                    0x41, 0x89, 0x1F, 0x41, 0x83, 0x47, 0x08, 0x01, 0x41, 0x83, 0x6F, 0x0C, 0x01,
                    0xB8,
                ]);
                g.extend_from_slice(&(k | exit::EXIT_ENTRY).to_le_bytes());
            }
            2 => {
                g.push(0xB8);
                g.extend_from_slice(&(k | exit::EXIT_POLL).to_le_bytes());
            }
            _ => {
                g.push(0xB8);
                g.extend_from_slice(&(k | exit::EXIT_SHAPE).to_le_bytes());
            }
        }
        g.extend_from_slice(&[0xE9, 0, 0, 0, 0]);
        self.stubs += 1;
        off
    }

    /// The first guard met (the last of its snapshot): every entry that has neither a register nor a slot gets a slot (stored at its definition).
    #[inline]
    fn snap_mark(&mut self, k: u32) -> R<()> {
        if self.sc.seen[k as usize] {
            return Ok(());
        }
        self.sc.seen[k as usize] = true;
        let sn = &self.ir.snaps[k as usize];
        let (st, n) = (sn.map.0 as usize, usize::from(sn.map.1));
        for e in &self.ir.snapmap[st..st + n] {
            let r = e.r;
            if r < REF_BIAS {
                continue;
            }
            let i = idx(r);
            if self.sc.r[i] == NR
                && self.sc.s[i] == NS
                && !nilish(self.ir.ins[i].t)
                && self.needs_value(i)
            {
                let s = self.new_slot()?;
                self.sc.s[i] = s;
            }
        }
        Ok(())
    }

    /// Does the instruction define a value in a register / slot (the results of `HREFK`, `AREF`, `UREF` are addresses their users fold)?
    #[inline(always)]
    fn needs_value(&self, i: usize) -> bool {
        !matches!(
            self.ir.ins[i].op,
            TOp::Hrefk | TOp::Aref | TOp::Uref | TOp::Loop
        )
    }

    fn new_slot(&mut self) -> R<u16> {
        if let Some(s) = self.sc.free_slots.pop() {
            return Ok(s);
        }
        if self.nslot >= SLOT_MAX {
            return Err(Why::Slots);
        }
        let s = self.nslot;
        self.nslot += 1;
        Ok(s)
    }

    // ---- registers ----
    #[inline(always)]
    fn is_x(&self, i: usize) -> bool {
        self.ir.ins[i].t == Ty::Num
    }

    fn slot_disp(s: u16) -> i32 {
        super::exit_area::FROM_R15 + (super::exit_area::SPILL + 8 * usize::from(s)) as i32
    }

    /// Evicts the value in `v` (a general or a double register): its slot is made, the reload goes in front of what is emitted (behind the
    /// instruction being allocated).
    fn evict(&mut self, xclass: bool, v: u8) -> R<()> {
        let own = if xclass {
            self.own_x[usize::from(v)]
        } else {
            self.own_g[usize::from(v)]
        };
        let i = usize::from(own - 1);
        if self.sc.s[i] == NS {
            let s = self.new_slot()?;
            self.sc.s[i] = s;
            self.spills += 1;
        }
        let d = Self::slot_disp(self.sc.s[i]);
        let mut q = Seq::new();
        if xclass {
            q.movsd_ld(v, R15, d);
            self.own_x[usize::from(v)] = 0;
            self.free_x |= 1 << v;
        } else {
            q.ld(8, HW[usize::from(v)], R15, d);
            self.own_g[usize::from(v)] = 0;
            self.free_g |= 1 << v;
        }
        self.sc.r[i] = NR;
        self.flush(&q);
        Ok(())
    }

    /// A register for the value `i`: `hint` if free, else the lowest free, else the owner with the lowest ref is evicted.
    fn take(&mut self, i: usize, hint: u8, avoid: u16) -> R<u8> {
        if self.is_x(i) {
            let cand = self.free_x & !avoid & POOL_X;
            let v = if hint != NR && hint < 14 && cand >> hint & 1 != 0 {
                hint
            } else if cand != 0 {
                cand.trailing_zeros() as u8
            } else {
                let mut best = NR;
                let mut bo = u16::MAX;
                for x in 0..14u8 {
                    let o = self.own_x[usize::from(x)];
                    if avoid >> x & 1 == 0 && o != 0 && o < bo {
                        bo = o;
                        best = x;
                    }
                }
                if best == NR {
                    return Err(Why::Feature("xpressure"));
                }
                self.evict(true, best)?;
                best
            };
            self.free_x &= !(1 << v);
            self.own_x[usize::from(v)] = i as u16 + 1;
            self.sc.r[i] = v;
            Ok(v)
        } else {
            let pool = (POOL_G
                | if self.env.budget_reg.is_none() {
                    1 << 5
                } else {
                    0
                })
                & !self.pinned_g;
            let cand = self.free_g & !avoid & pool;
            let v = if hint != NR && hint < 11 && cand >> hint & 1 != 0 {
                hint
            } else if cand != 0 {
                cand.trailing_zeros() as u8
            } else {
                let mut best = NR;
                let mut bo = u16::MAX;
                let mut m = pool & !avoid;
                while m != 0 {
                    let x = m.trailing_zeros() as u8;
                    m &= m - 1;
                    let o = self.own_g[usize::from(x)];
                    if o != 0 && o < bo {
                        bo = o;
                        best = x;
                    }
                }
                if best == NR {
                    return Err(Why::Feature("gpressure"));
                }
                self.evict(false, best)?;
                best
            };
            self.free_g &= !(1 << v);
            self.own_g[usize::from(v)] = i as u16 + 1;
            self.sc.r[i] = v;
            Ok(v)
        }
    }

    /// The register holding instruction `i`'s value, allocated at its last use.
    #[inline(always)]
    fn reg(&mut self, i: usize, hint: u8, avoid: u16) -> R<u8> {
        let v = self.sc.r[i];
        if v != NR {
            return Ok(v);
        }
        self.take(i, hint, avoid)
    }

    /// The definition of `i`: its register (a scratch when it has none); the spill store that follows is emitted (it goes behind the code to
    /// come).
    fn def(&mut self, i: usize) -> R<u8> {
        let xc = self.is_x(i);
        let v = self.sc.r[i];
        let s = self.sc.s[i];
        let d = if v != NR {
            if xc {
                self.own_x[usize::from(v)] = 0;
                self.free_x |= 1 << v;
            } else if self.pinned_g >> v & 1 == 0 {
                self.own_g[usize::from(v)] = 0;
                self.free_g |= 1 << v;
            }
            v
        } else if xc {
            XS
        } else {
            7
        };
        if s != NS {
            let mut q = Seq::new();
            if xc {
                q.movsd_st(R15, Self::slot_disp(s), d);
            } else {
                q.st(8, R15, Self::slot_disp(s), HW[usize::from(d)]);
            }
            self.flush(&q);
            self.sc.free_slots.push(s);
        }
        Ok(d)
    }

    #[inline(always)]
    fn kbits(&self, r: Ref) -> u64 {
        match self.ir.kval(r) {
            KVal::Int(i) => i as u64,
            KVal::Num(b) => b,
            KVal::Pri(_) => 0,
            KVal::Ptr(a, _) => a,
        }
    }

    /// Operand `r` as a general register, or `Err(imm)` for a constant / tag-only value.
    #[inline(always)]
    fn gop(&mut self, r: Ref, hint: u8, avoid: u16) -> R<Result<u8, i64>> {
        if r < REF_BIAS {
            return Ok(Err(self.kbits(r) as i64));
        }
        let i = idx(r);
        if nilish(self.ir.ins[i].t) {
            return Ok(Err(0));
        }
        Ok(Ok(self.reg(i, hint, avoid)?))
    }

    /// The hardware register of an operand (a constant goes to `scratch` through `q`).
    fn hw(q: &mut Seq, o: Result<u8, i64>, scratch: u8) -> u8 {
        match o {
            Ok(v) => HW[usize::from(v)],
            Err(k) => {
                q.mov_ri(scratch, k as u64);
                scratch
            }
        }
    }

    #[inline(always)]
    fn av(o: &Result<u8, i64>) -> u16 {
        match o {
            Ok(v) => 1 << v,
            Err(_) => 0,
        }
    }

    // ---- the pass ----
    fn run(&mut self, inp: &In) -> R<()> {
        let n = self.ir.ins.len();
        // the tail first (it is the end of the code)
        self.tail(inp)?;
        let mut i = n;
        while i > 0 {
            i -= 1;
            self.ins(i)?;
        }
        self.entry(inp)?;
        Ok(())
    }

    fn guard(&mut self, q: &mut Seq, cc: u8, snap: u32) -> R<()> {
        self.guard_k(q, cc, snap, 0)
    }

    fn guard_k(&mut self, q: &mut Seq, cc: u8, snap: u32, kind: usize) -> R<()> {
        self.snap_mark(snap)?;
        let off = self.stub(snap, kind);
        q.jcc_stub(cc, off, snap);
        self.guards += 1;
        Ok(())
    }

    fn ins(&mut self, i: usize) -> R<()> {
        let ins = self.ir.ins[i];
        let snap = aux_snap(ins.aux);
        let bits = aux_bits(ins.aux);
        // a pure instruction whose value nothing reads (it was fused into its user, or is dead) emits nothing
        if self.sc.r[i] == NR
            && self.sc.s[i] == NS
            && matches!(
                ins.op,
                TOp::Kint
                    | TOp::Knum
                    | TOp::Kpri
                    | TOp::Kptr
                    | TOp::Add
                    | TOp::Sub
                    | TOp::Mul
                    | TOp::Band
                    | TOp::Bor
                    | TOp::Bxor
                    | TOp::Neg
                    | TOp::Bnot
                    | TOp::Fadd
                    | TOp::Fsub
                    | TOp::Fmul
                    | TOp::Fdiv
                    | TOp::Fneg
                    | TOp::Fabs
                    | TOp::Fsqrt
                    | TOp::Ffloor
                    | TOp::Fmin
                    | TOp::Fmax
                    | TOp::ConvNumInt
                    | TOp::Fload
                    | TOp::Xload
            )
        {
            return Ok(());
        }
        match ins.op {
            TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr => {
                let d = self.def(i)?;
                let mut q = Seq::new();
                let b = if ins.op == TOp::Kpri {
                    0
                } else {
                    self.kbits(ins.a)
                };
                if self.is_x(i) {
                    q.mov_ri(RAX, b);
                    q.sse_rr(0x66, 0x6E, d, RAX, true);
                } else {
                    q.mov_ri(HW[usize::from(d)], b);
                }
                self.flush(&q);
            }
            TOp::Sload => {
                if bits & (SLOAD_CARRIED | SLOAD_ANYNUM) != 0 {
                    return Err(Why::Feature("carried"));
                }
                let t = ins.t;
                let d = if nilish(t) { 7 } else { self.def(i)? };
                let mut q = Seq::new();
                let slot = if ins.a == super::record::FUNC_SLOT {
                    -16
                } else {
                    i32::from(ins.a) * 16
                };
                if bits & 1 != 0 {
                    let kind =
                        usize::from(!self.side && self.ir.loop_at.is_none_or(|l| i < idx(l)));
                    if t == Ty::Nil {
                        q.ld(1, RAX, RBX, slot);
                        q.alu_ri(4, RAX, 0x0F);
                        self.guard_k(&mut q, CC_NE, snap, kind)?;
                    } else if let Some(tag) = exit::tag_of(t) {
                        q.cmp_mi(1, RBX, slot, i32::from(tag));
                        self.guard_k(&mut q, CC_NE, snap, kind)?;
                    } else {
                        return Err(Why::Feature("sload-type"));
                    }
                }
                if !nilish(t) {
                    if self.is_x(i) {
                        q.movsd_ld(d, RBX, slot + 8);
                    } else {
                        q.ld(8, HW[usize::from(d)], RBX, slot + 8);
                    }
                }
                self.flush(&q);
            }
            TOp::Add | TOp::Sub | TOp::Mul | TOp::Band | TOp::Bor | TOp::Bxor => {
                let d = self.def(i)?;
                let dh = HW[usize::from(d)];
                let (a, b) = (ins.a, ins.b);
                let comm = ins.op != TOp::Sub;
                // the second operand first, so that the first (at its last use) can take the destination's register
                let bo = self.gop(b, NR, 1 << d)?;
                let hint = if d != 7 { d } else { NR };
                let ao = self.gop(a, hint, Self::av(&bo))?;
                let mut q = Seq::new();
                let op = match ins.op {
                    TOp::Add => 0,
                    TOp::Sub => 5,
                    TOp::Band => 4,
                    TOp::Bor => 1,
                    TOp::Bxor => 6,
                    _ => 9,
                };
                match (ao, bo) {
                    (Err(x), Err(y)) => {
                        let v = match ins.op {
                            TOp::Add => x.wrapping_add(y),
                            TOp::Sub => x.wrapping_sub(y),
                            TOp::Mul => x.wrapping_mul(y),
                            TOp::Band => x & y,
                            TOp::Bor => x | y,
                            _ => x ^ y,
                        };
                        q.mov_ri(dh, v as u64);
                    }
                    (Ok(ar), Err(y)) => {
                        q.mov_rr(dh, HW[usize::from(ar)]);
                        if op == 9 {
                            q.mov_ri(RAX, y as u64);
                            q.imul_rr(dh, RAX);
                        } else if let Ok(y32) = i32::try_from(y) {
                            q.alu_ri(op, dh, y32);
                        } else {
                            q.mov_ri(RAX, y as u64);
                            q.alu_rr(op, dh, RAX);
                        }
                    }
                    (Err(x), Ok(br)) => {
                        if comm {
                            q.mov_rr(dh, HW[usize::from(br)]);
                            if op == 9 {
                                q.mov_ri(RAX, x as u64);
                                q.imul_rr(dh, RAX);
                            } else if let Ok(x32) = i32::try_from(x) {
                                q.alu_ri(op, dh, x32);
                            } else {
                                q.mov_ri(RAX, x as u64);
                                q.alu_rr(op, dh, RAX);
                            }
                        } else {
                            q.mov_ri(RAX, x as u64);
                            q.alu_rr(op, RAX, HW[usize::from(br)]);
                            q.mov_rr(dh, RAX);
                        }
                    }
                    (Ok(ar), Ok(br)) => {
                        let (ah, bh) = (HW[usize::from(ar)], HW[usize::from(br)]);
                        if dh == bh && dh != ah {
                            if comm {
                                self.rr_op(&mut q, op, dh, ah);
                            } else {
                                q.mov_rr(RAX, ah);
                                q.alu_rr(op, RAX, bh);
                                q.mov_rr(dh, RAX);
                            }
                        } else {
                            q.mov_rr(dh, ah);
                            self.rr_op(&mut q, op, dh, bh);
                        }
                    }
                }
                self.flush(&q);
            }
            TOp::Neg | TOp::Bnot => {
                let d = self.def(i)?;
                let dh = HW[usize::from(d)];
                let ao = self.gop(ins.a, if d != 7 { d } else { NR }, 0)?;
                let mut q = Seq::new();
                match ao {
                    Ok(a) => {
                        q.mov_rr(dh, HW[usize::from(a)]);
                        q.un(if ins.op == TOp::Neg { 3 } else { 2 }, dh);
                    }
                    Err(k) => {
                        let v = if ins.op == TOp::Neg {
                            k.wrapping_neg()
                        } else {
                            !k
                        };
                        q.mov_ri(dh, v as u64);
                    }
                }
                self.flush(&q);
            }
            TOp::Shl | TOp::Shr => {
                if ins.b >= REF_BIAS || ins.b == NOREF {
                    return Err(Why::Feature("varshift"));
                }
                let c = self.kbits(ins.b) as i64;
                if !(0..64).contains(&c) {
                    return Err(Why::Feature("shiftrange"));
                }
                let d = self.def(i)?;
                let dh = HW[usize::from(d)];
                let ao = self.gop(ins.a, if d != 7 { d } else { NR }, 0)?;
                let mut q = Seq::new();
                match ao {
                    Ok(a) => q.mov_rr(dh, HW[usize::from(a)]),
                    Err(k) => q.mov_ri(dh, k as u64),
                }
                q.shi(if ins.op == TOp::Shl { 4 } else { 5 }, dh, c as u8);
                self.flush(&q);
            }
            TOp::Idiv | TOp::Mod => {
                // rdx is the remainder register: whoever holds it is reloaded behind the division
                if self.own_g[8] != 0 {
                    self.evict(false, 8)?;
                }
                let d = self.def(i)?;
                let dh = HW[usize::from(d)];
                let bo = self.gop(ins.b, NR, 1 << 8)?;
                let ao = self.gop(ins.a, NR, 1 << 8 | Self::av(&bo))?;
                let mut q = Seq::new();
                match ao {
                    Ok(a) => q.mov_rr(RAX, HW[usize::from(a)]),
                    Err(k) => q.mov_ri(RAX, k as u64),
                }
                let b = Self::hw(&mut q, bo, RCX);
                q.alu_ri(7, b, 0);
                self.guard(&mut q, CC_E, snap)?;
                q.u8(0x48);
                q.u8(0x99); // cqo
                q.rex(true, 0, 0, b, false);
                q.u8(0xF7);
                q.rr(7, b); // idiv b
                q.test_rr(RDX, RDX);
                let j = q.j8(CC_E);
                q.push(RDX);
                q.alu_rr(6, RDX, b);
                q.pop(RDX);
                let j2 = q.j8(CC_NS);
                if ins.op == TOp::Idiv {
                    q.alu_ri(5, RAX, 1);
                } else {
                    q.alu_rr(0, RDX, b);
                }
                q.bind8(j2);
                q.bind8(j);
                q.mov_rr(dh, if ins.op == TOp::Idiv { RAX } else { RDX });
                self.flush(&q);
            }
            TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv | TOp::Fmin | TOp::Fmax => {
                let d = self.def(i)?;
                let bx = if ins.b >= REF_BIAS {
                    Some(self.reg(idx(ins.b), NR, 1 << d)?)
                } else {
                    None
                };
                let ax = if ins.a >= REF_BIAS {
                    let avoid = bx.map_or(0, |b| 1u16 << b);
                    Some(self.reg(idx(ins.a), if d != XS { d } else { NR }, avoid)?)
                } else {
                    None
                };
                let mut q = Seq::new();
                let op = match ins.op {
                    TOp::Fadd => 0x58,
                    TOp::Fsub => 0x5C,
                    TOp::Fmul => 0x59,
                    TOp::Fdiv => 0x5E,
                    TOp::Fmin => 0x5D,
                    _ => 0x5F,
                };
                let bsrc = match bx {
                    Some(b) => b,
                    None => {
                        q.mov_ri(RAX, self.kbits(ins.b));
                        q.sse_rr(0x66, 0x6E, XS2, RAX, true);
                        XS2
                    }
                };
                match ax {
                    Some(a) => {
                        if d == bsrc && d != a {
                            q.movsd_rr(XS, a);
                            q.sse_rr(0xF2, op, XS, bsrc, false);
                            q.movsd_rr(d, XS);
                        } else {
                            q.movsd_rr(d, a);
                            q.sse_rr(0xF2, op, d, bsrc, false);
                        }
                    }
                    None => {
                        q.mov_ri(RAX, self.kbits(ins.a));
                        q.sse_rr(0x66, 0x6E, XS, RAX, true);
                        q.sse_rr(0xF2, op, XS, bsrc, false);
                        q.movsd_rr(d, XS);
                    }
                }
                self.flush(&q);
            }
            TOp::Fneg | TOp::Fabs | TOp::Fsqrt | TOp::Ffloor => {
                let d = self.def(i)?;
                let mut q = Seq::new();
                if ins.a < REF_BIAS {
                    q.mov_ri(RAX, self.kbits(ins.a));
                    q.sse_rr(0x66, 0x6E, d, RAX, true);
                } else {
                    let a = self.reg(idx(ins.a), if d != XS { d } else { NR }, 0)?;
                    q.movsd_rr(d, a);
                }
                match ins.op {
                    TOp::Fneg | TOp::Fabs => {
                        // xorpd / andpd with a pool constant (`[r15 + fpool]`)
                        let off = self.env.fpool_off + if ins.op == TOp::Fneg { 0 } else { 8 };
                        q.u8(0x66);
                        q.rex(false, d, 0, R15, false);
                        q.u8(0x0F);
                        q.u8(if ins.op == TOp::Fneg { 0x57 } else { 0x54 });
                        q.mem(d, R15, off);
                    }
                    TOp::Fsqrt => q.sse_rr(0xF2, 0x51, d, d, false),
                    _ => {
                        q.u8(0x66);
                        q.rex(false, d, 0, d, false);
                        q.u8(0x0F);
                        q.u8(0x3A);
                        q.u8(0x0B);
                        q.rr(d, d);
                        q.u8(9);
                    }
                }
                self.flush(&q);
            }
            TOp::ConvNumInt => {
                let d = self.def(i)?;
                let ao = self.gop(ins.a, NR, 0)?;
                let mut q = Seq::new();
                let a = Self::hw(&mut q, ao, RAX);
                q.sse_rr(0xF2, 0x2A, d, a, true);
                self.flush(&q);
            }
            TOp::F2iExact => {
                let d = self.def(i)?;
                let mut q = Seq::new();
                let a = if ins.a < REF_BIAS {
                    q.mov_ri(RAX, self.kbits(ins.a));
                    q.sse_rr(0x66, 0x6E, XS, RAX, true);
                    XS
                } else {
                    self.reg(idx(ins.a), NR, 0)?
                };
                q.sse_rr(0xF2, 0x2C, RAX, a, true);
                q.sse_rr(0xF2, 0x2A, XS2, RAX, true);
                q.sse_rr(0x66, 0x2E, a, XS2, false);
                self.guard(&mut q, CC_NE, snap)?;
                self.guard(&mut q, CC_P, snap)?;
                q.mov_rr(HW[usize::from(d)], RAX);
                self.flush(&q);
            }
            TOp::Eq | TOp::Ne | TOp::Lt | TOp::Le | TOp::Gt | TOp::Ge | TOp::Ult | TOp::Uge => {
                self.icmp(i)?;
            }
            TOp::Fcmp => {
                let cc = bits & 15;
                let expect = bits >> 4 & 1 != 0;
                let mut q = Seq::new();
                let b = if ins.b < REF_BIAS {
                    q.mov_ri(RAX, self.kbits(ins.b));
                    q.sse_rr(0x66, 0x6E, XS2, RAX, true);
                    XS2
                } else {
                    self.reg(idx(ins.b), NR, 0)?
                };
                let a = if ins.a < REF_BIAS {
                    q.mov_ri(RAX, self.kbits(ins.a));
                    q.sse_rr(0x66, 0x6E, XS, RAX, true);
                    XS
                } else {
                    self.reg(idx(ins.a), NR, 1 << b.min(15))?
                };
                // 0 Eq, 1 Ne, 2 Lt, 3 Le, 4 Gt, 5 Ge
                match (cc, expect) {
                    (0, true) | (1, false) => {
                        q.sse_rr(0x66, 0x2E, a, b, false);
                        self.guard(&mut q, CC_NE, snap)?;
                        self.guard(&mut q, CC_P, snap)?;
                    }
                    (0, false) | (1, true) => {
                        q.sse_rr(0x66, 0x2E, a, b, false);
                        let j = q.j8(CC_P);
                        self.guard(&mut q, CC_E, snap)?;
                        q.bind8(j);
                    }
                    _ => {
                        // a < b is b > a (ja), a <= b is b >= a (jae); the negated forms are the complements
                        q.sse_rr(
                            0x66,
                            0x2E,
                            if cc == 2 || cc == 3 { b } else { a },
                            if cc == 2 || cc == 3 { a } else { b },
                            false,
                        );
                        let strict = cc == 2 || cc == 4;
                        let c = match (strict, expect) {
                            (true, true) => CC_BE,
                            (false, true) => CC_B,
                            (true, false) => CC_A,
                            (false, false) => CC_AE,
                        };
                        self.guard(&mut q, c, snap)?;
                    }
                }
                self.flush(&q);
            }
            TOp::Eqref => {
                let ao = self.gop(ins.a, NR, 0)?;
                let bo = self.gop(ins.b, NR, Self::av(&ao))?;
                let mut q = Seq::new();
                match (ao, bo) {
                    (Ok(a), Ok(b)) => q.alu_rr(7, HW[usize::from(a)], HW[usize::from(b)]),
                    (Ok(a), Err(k)) => {
                        if let Ok(k32) = i32::try_from(k) {
                            q.alu_ri(7, HW[usize::from(a)], k32);
                        } else {
                            q.mov_ri(RAX, k as u64);
                            q.alu_rr(7, HW[usize::from(a)], RAX);
                        }
                    }
                    (Err(k), Ok(b)) => {
                        q.mov_ri(RAX, k as u64);
                        q.alu_rr(7, HW[usize::from(b)], RAX);
                    }
                    (Err(_), Err(_)) => {}
                }
                self.guard(&mut q, CC_NE, snap)?;
                self.flush(&q);
            }
            TOp::Fload => {
                let d = self.def(i)?;
                let t = self.gop(ins.a, if d != 7 { d } else { NR }, 0)?;
                let (w, off) = match ins.b {
                    b if b == Field::Asize as Ref => (4, table::ASIZE),
                    b if b == Field::Array as Ref => (8, table::ARRAY),
                    b if b == Field::Metatable as Ref => (8, table::METATABLE),
                    b if b == Field::Flags as Ref => (1, table::FLAGS),
                    b if b == Field::Lsizenode as Ref => (1, table::LSIZENODE),
                    b if b == Field::Node as Ref => (8, table::NODE),
                    _ => return Err(Why::Feature("field")),
                };
                let mut q = Seq::new();
                let tb = Self::hw(&mut q, t, RAX);
                q.ld(w, HW[usize::from(d)], tb, off as i32);
                self.flush(&q);
            }
            TOp::Aref | TOp::Uref => {}
            TOp::Phi => self.phi(i)?,
            TOp::Loop => self.loop_marker()?,
            TOp::Aload => self.aload(i)?,
            TOp::Astore => self.astore(i)?,
            TOp::Uload | TOp::Ustore | TOp::Uvrel | TOp::Uvge => self.uop(i)?,
            TOp::Hrefk => self.hrefk(i)?,
            TOp::Hshape => {
                // S4 (`shapemin`): a guard that covers too few keys is not assembled
                if self.sc.shape_dropped.contains(&ins.a) {
                    return Ok(());
                }
                let nv = self.gop(ins.a, NR, 0)?;
                let mut q = Seq::new();
                let nb = Self::hw(&mut q, nv, RAX);
                q.cmp_mi(8, nb, -16, self.kbits(ins.b) as i32);
                self.guard_k(&mut q, CC_NE, snap, 3)?;
                self.flush(&q);
            }
            TOp::Hmiss => {
                let nv = self.gop(ins.a, NR, 0)?;
                let (nidx, delta) = hmiss_unpack(bits);
                let off = (nidx as usize * node::SIZE) as i32;
                let mut q = Seq::new();
                let nb = Self::hw(&mut q, nv, RAX);
                q.cmp_mi(1, nb, off + node::KEY_TT as i32, 0x44);
                let j = q.j8(CC_NE);
                q.mov_ri(RCX, self.kbits(ins.b));
                q.alu_rm(7, RCX, nb, off + node::KEY as i32);
                self.guard(&mut q, CC_E, snap)?;
                q.bind8(j);
                q.cmp_mi(4, nb, off + node::NEXT as i32, delta);
                self.guard(&mut q, CC_NE, snap)?;
                self.flush(&q);
            }
            TOp::Hload => self.hload(i)?,
            TOp::Hstore => self.hstore(i)?,
            TOp::Hrefv => {
                if bits & (HREF_DYN | HREF_NIL | HREF_ABS) != 0 {
                    return Err(Why::Feature("hrefv-flags"));
                }
                let d = self.def(i)?;
                let dh = HW[usize::from(d)];
                let nv = self.gop(ins.a, NR, 1 << d)?;
                let kv = self.gop(ins.b, NR, 1 << d | Self::av(&nv))?;
                let mut q = Seq::new();
                let nb = Self::hw(&mut q, nv, RDX);
                let kb = Self::hw(&mut q, kv, RCX);
                // main position: node = nv + (hash & mask) * 24, then the chain
                q.ld(4, RAX, kb, rn_core::jit_layout::string::SHORT_HASH as i32);
                q.alu_ri(4, RAX, ((1u32 << (bits & 0x1F)) - 1) as i32);
                q.lea(RAX, RAX, 0);
                q.shi(4, RAX, 3);
                q.mov_rr(dh, nb);
                q.alu_rr(0, dh, RAX);
                let top = q.n;
                q.alu_rm(7, kb, dh, node::KEY as i32);
                let jf = q.j8(CC_E);
                q.ld(4, RAX, dh, node::NEXT as i32);
                q.alu_ri(7, RAX, 0);
                self.guard(&mut q, CC_E, snap)?;
                q.shi(4, RAX, 3);
                q.alu_rr(0, dh, RAX);
                q.u8(0xEB);
                q.u8((top as isize - (q.n as isize + 1)) as u8);
                q.bind8(jf);
                self.flush(&q);
            }
            TOp::Tbar => self.tbar(i)?,
            TOp::Budget => {
                let n = i32::from(ins.a);
                let mut q = Seq::new();
                if let Some(r) = self.env.budget_reg {
                    let rh = HW[usize::from(r)];
                    q.rex(true, 0, 0, rh, false);
                    q.u8(0x81);
                    q.rr(5, rh);
                    q.u32(n as u32);
                    // jl to a cold block: add r, n; jmp stub
                    self.snap_mark(snap)?;
                    let st = self.stub(snap, 0);
                    let cold = self.sc.region.len() as u32;
                    {
                        let g = &mut self.sc.region;
                        g.push(0x48 | (rh >> 3));
                        g.push(0x81);
                        g.push(0xC0 | (rh & 7));
                        g.extend_from_slice(&(n as u32).to_le_bytes());
                        g.push(0xE9);
                        let rel = i64::from(st) - (g.len() as i64 + 4);
                        g.extend_from_slice(&(rel as i32).to_le_bytes());
                    }
                    q.jcc_stub(CC_L, cold, u32::MAX);
                    self.guards += 1;
                } else {
                    q.ld(4, RAX, R15, 0);
                    q.alu_ri(7, RAX, n);
                    self.guard(&mut q, CC_L, snap)?;
                    q.alu_ri(5, RAX, n);
                    q.st(4, R15, 0, RAX);
                }
                self.flush(&q);
            }
            TOp::Poll => {
                let mut q = Seq::new();
                if let Some(off) = self.env.poll_off {
                    q.cmp_mi(1, R15, off, 0);
                } else {
                    q.mov_ri(RAX, self.env.interrupt);
                    q.cmp_mi(1, RAX, 0, 0);
                }
                self.guard_k(&mut q, CC_NE, snap, 2)?;
                self.flush(&q);
            }
            TOp::Tvirt => {
                let mut q = Seq::new();
                q.mov_ri(RAX, self.env.vcell);
                q.rex(true, 0, 0, RAX, false);
                q.u8(0x81);
                q.mem(0, RAX, 0);
                q.u32(ins.aux);
                self.flush(&q);
            }
            TOp::Xload => {
                let d = if nilish(ins.t) { 7 } else { self.def(i)? };
                if !nilish(ins.t) {
                    let mut q = Seq::new();
                    let off = super::exit_area::FROM_R15
                        + (super::exit_area::RP + 8 * usize::from(ins.a)) as i32;
                    if self.is_x(i) {
                        q.movsd_ld(d, R15, off);
                    } else {
                        q.ld(8, HW[usize::from(d)], R15, off);
                    }
                    self.flush(&q);
                }
            }
            TOp::Sstore => {
                let slot = i32::from(ins.aux as u16) * 16;
                let mut q = Seq::new();
                self.store_val(&mut q, RBX, slot + 8, ins.a)?;
                if let Some(tag) = exit::tag_of(self.ir.ty_of(ins.a)) {
                    q.sti(1, RBX, slot, i32::from(tag));
                }
                self.flush(&q);
            }
            TOp::Tlen
            | TOp::Tnew
            | TOp::Newref
            | TOp::Tset
            | TOp::Lib
            | TOp::Calln
            | TOp::Snew
            | TOp::Concat
            | TOp::Strto
            | TOp::Tnext => {
                self.call(i)?;
            }
            TOp::Atouch => {
                // 5.5: the "float array" guard of the table / the clear of its flag: a byte test and a conditional jump
                let t = self.gop(ins.a, NR, 0)?;
                let mut q = Seq::new();
                let tb = Self::hw(&mut q, t, RAX);
                if ins.flags & F_GUARD != 0 {
                    q.tst_mi(tb, table::FLAGS as i32, table::BITFARR);
                    self.guard(&mut q, CC_E, snap)?;
                } else {
                    q.rex(false, 0, 0, tb, false);
                    q.u8(0x80);
                    q.mem(4, tb, table::FLAGS as i32);
                    q.u8(!table::BITFARR);
                }
                self.flush(&q);
            }
            TOp::Retf => {
                // N2b: the returning frame's callstatus, its caller's kind and saved pc (and, with `k`, no tbc / open upvalue), then the pop
                let mut q = Seq::new();
                q.ld(4, RAX, R13, callinfo::CALLSTATUS as i32);
                q.alu_ri(4, RAX, RETF_CS_MASK as i32);
                q.alu_ri(7, RAX, (bits & 0xFF) as i32);
                self.guard(&mut q, CC_NE, snap)?;
                q.ld(8, RAX, R13, callinfo::PREVIOUS as i32);
                q.ld(4, RDX, RAX, callinfo::CALLSTATUS as i32);
                q.tst_mi(RAX, callinfo::CALLSTATUS as i32, callinfo::CIST_C as u8);
                self.guard(&mut q, CC_NE, snap)?;
                q.mov_ri(RCX, self.kbits(ins.a));
                q.alu_rm(7, RCX, RAX, callinfo::SAVEDPC as i32);
                self.guard(&mut q, CC_NE, snap)?;
                if bits & RETF_K != 0 {
                    q.ld(8, RDX, R12, 0x58);
                    q.alu_rr(7, RDX, RBX);
                    self.guard(&mut q, CC_AE, snap)?;
                }
                q.mov_rr(R13, RAX);
                q.alu_ri(5, RBX, 16 * i32::from(ins.b));
                q.ld(8, 14, R13, callinfo::KCACHE as i32);
                self.flush(&q);
            }
            TOp::Lroot => {
                let mut q = Seq::new();
                q.alu_rm(
                    7,
                    R13,
                    R15,
                    super::exit_area::FROM_R15 + super::exit_area::LAZY_ROOT as i32,
                );
                self.guard(&mut q, CC_E, snap)?;
                self.flush(&q);
            }
            TOp::Tailf => {
                let mut q = Seq::new();
                if ins.aux != u32::MAX {
                    let c = self.gop(ins.a, NR, 0)?;
                    let cb = Self::hw(&mut q, c, RCX);
                    q.st(8, RBX, -8, cb);
                    q.sti(1, RBX, -16, i32::from(exit::tag_of(Ty::Lcf).unwrap_or(0)));
                    q.lea(RAX, RBX, 16 * (1 + ins.aux as i32));
                    q.st(8, R13, callinfo::TOP as i32, RAX);
                    q.mov_ri(RAX, self.kbits(ins.b));
                    q.st(8, R13, callinfo::SAVEDPC as i32, RAX);
                    q.alu_ri(1, RAX, 0);
                }
                q.ld(4, RAX, R13, callinfo::CALLSTATUS as i32);
                q.alu_ri(1, RAX, callinfo::CIST_TAIL as i32);
                q.st(4, R13, callinfo::CALLSTATUS as i32, RAX);
                if ins.aux != u32::MAX {
                    q.ld(8, 14, R13, callinfo::KCACHE as i32);
                }
                self.flush(&q);
            }
        }
        Ok(())
    }

    fn rr_op(&self, q: &mut Seq, op: u8, d: u8, s: u8) {
        if op == 9 {
            q.imul_rr(d, s);
        } else {
            q.alu_rr(op, d, s);
        }
    }

    fn icmp(&mut self, i: usize) -> R<()> {
        let ins = self.ir.ins[i];
        let snap = aux_snap(ins.aux);
        let mut op = ins.op;
        let (mut a, mut b) = (ins.a, ins.b);
        if a < REF_BIAS && b >= REF_BIAS {
            std::mem::swap(&mut a, &mut b);
            op = swap_op(op);
        }
        // an `FLOAD` right before the compare with a constant: one `cmp [t + off], imm`
        if a >= REF_BIAS && b < REF_BIAS && idx(a) + 1 == i {
            let f = self.ir.ins[idx(a)];
            if f.op == TOp::Fload && self.sc.r[idx(a)] == NR && self.sc.s[idx(a)] == NS {
                let k = self.kbits(b) as i64;
                let fld = match f.b {
                    x if x == Field::Flags as Ref => Some((1u8, table::FLAGS)),
                    x if x == Field::Lsizenode as Ref => Some((1u8, table::LSIZENODE)),
                    x if x == Field::Asize as Ref => Some((4u8, table::ASIZE)),
                    x if x == Field::Metatable as Ref => Some((8u8, table::METATABLE)),
                    _ => None,
                };
                if let (Ok(k32), Some((w, off))) = (i32::try_from(k), fld) {
                    let t = self.gop(f.a, NR, 0)?;
                    let mut q = Seq::new();
                    let tb = Self::hw(&mut q, t, RAX);
                    q.cmp_mi(w, tb, off as i32, k32);
                    self.guard(&mut q, fail_cc(op), snap)?;
                    self.flush(&q);
                    return Ok(());
                }
            }
        }
        let bo = self.gop(b, NR, 0)?;
        let ao = self.gop(a, NR, Self::av(&bo))?;
        let mut q = Seq::new();
        match (ao, bo) {
            (Ok(av), Ok(bv)) => q.alu_rr(7, HW[usize::from(av)], HW[usize::from(bv)]),
            (Ok(av), Err(k)) => {
                if let Ok(k32) = i32::try_from(k) {
                    q.alu_ri(7, HW[usize::from(av)], k32);
                } else {
                    q.mov_ri(RAX, k as u64);
                    q.alu_rr(7, HW[usize::from(av)], RAX);
                }
            }
            (Err(k), Ok(bv)) => {
                q.mov_ri(RAX, k as u64);
                q.alu_rr(7, RAX, HW[usize::from(bv)]);
            }
            (Err(_), Err(_)) => return Ok(()),
        }
        self.guard(&mut q, fail_cc(op), snap)?;
        self.flush(&q);
        Ok(())
    }

    /// The base register (hardware) and displacement of a node address ref: an `HREFK` folds to `[nodevec + idx * size]`.
    fn node_addr(&mut self, r: Ref, q: &mut Seq, avoid: u16) -> R<(u8, i32)> {
        let h = *self.ir.at(r);
        if h.op == TOp::Hrefk {
            let off = (hrefk_idx(aux_bits(h.aux)) as usize * node::SIZE) as i32;
            let nv = self.gop(h.a, NR, avoid)?;
            Ok((Self::hw(q, nv, RCX), off))
        } else {
            let v = self.reg(idx(r), NR, avoid)?;
            Ok((HW[usize::from(v)], 0))
        }
    }

    fn hrefk(&mut self, i: usize) -> R<()> {
        let ins = self.ir.ins[i];
        let bits = aux_bits(ins.aux);
        if bits & HREFK_COVERED != 0 && !self.sc.shape_dropped.contains(&ins.a) {
            return Ok(());
        }
        let off = (hrefk_idx(bits) as usize * node::SIZE) as i32;
        let nv = self.gop(ins.a, NR, 0)?;
        let mut q = Seq::new();
        let nb = Self::hw(&mut q, nv, RAX);
        // key tag (short string) and key address
        q.cmp_mi(1, nb, off + node::KEY_TT as i32, 0x44);
        self.guard(&mut q, CC_NE, aux_snap(ins.aux))?;
        q.mov_ri(RCX, self.kbits(ins.b));
        q.alu_rm(7, RCX, nb, off + node::KEY as i32);
        self.guard(&mut q, CC_NE, aux_snap(ins.aux))?;
        self.flush(&q);
        Ok(())
    }

    fn hload(&mut self, i: usize) -> R<()> {
        let ins = self.ir.ins[i];
        let bits = aux_bits(ins.aux);
        if bits & (HLOAD_WIDEN | HLOAD_KIND) != 0 || ins.flags & F_DYN != 0 {
            return Err(Why::Feature("dynnum"));
        }
        let d = if nilish(ins.t) { 7 } else { self.def(i)? };
        let mut q = Seq::new();
        let (nb, off) = self.node_addr(ins.a, &mut q, 1 << d)?;
        let (tt, vo) = if bits & 2 != 0 {
            (node::KEY_TT, node::KEY)
        } else {
            (node::VAL_TT, node::VAL)
        };
        if bits & 1 != 0 {
            if ins.t == Ty::Nil {
                q.ld(1, RAX, nb, off + tt as i32);
                q.alu_ri(4, RAX, 0x0F);
                self.guard(&mut q, CC_NE, aux_snap(ins.aux))?;
            } else if let Some(tag) = exit::tag_of(ins.t) {
                q.cmp_mi(1, nb, off + tt as i32, i32::from(tag));
                self.guard(&mut q, CC_NE, aux_snap(ins.aux))?;
            } else {
                return Err(Why::Feature("hload-type"));
            }
        }
        if !nilish(ins.t) {
            if self.is_x(i) {
                q.movsd_ld(d, nb, off + vo as i32);
            } else {
                q.ld(8, HW[usize::from(d)], nb, off + vo as i32);
            }
        }
        self.flush(&q);
        Ok(())
    }

    fn hstore(&mut self, i: usize) -> R<()> {
        let ins = self.ir.ins[i];
        if ins.flags & F_DYN != 0 {
            return Err(Why::Feature("dynnum"));
        }
        let mut q = Seq::new();
        let (nb, off) = self.node_addr(ins.a, &mut q, 0)?;
        if ins.flags & F_GUARD != 0 && aux_bits(ins.aux) & 1 != 0 {
            q.ld(1, RAX, nb, off + node::VAL_TT as i32);
            q.alu_ri(4, RAX, 0x0F);
            self.guard(&mut q, CC_E, aux_snap(ins.aux))?;
        }
        let t = self.ir.ty_of(ins.b);
        let Some(tag) = exit::tag_of(t) else {
            return Err(Why::Feature("hstore-type"));
        };
        q.sti(1, nb, off + node::VAL_TT as i32, i32::from(tag));
        self.store_val(&mut q, nb, off + node::VAL as i32, ins.b)?;
        self.flush(&q);
        Ok(())
    }

    /// Stores the payload of value `r` to `[base + disp]` (nothing for nil / booleans: their payload is never read).
    fn store_val(&mut self, q: &mut Seq, base: u8, disp: i32, r: Ref) -> R<()> {
        let t = self.ir.ty_of(r);
        if nilish(t) {
            return Ok(());
        }
        if r < REF_BIAS {
            let k = self.kbits(r) as i64;
            if let Ok(k32) = i32::try_from(k) {
                q.sti(8, base, disp, k32);
            } else {
                q.mov_ri(RDX, k as u64);
                q.st(8, base, disp, RDX);
            }
            return Ok(());
        }
        if t == Ty::Num {
            let x = self.reg(idx(r), NR, 0)?;
            q.movsd_st(base, disp, x);
        } else {
            let v = self.reg(idx(r), NR, 0)?;
            q.st(8, base, disp, HW[usize::from(v)]);
        }
        Ok(())
    }

    fn aload(&mut self, i: usize) -> R<()> {
        let ins = self.ir.ins[i];
        let bits = aux_bits(ins.aux);
        let ar = *self.ir.at(ins.a);
        let d = if nilish(ins.t) && bits & 1 == 0 {
            7
        } else {
            self.def(i)?
        };
        let base = self.gop(ar.a, NR, 1 << d)?;
        let mut q = Seq::new();
        let bb = Self::hw(&mut q, base, RCX);
        let mut vh = NR;
        let mut disp_pay = 0;
        let disp_tag;
        if ar.b < REF_BIAS {
            let u = self.kbits(ar.b) as i64;
            disp_pay = (-8 * (u + 1)) as i32;
            disp_tag = (4 + u) as i32;
        } else {
            let v = self.gop(ar.b, NR, 1 << d | Self::av(&base))?;
            vh = Self::hw(&mut q, v, RDX);
            disp_tag = 4;
        }
        if bits & 1 != 0 {
            let tag = if ins.t == Ty::Nil {
                0
            } else {
                exit::tag_of(ins.t).ok_or(Why::Feature("aload-type"))?
            };
            if vh == NR {
                q.cmp_mi(1, bb, disp_tag, i32::from(tag));
            } else {
                q.rex(false, 0, vh, bb, false);
                q.u8(0x80);
                q.sib(7, bb, vh, 0, disp_tag);
                q.u8(tag);
            }
            self.guard(&mut q, CC_NE, aux_snap(ins.aux))?;
        }
        if !nilish(ins.t) {
            if vh == NR {
                if self.is_x(i) {
                    q.movsd_ld(d, bb, disp_pay);
                } else {
                    q.ld(8, HW[usize::from(d)], bb, disp_pay);
                }
            } else {
                q.mov_rr(RAX, vh);
                q.un(2, RAX);
                if self.is_x(i) {
                    q.u8(0xF2);
                    q.rex(false, d, RAX, bb, false);
                    q.u8(0x0F);
                    q.u8(0x10);
                    q.sib(d, bb, RAX, 3, 0);
                } else {
                    q.rex(true, HW[usize::from(d)], RAX, bb, false);
                    q.u8(0x8B);
                    q.sib(HW[usize::from(d)], bb, RAX, 3, 0);
                }
            }
        }
        self.flush(&q);
        Ok(())
    }

    fn astore(&mut self, i: usize) -> R<()> {
        let ins = self.ir.ins[i];
        let ar = *self.ir.at(ins.a);
        let base = self.gop(ar.a, NR, 0)?;
        let mut q = Seq::new();
        let bb = Self::hw(&mut q, base, RCX);
        let t = self.ir.ty_of(ins.b);
        let tag = exit::tag_of(t).ok_or(Why::Feature("astore-type"))?;
        if ar.b < REF_BIAS {
            let u = self.kbits(ar.b) as i64;
            q.sti(1, bb, (4 + u) as i32, i32::from(tag));
            self.store_val(&mut q, bb, (-8 * (u + 1)) as i32, ins.b)?;
        } else {
            let v = self.gop(ar.b, NR, Self::av(&base))?;
            let vh = Self::hw(&mut q, v, RDX);
            q.rex(false, 0, vh, bb, false);
            q.u8(0xC6);
            q.sib(0, bb, vh, 0, 4);
            q.u8(tag);
            q.mov_rr(RAX, vh);
            q.un(2, RAX);
            if !nilish(t) {
                if t == Ty::Num {
                    let x = self.reg(idx(ins.b), NR, 0)?;
                    q.u8(0xF2);
                    q.rex(false, x, RAX, bb, false);
                    q.u8(0x0F);
                    q.u8(0x11);
                    q.sib(x, bb, RAX, 3, 0);
                } else if ins.b < REF_BIAS {
                    q.mov_ri(RDX, self.kbits(ins.b));
                    q.rex(true, RDX, RAX, bb, false);
                    q.u8(0x89);
                    q.sib(RDX, bb, RAX, 3, 0);
                } else {
                    let v = self.reg(idx(ins.b), NR, 0)?;
                    q.rex(true, HW[usize::from(v)], RAX, bb, false);
                    q.u8(0x89);
                    q.sib(HW[usize::from(v)], bb, RAX, 3, 0);
                }
            }
        }
        self.flush(&q);
        Ok(())
    }

    fn uop(&mut self, i: usize) -> R<()> {
        let ins = self.ir.ins[i];
        let bits = aux_bits(ins.aux);
        let ur = *self.ir.at(ins.a);
        let (cl, ub) = (ur.a, ur.b);
        let d = match ins.op {
            TOp::Ustore => 7,
            TOp::Uload if nilish(ins.t) && bits & 1 == 0 => 7,
            _ => self.def(i)?,
        };
        let c = self.gop(cl, NR, 1 << d)?;
        let mut q = Seq::new();
        let cb = Self::hw(&mut q, c, RCX);
        let uoff = (lclosure::UPVALS as i64 + 8 * self.kbits(ub) as i64) as i32;
        q.ld(8, RAX, cb, uoff);
        q.ld(8, RAX, RAX, upval::V as i32);
        match ins.op {
            TOp::Uload => {
                if bits & 1 != 0 {
                    if ins.t == Ty::Nil {
                        q.ld(1, RDX, RAX, 0);
                        q.alu_ri(4, RDX, 0x0F);
                    } else {
                        let tag = exit::tag_of(ins.t).ok_or(Why::Feature("uload-type"))?;
                        q.cmp_mi(1, RAX, 0, i32::from(tag));
                    }
                    self.guard(&mut q, CC_NE, aux_snap(ins.aux))?;
                }
                if !nilish(ins.t) {
                    if self.is_x(i) {
                        q.movsd_ld(d, RAX, 8);
                    } else {
                        q.ld(8, HW[usize::from(d)], RAX, 8);
                    }
                }
            }
            TOp::Ustore => {
                let t = self.ir.ty_of(ins.b);
                let tag = exit::tag_of(t).ok_or(Why::Feature("ustore-type"))?;
                q.sti(1, RAX, 0, i32::from(tag));
                self.store_val(&mut q, RAX, 8, ins.b)?;
            }
            TOp::Uvrel => {
                q.alu_rr(5, RAX, RBX);
                q.mov_rr(HW[usize::from(d)], RAX);
            }
            _ => {
                q.alu_rr(5, RAX, RBX);
                q.alu_ri(7, RAX, self.kbits(ins.b) as i32);
                self.guard(&mut q, CC_B, aux_snap(ins.aux))?;
                q.mov_rr(HW[usize::from(d)], RAX);
            }
        }
        self.flush(&q);
        Ok(())
    }

    fn tbar(&mut self, i: usize) -> R<()> {
        let ins = self.ir.ins[i];
        if ins.aux & super::ir::TBAR_DUP != 0 {
            return Ok(());
        }
        let tab_only = ins.aux & super::ir::TBAR_TAB_ONLY != 0;
        let vt = self.ir.ty_of(ins.b);
        if !matches!(
            vt,
            Ty::ShrStr | Ty::LngStr | Ty::Tab | Ty::Lcf | Ty::Ccl | Ty::Udata | Ty::Thread
        ) {
            return Ok(());
        }
        let t = self.gop(ins.a, NR, 0)?;
        let v = self.gop(ins.b, NR, Self::av(&t))?;
        let mut q = Seq::new();
        let tb = Self::hw(&mut q, t, RAX);
        q.tst_mi(tb, table::MARKED as i32, rn_core::gc::BLACKBIT);
        let j1 = q.j8(CC_E);
        let mut vb = tb;
        let j2 = if !tab_only {
            vb = Self::hw(&mut q, v, RCX);
            q.tst_mi(vb, table::MARKED as i32, rn_core::gc::WHITEBITS);
            Some(q.j8(CC_E))
        } else {
            None
        };
        // the slow path: the live registers are saved around the helper
        let mut live = [0u8; 12];
        let mut nl = 0;
        for x in 0..9u8 {
            if self.own_g[usize::from(x)] != 0 && x != 5 {
                live[nl] = HW[usize::from(x)];
                nl += 1;
            }
        }
        for (k, l) in live[..nl].iter().enumerate() {
            q.st(8, R15, Self::slot_disp(SLOT_MAX + k as u16), *l);
        }
        if let Some(r) = self.env.budget_reg {
            q.st(8, R15, Self::slot_disp(SLOT_MAX + 12), HW[usize::from(r)]);
        }
        q.mov_rr(HW[1], R12);
        q.mov_rr(HW[0], tb);
        q.mov_rr(HW[8], vb);
        q.call_abs(self.env.mat_fn);
        if let Some(r) = self.env.budget_reg {
            q.ld(8, HW[usize::from(r)], R15, Self::slot_disp(SLOT_MAX + 12));
        }
        for (k, l) in live[..nl].iter().enumerate() {
            q.ld(8, *l, R15, Self::slot_disp(SLOT_MAX + k as u16));
        }
        q.bind8(j1);
        if let Some(j2) = j2 {
            q.bind8(j2);
        }
        self.flush(&q);
        Ok(())
    }

    /// A helper call: every live register is spilled (reloaded behind the call), the operands go to the argument registers.
    fn call(&mut self, i: usize) -> R<()> {
        let ins = self.ir.ins[i];
        let xclass = self.is_x(i);
        let d = self.def(i)?;
        // clobbers: V0..V8 and every double register
        for v in 0..9u8 {
            if self.own_g[usize::from(v)] != 0 && self.pinned_g >> v & 1 == 0 && v != 5 {
                self.evict(false, v)?;
            }
        }
        for x in 0..14u8 {
            if self.own_x[usize::from(x)] != 0 {
                self.evict(true, x)?;
            }
        }
        let ops = [
            Some(ins.a).filter(|&r| r != NOREF),
            Some(ins.b).filter(|&r| r != NOREF),
            ins.third(),
        ];
        let order = [0u8, 8, 6];
        let mut q = Seq::new();
        let mut avoid = 0u16;
        let mut regs: [(Option<u8>, Option<u64>); 3] = [(None, None); 3];
        for (k, o) in ops.iter().enumerate() {
            if let Some(r) = *o {
                if r >= REF_BIAS && self.ir.ins[idx(r)].t == Ty::Num {
                    let x = self.reg(idx(r), NR, 0)?;
                    regs[k] = (Some(x | 0x80), None);
                } else {
                    match self.gop(r, order[k], avoid)? {
                        Ok(v) => {
                            avoid |= 1 << v;
                            regs[k] = (Some(v), None);
                        }
                        Err(c) => regs[k] = (None, Some(c as u64)),
                    }
                }
            }
        }
        q.mov_rr(HW[1], R12);
        for k in 0..3 {
            let dst = HW[usize::from(order[k])];
            match regs[k] {
                (Some(v), _) if v & 0x80 != 0 => q.sse_rr(0x66, 0x7E, v & 0x7F, dst, true),
                (Some(v), _) => q.mov_rr(dst, HW[usize::from(v)]),
                (None, Some(c)) => q.mov_ri(dst, c),
                _ => {}
            }
        }
        q.call_abs(self.env.mat_fn.wrapping_add(u64::from(ins.op as u8) * 16));
        if xclass {
            q.movsd_rr(d, 0);
        } else if self.sc.r[i] != NR || self.sc.s[i] != NS {
            q.mov_rr(HW[usize::from(d)], RAX);
        }
        self.flush(&q);
        Ok(())
    }

    fn phi(&mut self, i: usize) -> R<()> {
        // loop-carried: the body value and the PHI share a register pinned over the body
        let ins = self.ir.ins[i];
        let b = ins.b;
        if b < REF_BIAS || idx(b) >= self.ir.ins.len() || nilish(self.ir.ins[idx(b)].t) {
            return Ok(());
        }
        let v = self.reg(idx(b), NR, 0)?;
        if self.ir.ins[idx(b)].t != Ty::Num {
            self.pinned_g |= 1 << v;
        }
        self.sc.r[i] = v;
        self.sc.phis.push((ins.a, i as u16));
        Ok(())
    }

    fn loop_marker(&mut self) -> R<()> {
        // behind the pre-roll: the left operands go to the PHI registers
        self.pinned_g = 0;
        let phis = std::mem::take(&mut self.sc.phis);
        let mut q = Seq::new();
        for (a, p) in phis {
            let pv = self.sc.r[usize::from(p)];
            if pv == NR || a < REF_BIAS {
                continue;
            }
            let ai = idx(a);
            if nilish(self.ir.ins[ai].t) {
                continue;
            }
            let av = self.reg(ai, pv, 0)?;
            if self.ir.ins[ai].t == Ty::Num {
                q.movsd_rr(pv, av);
            } else {
                q.mov_rr(HW[usize::from(pv)], HW[usize::from(av)]);
            }
            if q.n > SEQ_MAX - 32 {
                self.flush(&q);
                q = Seq::new();
            }
        }
        self.flush(&q);
        let l = self.len();
        if let Some((at, behind)) = self.back.take() {
            // the back-edge `jmp rel32` of the tail: the distance from the loop head to its end
            let rel = -((l - behind) as i32);
            self.sc.buf[at..at + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(())
    }

    // ---- the fixed parts ----
    fn tail(&mut self, inp: &In) -> R<()> {
        let ir = self.ir;
        let env = self.env;
        let last = (ir.snaps.len() as u32).saturating_sub(1);
        let mut q = Seq::new();
        if ir.loop_at.is_some() {
            // the back edge
            q.u8(0xE9);
            let at = q.n;
            q.u32(0);
            let behind = self.len();
            self.flush(&q);
            self.back = Some((self.pos + at, behind));
            return Ok(());
        }
        if let Some(rr) = ir.rec_ret {
            q.ld(8, 1, R13, callinfo::PREVIOUS as i32);
            q.ld(8, 2, 1, callinfo::SAVEDPC as i32);
            q.ld(8, 3, R13, callinfo::FUNC as i32);
            q.alu_ri(0, 3, i32::from(rr.n));
            q.st(8, R12, 0x40, 3);
            q.st(8, R12, 0x48, 1);
            q.mov_rr(R13, 1);
            if let Some(r) = env.budget_reg {
                q.st(4, R15, 0, HW[usize::from(r)]);
            }
            let ns = usize::from(env.rec_nsites).clamp(1, env.rec_sites.len());
            for k in 0..ns {
                let (site, cell, a) = env.rec_sites[k];
                q.mov_ri(3, site);
                q.alu_rr(7, 2, 3);
                let j = q.j8(CC_NE);
                q.alu_ri(5, RBX, 16 * (i32::from(a) + 1));
                q.mov_ri(RAX, cell);
                q.ld(8, RAX, RAX, 0);
                q.jmp_rax();
                q.bind8(j);
                if q.n > SEQ_MAX - 80 {
                    self.flush(&q);
                    q = Seq::new();
                }
            }
            self.flush(&q);
        } else if let Some(rc) = ir.rec_call {
            q.ld(8, 1, R13, callinfo::NEXT as i32);
            q.ld(8, 2, R13, callinfo::FUNC as i32);
            q.alu_ri(0, 2, i32::from(rc.a) + 1);
            q.st(8, 1, callinfo::FUNC as i32, 2);
            q.lea(3, 2, i32::from(rc.maxstack) + 1);
            q.st(8, 1, callinfo::TOP as i32, 3);
            q.lea(3, 2, i32::from(rc.nargs) + 1);
            q.st(8, R12, 0x40, 3);
            q.sti(4, 1, callinfo::CALLSTATUS as i32, rc.c as i32);
            q.sti(4, 1, callinfo::TRAP as i32, 0);
            q.mov_ri(3, rc.code);
            q.st(8, 1, callinfo::SAVEDPC as i32, 3);
            q.lea(3, 14, 0);
            q.st(8, 1, callinfo::KCACHE as i32, 3);
            q.mov_ri(3, rc.after);
            q.st(8, R13, callinfo::SAVEDPC as i32, 3);
            q.st(8, R12, 0x48, 1);
            q.mov_rr(R13, 1);
            q.alu_ri(0, RBX, (i32::from(rc.a) + 1) * 16);
            // the room checks of the new frame, then the jump to the loop top
            q.ld(8, RAX, 1, callinfo::FUNC as i32);
            q.alu_rm(7, RAX, R12, 0x50);
            q.u8(0x0F);
            q.u8(0x80 | CC_A);
            q.u32(0);
            q.u8(0xE9);
            q.u32(0);
            self.flush(&q);
        } else {
            // writeback, budget store, poll, link
            let mut wb = Seq::new();
            for e in inp.writeback {
                let t = self.ir.ty_of(e.r);
                let slot = if e.slot == super::record::FUNC_SLOT {
                    -16
                } else {
                    i32::from(e.slot) * 16
                };
                if let Some(tag) = exit::tag_of(t) {
                    wb.sti(1, RBX, slot, i32::from(tag));
                }
                self.store_val(&mut wb, RBX, slot + 8, e.r)?;
                if wb.n > SEQ_MAX - 64 {
                    self.flush(&wb);
                    wb = Seq::new();
                }
            }
            if let Some(r) = env.budget_reg {
                q.st(4, R15, 0, HW[usize::from(r)]);
            }
            if let Some(off) = env.poll_off {
                q.cmp_mi(1, R15, off, 0);
                self.guard(&mut q, CC_NE, last)?;
            }
            q.mov_ri(RAX, env.rec_link_cell | 0x10000);
            q.ld(8, RAX, RAX, 0);
            q.jmp_rax();
            self.flush(&q);
            self.flush(&wb);
        }
        Ok(())
    }

    fn entry(&mut self, inp: &In) -> R<()> {
        let env = self.env;
        let mut q = Seq::new();
        if let Some(r) = env.budget_reg {
            q.ld(4, HW[usize::from(r)], R15, 0);
        }
        if !inp.side || !env.no_room_checks {
            // the stack room and the spare CallInfo (a failure continues in tier 1: a cold block in the region)
            let fail = self.sc.region.len() as u32;
            {
                let mut c = Seq::new();
                c.mov_ri(RAX, env.pcl_h);
                c.jmp_rax();
                self.sc.region.extend_from_slice(&c.b[..c.n]);
            }
            q.lea(RAX, RBX, 16 * i32::from(self.ir.extent));
            q.alu_rm(7, RAX, R12, 0x50);
            q.u8(0x0F);
            q.u8(0x80 | CC_A);
            let at = q.n;
            q.u32(0);
            q.ld(8, RAX, R13, callinfo::NEXT as i32);
            q.test_rr(RAX, RAX);
            q.u8(0x0F);
            q.u8(0x80 | CC_E);
            let at2 = q.n;
            q.u32(0);
            let l = self.len();
            let e1 = (q.n - (at + 4)) + l + fail as usize;
            let e2 = (q.n - (at2 + 4)) + l + fail as usize;
            q.b[at..at + 4].copy_from_slice(&(e1 as u32).to_le_bytes());
            q.b[at2..at2 + 4].copy_from_slice(&(e2 as u32).to_le_bytes());
        }
        if !inp.side {
            // the head's counter bookkeeping of a root (`movabs rsi, head; mov edi, [rsi + 12]; mov [r15 + ..], rdi; mov dword [rsi + 12], 0;
            // cmp dword [rsi + 20], max; jae over; add dword [rsi + 20], 1`)
            let mut h = Seq::new();
            h.mov_ri(6, env.vcell | 0x1_0000_0000);
            h.ld(4, 7, 6, 12);
            h.st(8, R15, Self::slot_disp(SLOT0 - 1), 7);
            h.sti(4, 6, 12, 0);
            h.cmp_mi(4, 6, 20, 0x7FFF_FFFF);
            let j = h.j8(CC_AE);
            h.alu_ri(0, 6, 0);
            h.bind8(j);
            self.flush(&h);
        }
        self.flush(&q);
        // the shared exit routine (behind the stubs): store exit number, clear the resume word, jump to the handler
        let g = &mut self.sc.region;
        g.extend_from_slice(&[
            0x41, 0x89, 0x47, 0x0C, 0x41, 0xC7, 0x47, 0x08, 0, 0, 0, 0, 0x48, 0xB8,
        ]);
        g.extend_from_slice(&env.mat_fn.to_le_bytes());
        g.extend_from_slice(&[0xFF, 0xE0]);
        Ok(())
    }
}

// ---- driver ------------------------------------------------------------------------------------------------------------

/// Runs the shadow back end on a trace. `Ok`: the bytes it made (kept in the scratch buffers until the next call).
pub fn run(inp: &In) -> Result<Done, Why> {
    let ir = inp.ir;
    if !ir.carry.is_empty() || !ir.carry_in.is_empty() || !ir.carry_store.is_empty() {
        return Err(Why::Feature("carry"));
    }
    let n = ir.ins.len();
    let mut sc = SCR.with(|s| s.borrow_mut().take()).unwrap_or_default();
    let need = n * 200 + 4096 + inp.writeback.len() * 40;
    if sc.buf.len() < need {
        sc.buf.resize(need, 0);
    }
    sc.region.clear();
    sc.sites.clear();
    sc.free_slots.clear();
    sc.phis.clear();
    sc.r.clear();
    sc.r.resize(n, NR);
    sc.s.clear();
    sc.s.resize(n, NS);
    sc.stub_of.clear();
    sc.stub_of.resize(ir.snaps.len().max(1), [u32::MAX; 4]);
    sc.seen.clear();
    sc.seen.resize(ir.snaps.len().max(1), false);
    sc.shape_dropped = if inp.env.shape_min != 0 {
        super::asm::shape_dropped(ir, inp.env.shape_min)
    } else {
        Vec::new()
    };
    let pos = sc.buf.len();
    let mut sh = Sh {
        ir,
        env: inp.env,
        sc,
        pos,
        own_g: [0; 11],
        own_x: [0; 16],
        free_g: POOL_G
            | if inp.env.budget_reg.is_none() {
                1 << 5
            } else {
                0
            },
        free_x: POOL_X,
        pinned_g: 0,
        nslot: SLOT0,
        guards: 0,
        spills: 0,
        stubs: 0,
        back: None,
        side: inp.side,
    };
    let res = sh.run(inp);
    let out = res.map(|()| Done {
        bytes: sh.len() + sh.sc.region.len(),
        stubs: sh.stubs,
        guards: sh.guards,
        spills: sh.spills,
    });
    if let (Ok(_), Some(dir)) = (&out, dump_dir()) {
        let mut v = sh.sc.buf[sh.pos..].to_vec();
        v.extend_from_slice(&sh.sc.region);
        let _ = std::fs::write(format!("{dir}/sh-{}.bin", inp.no), v);
    }
    let sc = std::mem::take(&mut sh.sc);
    SCR.with(|s| *s.borrow_mut() = Some(sc));
    out
}
