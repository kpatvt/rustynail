//! Section 113D (`be2`, docs/JIT_TRACE.md section 113D): the direct encoder of a trace body. The fused back end selects the micro-ops of
//! one IR instruction (or of a fused pair) at a time, last instruction first; here each micro-op is encoded the moment it is selected, into
//! a scratch area for the group, and the finished group is placed in front of the groups behind it in a buffer that fills from its end.
//! There is no micro-op list, no reversal and no second walk by the encoder; the body reaches the program as one [`Blob`] (`Op::Blob`).
//!
//! The micro-ops that make up 97 % of a body (`Ld St Br Mov BrM BrMR BrM16 Add Jmp And LdF TstM Sub Lea MovR FBin SubJl FBrX StF ...`) have
//! their own encoders: the bytes are built in a 16-byte word and stored at once. They are the bytes of [`crate::x86::emit_ex`] (the `ccheck`
//! of a fused trace compares the two). Everything else goes through the general encoder into a small assembler and is copied.

use crate::arch::x86_64::{Assembler, Label};
use crate::ir::{Base, Cc, FOp, Op, Src, L, M, V, W};

/// Register number of a virtual register.
#[inline(always)]
fn vr(v: V) -> u8 {
    crate::x86::VREG[v as usize].index()
}

#[inline(always)]
fn base_of(m: &M) -> u8 {
    match m.base {
        Base::Frame => 3,
        Base::Ci => 13,
        Base::Thread => 12,
        Base::K => 14,
        Base::Cnt => 15,
        Base::Reg(v) => vr(v),
    }
}

#[inline(always)]
fn cond(cc: Cc) -> u8 {
    match cc {
        Cc::Eq => 4,
        Cc::Ne => 5,
        Cc::Lt => 12,
        Cc::Le => 14,
        Cc::Gt => 15,
        Cc::Ge => 13,
        Cc::Ult => 2,
        Cc::Uge => 3,
    }
}

/// One instruction being built: at most 16 bytes.
struct T {
    t: [u8; 16],
    n: usize,
}

impl T {
    #[inline(always)]
    fn new() -> T {
        T { t: [0; 16], n: 0 }
    }

    #[inline(always)]
    fn b(&mut self, x: u8) {
        self.t[self.n & 15] = x;
        self.n += 1;
    }

    #[inline(always)]
    fn d32(&mut self, x: u32) {
        let n = self.n & 15;
        if let Some(d) = self.t.get_mut(n..n + 4) {
            d.copy_from_slice(&x.to_le_bytes());
        }
        self.n += 4;
    }

    /// `[prefix] [REX] [0F] opc`: `reg` is the ModRM register (or `/digit`), `rm` the base or the register operand.
    #[inline(always)]
    fn head(&mut self, prefix: u8, w: bool, esc: bool, opc: u8, reg: u8, rm: u8, force: bool) {
        if prefix != 0 {
            self.b(prefix);
        }
        let rex = 0x40 | (u8::from(w) << 3) | ((reg >> 3) << 2) | (rm >> 3);
        if rex != 0x40 || force {
            self.b(rex);
        }
        if esc {
            self.b(0x0F);
        }
        self.b(opc);
    }

    /// ModRM (+ SIB, displacement) of `[base + disp]`.
    #[inline(always)]
    fn mem(&mut self, reg: u8, base: u8, disp: i32) {
        let b3 = base & 7;
        let reg3 = (reg & 7) << 3;
        let (md, dl) = if disp == 0 && b3 != 5 {
            (0u8, 0u8)
        } else if i8::try_from(disp).is_ok() && !crate::tr_mut_be2_enc_disp32() {
            (0x40, 1)
        } else {
            // (MUTANT `be2_enc_disp32`: a displacement that fits a byte is encoded in four: the same instruction, other bytes)
            (0x80, 4)
        };
        if b3 != 4 {
            self.b(md | reg3 | b3);
        } else {
            self.b(md | reg3 | 4);
            self.b(0x24);
        }
        if dl == 1 {
            self.b(disp as u8);
        } else if dl == 4 {
            self.d32(disp as u32);
        }
    }

    /// ModRM of a register operand.
    #[inline(always)]
    fn rr(&mut self, reg: u8, rm: u8) {
        self.b(0xC0 | ((reg & 7) << 3) | (rm & 7));
    }
}

/// Section 115D (stage 2): a writer straight into the group buffer (the caller made room for [`ROOM`] bytes): a byte that is there only under a
/// condition is stored anyway and the cursor advances by the condition, the displacement is one unaligned store of four bytes and the cursor
/// advances by its length.
struct Wr {
    p: *mut u8,
    p0: *mut u8,
}

/// The room a [`Wr`] may write (one instruction and a `jcc rel32` behind it, with the unaligned stores' overhang).
const ROOM: usize = 40;

impl Wr {
    /// SAFETY (all methods): the writes stay inside the [`ROOM`] bytes the caller reserved.
    #[inline(always)]
    unsafe fn b(&mut self, x: u8) {
        unsafe {
            *self.p = x;
            self.p = self.p.add(1);
        }
    }

    #[inline(always)]
    unsafe fn bc(&mut self, x: u8, c: bool) {
        unsafe {
            *self.p = x;
            self.p = self.p.add(usize::from(c));
        }
    }

    #[inline(always)]
    unsafe fn dn(&mut self, x: u32, n: usize) {
        unsafe {
            self.p.cast::<u32>().write_unaligned(x.to_le());
            self.p = self.p.add(n);
        }
    }

    #[inline(always)]
    fn len(&self) -> usize {
        self.p as usize - self.p0 as usize
    }

    /// `[prefix] [REX] [0F] opc` + ModRM (+ SIB, displacement) of `[base + disp]`: the bytes of [`T::head`] + [`T::mem`].
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn head_mem(
        &mut self,
        prefix: u8,
        w: bool,
        esc: bool,
        opc: u8,
        reg: u8,
        base: u8,
        disp: i32,
        force: bool,
    ) {
        unsafe {
            if prefix != 0 {
                self.b(prefix);
            }
            let rex = 0x40 | (u8::from(w) << 3) | ((reg >> 3) << 2) | (base >> 3);
            self.bc(rex, rex != 0x40 || force);
            if esc {
                self.b(0x0F);
            }
            self.b(opc);
            let b3 = base & 7;
            let d8 = i8::try_from(disp).is_ok() && !crate::tr_mut_be2_enc_disp32();
            let (md, dl) = if disp == 0 && b3 != 5 {
                (0u8, 0usize)
            } else if d8 {
                (0x40, 1)
            } else {
                (0x80, 4)
            };
            self.b(md | ((reg & 7) << 3) | b3);
            self.bc(0x24, b3 == 4);
            self.dn(disp as u32, dl);
        }
    }

    /// `[prefix] [REX] [0F] opc` + ModRM of a register operand.
    #[inline(always)]
    unsafe fn head_rr(&mut self, prefix: u8, w: bool, esc: bool, opc: u8, reg: u8, rm: u8) {
        unsafe {
            if prefix != 0 {
                self.b(prefix);
            }
            let rex = 0x40 | (u8::from(w) << 3) | ((reg >> 3) << 2) | (rm >> 3);
            self.bc(rex, rex != 0x40);
            if esc {
                self.b(0x0F);
            }
            self.b(opc);
            self.b(0xC0 | ((reg & 7) << 3) | (rm & 7));
        }
    }
}

/// A label binding inside a body: `(label, offset from the end of the body, group, number inside the group)`.
#[derive(Clone, Copy)]
struct Bind {
    l: L,
    fe: u32,
    g: u32,
    k: u32,
}

/// The machine code of a trace body that was encoded while it was selected: the bytes in program order, the label bindings inside them
/// and the references to labels (labels by program number), and where the code of each IR instruction starts (the places `assemble_dl_in`
/// may cut the body at).
pub struct Blob {
    /// The body is `buf[start..]`.
    buf: Vec<u8>,
    start: usize,
    /// `(offset in the body of a rel32 field at the end of its instruction, label)`.
    fix: Vec<(u32, L)>,
    /// In program order: `(label, offset in the body, group, number inside the group)`.
    binds: Vec<Bind>,
    /// Per IR instruction: `(offset in the body, group, bindings of the group in front of it)`.
    cuts: Vec<[u32; 3]>,
}

impl Drop for Blob {
    fn drop(&mut self) {
        let mut buf = std::mem::take(&mut self.buf);
        let mut fix = std::mem::take(&mut self.fix);
        let mut binds = std::mem::take(&mut self.binds);
        let mut cuts = std::mem::take(&mut self.cuts);
        if buf.capacity() > 256 * 1024 {
            buf = Vec::new();
        }
        if fix.capacity() > 16384 {
            fix = Vec::new();
        } else {
            fix.clear();
        }
        if binds.capacity() > 16384 {
            binds = Vec::new();
        } else {
            binds.clear();
        }
        if cuts.capacity() > 4096 {
            cuts = Vec::new();
        } else {
            cuts.clear();
        }
        if buf.capacity() > 0 || cuts.capacity() > 0 || fix.capacity() > 0 || binds.capacity() > 0 {
            BLOB_POOL.with(|p| {
                p.set(Some(BlobPool {
                    buf,
                    fix,
                    binds,
                    cuts,
                }));
            });
        }
    }
}

impl std::fmt::Debug for Blob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Blob({} bytes)", self.len())
    }
}

impl Blob {
    /// Bytes of code.
    pub fn len(&self) -> usize {
        self.buf.len() - self.start
    }

    /// No code.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The cut positions of an `Op::Blob`: 0 = the start, `i + 1` = in front of the code of IR instruction `i`, [`Blob::end`] = the end.
    pub fn end(&self) -> u32 {
        self.cuts.len() as u32 + 1
    }

    /// `(offset, bindings in front)` of cut position `p`.
    fn cut(&self, p: u32) -> (usize, usize) {
        if p == 0 {
            return (0, 0);
        }
        if p >= self.end() {
            return (self.len(), self.binds.len());
        }
        let [off, g, k] = self.cuts[p as usize - 1];
        // (the groups were numbered last to first: a larger group number is earlier in the program)
        let key = (off, u32::MAX - g, k);
        let b = self
            .binds
            .partition_point(|b| (b.fe, u32::MAX - b.g, b.k) < key);
        (off as usize, b)
    }

    /// The code between the cut positions `from` and `to`: `code(bytes)` returns where they were put, then `bind(label, position)` and
    /// `fix(position of the rel32 field, label)` are called for the bindings and references inside.
    fn splice_with(
        &self,
        from: u32,
        to: u32,
        code: impl FnOnce(&[u8]) -> usize,
        mut bind: impl FnMut(L, usize),
        mut fix: impl FnMut(usize, L),
    ) {
        let (o0, b0) = self.cut(from);
        let (o1, b1) = self.cut(to);
        let at = code(&self.buf[self.start + o0..self.start + o1]);
        for b in &self.binds[b0..b1] {
            bind(b.l, at + b.fe as usize - o0);
        }
        let whole = o0 == 0 && o1 == self.len();
        for &(pos, l) in &self.fix {
            let pos = pos as usize;
            if whole || (pos >= o0 && pos < o1) {
                fix(at + pos - o0, l);
            }
        }
    }

    /// Appends the code between the cut positions `from` and `to` to `a`, with its bindings and references.
    pub fn splice_into(&self, a: &mut Assembler, from: u32, to: u32, lab: &impl Fn(L) -> Label) {
        let a = std::cell::RefCell::new(a);
        self.splice_with(
            from,
            to,
            |c| {
                let mut a = a.borrow_mut();
                let at = a.offset();
                a.emit_bytes(c);
                at
            },
            |l, at| a.borrow_mut().bind_at(lab(l), at),
            |pos, l| a.borrow_mut().fixup_plain(pos, lab(l)),
        );
    }
}

/// A piece of a trace assembled without a micro-op list ([`Direct`]).
#[derive(Clone, Copy, Debug)]
pub enum Piece {
    /// The code of the forward encoder up to `end`, with its first `nbind` bindings and `nfix` references (from the end of the piece before).
    F {
        /// End offset in the forward encoder.
        end: u32,
        /// Bindings so far.
        nbind: u32,
        /// References so far.
        nfix: u32,
    },
    /// The body between two cut positions.
    B {
        /// First cut position.
        from: u32,
        /// End cut position.
        to: u32,
    },
}

/// Section 113D (`be2` bit 1): a whole trace assembled without a micro-op list: the body ([`Blob`]) and everything around it (entry,
/// tails, stubs: encoded forwards as it was selected), as the pieces in program order. [`Direct::link`] is what `x86::emit_ex` is for a
/// micro-op program.
pub struct Direct {
    /// The forward encoder.
    pub f: BodyEnc,
    /// The body (`None`: the whole trace is the forward encoder's, a trace the fused pass did not take or a deferred stub).
    pub blob: Option<std::sync::Arc<Blob>>,
    /// The pieces in front of the forward encoder's last piece.
    pub pieces: Vec<Piece>,
    /// Labels of the program.
    pub nlabels: u32,
}

impl std::fmt::Debug for Direct {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Direct({} pieces)", self.pieces.len() + 1)
    }
}

impl Direct {
    /// The machine code, the offset of every label and the references to the labels `want` (as `x86::emit_ex`).
    pub fn link(self, want: &[bool]) -> Result<crate::x86::Emitted, crate::arch::x86_64::AsmError> {
        use crate::arch::x86_64::AsmError;
        let Direct {
            f,
            blob,
            pieces,
            nlabels,
        } = self;
        if f.bad || f.pend != 0 {
            return Err(AsmError::OutOfRange);
        }
        let (blen, bfix) = blob.as_ref().map_or((0, 0), |b| (b.len(), b.fix.len()));
        let mut code: Vec<u8> = Vec::with_capacity(f.sn + blen);
        let mut label_off: Vec<Option<usize>> = vec![None; nlabels as usize];
        let mut fixes: Vec<(usize, L)> = LINK_FIXES.with(|c| {
            let mut v = c.take();
            v.clear();
            let need = f.fix.len() + bfix;
            if v.capacity() < need {
                v.reserve(need - v.capacity());
            }
            v
        });
        let mut dup = false;
        let (mut c0, mut b0, mut x0) = (0usize, 0usize, 0usize);
        let last = Piece::F {
            end: f.sn as u32,
            nbind: f.binds.len() as u32,
            nfix: f.fix.len() as u32,
        };
        for p in pieces.iter().chain(std::iter::once(&last)) {
            match *p {
                Piece::F { end, nbind, nfix } => {
                    let (end, nbind, nfix) = (end as usize, nbind as usize, nfix as usize);
                    let at = code.len();
                    code.extend_from_slice(&f.sc[c0..end]);
                    for b in &f.binds[b0..nbind] {
                        match label_off.get_mut(b.l as usize) {
                            Some(s @ None) => *s = Some(at + b.fe as usize - c0),
                            _ => dup = true,
                        }
                    }
                    // (MUTANT `be2_link_fix_base`: the references of a forward piece keep their offsets in the encoder: wrong once a body
                    // piece stands in front)
                    let rebase = !crate::tr_mut_be2_link_fix_base();
                    for &(pos, l) in &f.fix[x0..nfix] {
                        let pos = pos as usize;
                        fixes.push((if rebase { at + pos - c0 } else { pos }, l));
                    }
                    (c0, b0, x0) = (end, nbind, nfix);
                }
                Piece::B { from, to } => {
                    let Some(blob) = blob.as_ref() else {
                        return Err(AsmError::OutOfRange);
                    };
                    let lo = std::cell::RefCell::new(&mut label_off);
                    let dupc = std::cell::Cell::new(false);
                    let fx = std::cell::RefCell::new(&mut fixes);
                    let code = &mut code;
                    blob.splice_with(
                        from,
                        to,
                        |c| {
                            let at = code.len();
                            code.extend_from_slice(c);
                            at
                        },
                        |l, at| match lo.borrow_mut().get_mut(l as usize) {
                            Some(s @ None) => *s = Some(at),
                            _ => dupc.set(true),
                        },
                        |pos, l| fx.borrow_mut().push((pos, l)),
                    );
                    dup |= dupc.get();
                }
            }
        }
        if dup {
            if fixes.capacity() <= 16384 {
                fixes.clear();
                LINK_FIXES.with(|c| c.set(fixes));
            }
            // (a label bound twice, or one the program never allocated)
            return Err(AsmError::OutOfRange);
        }
        let mut refs = Vec::new();
        for &(pos, l) in &fixes {
            let Some(target) = label_off.get(l as usize).copied().flatten() else {
                if fixes.capacity() <= 16384 {
                    fixes.clear();
                    LINK_FIXES.with(|c| c.set(fixes));
                }
                return Err(AsmError::OutOfRange);
            };
            let rel = match i32::try_from(target as i64 - (pos as i64 + 4)) {
                Ok(r) => r,
                Err(_) => {
                    if fixes.capacity() <= 16384 {
                        fixes.clear();
                        LINK_FIXES.with(|c| c.set(fixes));
                    }
                    return Err(AsmError::OutOfRange);
                }
            };
            code[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
            if want.get(l as usize).copied().unwrap_or(false) {
                refs.push((l, pos, pos + 4));
            }
        }
        if fixes.capacity() <= 16384 {
            fixes.clear();
            LINK_FIXES.with(|c| c.set(fixes));
        }
        Ok(crate::x86::Emitted {
            code,
            label_off,
            refs,
        })
    }
}

/// Section 193BB: a whole micro-op program through the forward encoder and [`Direct::link`] (`None`: an op or a label the direct encoder does not
/// take; the caller uses `x86::emit_ex`). The bytes are those of `x86::emit_ex` without relaxation; `htramp`: helper calls go through one
/// trampoline per helper after the code (labels numbered behind the program's, as `emit_ex` creates them).
pub fn emit_program(prog: &crate::ir::Program, htramp: bool) -> Option<crate::x86::Emitted> {
    let mut f = BodyEnc::forward(prog.ops.len() * 6 + 64);
    // (a tier-1 program has about one reference per four micro-ops and one label binding per six)
    f.fix.reserve(prog.ops.len() / 3 + 8);
    f.binds.reserve(prog.ops.len() / 5 + 8);
    let mut tramps = std::mem::take(&mut f.tramps);
    tramps.clear();
    let nprog = prog.nlabels;
    if htramp {
        f.emit_ops_nopend::<true>(&prog.ops, nprog, &mut tramps);
    } else {
        f.emit_ops_nopend::<false>(&prog.ops, nprog, &mut tramps);
    }
    // (`bad` is sticky: checked once, by `finish_program`)
    for &(h, l) in &tramps {
        f.bind_raw(l);
        f.tramp_body_raw(h);
    }
    let nlabels = nprog as usize + tramps.len();
    f.tramps = tramps;
    f.finish_program(nprog, nlabels)
}

struct EncPool {
    sc: Vec<u8>,
    fix: Vec<(u32, L)>,
    binds: Vec<Bind>,
    tramps: Vec<(u64, L)>,
    cold: Option<Assembler>,
}

struct BlobPool {
    buf: Vec<u8>,
    fix: Vec<(u32, L)>,
    binds: Vec<Bind>,
    cuts: Vec<[u32; 3]>,
}

thread_local! {
    static BODY_POOL: std::cell::Cell<Option<EncPool>> = const { std::cell::Cell::new(None) };
    static BLOB_POOL: std::cell::Cell<Option<BlobPool>> = const { std::cell::Cell::new(None) };
    static LINK_FIXES: std::cell::Cell<Vec<(usize, L)>> = const { std::cell::Cell::new(Vec::new()) };
    static LABEL_OFF_POOL: std::cell::Cell<Vec<u32>> = const { std::cell::Cell::new(Vec::new()) };
}

/// Take a pooled `cuts` buffer of length `n`, zeroed to `[0; 3]`.
pub fn take_cuts(n: usize) -> Vec<[u32; 3]> {
    if n == 0 {
        return Vec::new();
    }
    let mut cuts = BLOB_POOL.with(|p| match p.take() {
        Some(mut bp) => {
            let c = std::mem::take(&mut bp.cuts);
            p.set(Some(bp));
            c
        }
        None => Vec::new(),
    });
    cuts.clear();
    cuts.resize(n, [0; 3]);
    cuts
}

/// The direct encoder of a trace body (see the module text).
pub struct BodyEnc {
    /// The group being encoded (forwards).
    sc: Vec<u8>,
    sn: usize,
    /// The body, filled from the end: `code[top..]`.
    code: Vec<u8>,
    top: usize,
    /// References: `(position, label)`; the position is in the group until the group ends, then the distance from the end of the body.
    fix: Vec<(u32, L)>,
    gfix: usize,
    binds: Vec<Bind>,
    gbind: usize,
    tramps: Vec<(u64, L)>,
    g: u32,
    cold: Option<Assembler>,
    /// An op the encoder does not take (head padding, selector, a reference that is not a plain rel32) was pushed: the trace falls back.
    pub bad: bool,
    /// Forward use: the encoder's offsets are the offsets of the final code (no body piece stands in front), so that the head padding of
    /// a loop (`Align` + `Pad`) can be encoded.
    abs: bool,
    /// An `Align` waits for the op behind it (with a `Pad` the two are one padding region, as in `x86::emit_ex`).
    pend: u8,
}

impl Drop for BodyEnc {
    fn drop(&mut self) {
        if self.sc.capacity() > 0 && self.sc.capacity() <= 256 * 1024 {
            let mut fix = std::mem::take(&mut self.fix);
            if fix.capacity() > 16384 {
                fix = Vec::new();
            } else {
                fix.clear();
            }
            let mut binds = std::mem::take(&mut self.binds);
            if binds.capacity() > 16384 {
                binds = Vec::new();
            } else {
                binds.clear();
            }
            let mut tramps = std::mem::take(&mut self.tramps);
            if tramps.capacity() > 1024 {
                tramps = Vec::new();
            } else {
                tramps.clear();
            }
            let mut cold = self.cold.take();
            if let Some(c) = cold.as_mut() {
                c.reset();
            }
            let pool = EncPool {
                sc: std::mem::take(&mut self.sc),
                fix,
                binds,
                tramps,
                cold,
            };
            BODY_POOL.with(|p| p.set(Some(pool)));
        }
    }
}

impl BodyEnc {
    /// An encoder with room for `code` bytes of body.
    pub fn new(code: usize) -> BodyEnc {
        Self::with_group(code, 1024)
    }

    fn with_group(code: usize, group: usize) -> BodyEnc {
        let (mut sc, mut fix, mut binds, mut tramps, cold) = match BODY_POOL.with(|p| p.take()) {
            Some(pool) => (pool.sc, pool.fix, pool.binds, pool.tramps, pool.cold),
            None => (Vec::new(), Vec::new(), Vec::new(), Vec::new(), None),
        };
        let mut code_buf = if code > 0 {
            BLOB_POOL.with(|p| match p.take() {
                Some(mut bp) => {
                    let b = std::mem::take(&mut bp.buf);
                    if fix.capacity() == 0 && bp.fix.capacity() > 0 {
                        fix = std::mem::take(&mut bp.fix);
                    }
                    if binds.capacity() == 0 && bp.binds.capacity() > 0 {
                        binds = std::mem::take(&mut bp.binds);
                    }
                    p.set(Some(bp));
                    b
                }
                None => Vec::new(),
            })
        } else {
            Vec::new()
        };
        if code_buf.len() < code {
            code_buf.resize(code, 0);
        }
        let top = code_buf.len();
        if sc.len() < group {
            sc.resize(group, 0);
        }
        fix.clear();
        let need_fix = code / 24 + 8;
        if fix.capacity() < need_fix {
            fix.reserve(need_fix - fix.capacity());
        }
        binds.clear();
        tramps.clear();
        BodyEnc {
            sc,
            sn: 0,
            code: code_buf,
            top,
            fix,
            gfix: 0,
            binds,
            gbind: 0,
            tramps,
            g: 0,
            cold,
            bad: false,
            abs: false,
            pend: 0,
        }
    }

    /// An encoder used forwards: one group that never ends ([`Direct`]), with room for `code` bytes.
    pub fn forward(code: usize) -> BodyEnc {
        // (section 132F: the group buffer allocated once at its size)
        let mut e = BodyEnc::with_group(0, code + 64);
        e.abs = true;
        e
    }

    /// Reset an existing encoder for backward body reuse (`fuse::run`), keeping `Box<BodyEnc>`, `sc`, `tramps`, and `cold` warm
    /// and reclaiming recycled `code`/`fix`/`binds` buffers from `BLOB_POOL` after [`BodyEnc::finish_keep`].
    pub fn reset_body(&mut self, code: usize, group: usize) {
        if self.code.capacity() == 0 && code > 0 {
            BLOB_POOL.with(|p| {
                if let Some(mut bp) = p.take() {
                    self.code = std::mem::take(&mut bp.buf);
                    if self.fix.capacity() == 0 && bp.fix.capacity() > 0 {
                        self.fix = std::mem::take(&mut bp.fix);
                    }
                    if self.binds.capacity() == 0 && bp.binds.capacity() > 0 {
                        self.binds = std::mem::take(&mut bp.binds);
                    }
                    p.set(Some(bp));
                }
            });
        }
        if self.code.len() < code {
            self.code.resize(code, 0);
        }
        self.top = self.code.len();
        if self.sc.len() < group {
            self.sc.resize(group, 0);
        }
        self.sn = 0;
        self.fix.clear();
        let need_fix = code / 24 + 8;
        if self.fix.capacity() < need_fix {
            self.fix.reserve(need_fix - self.fix.capacity());
        }
        self.gfix = 0;
        self.binds.clear();
        self.gbind = 0;
        self.tramps.clear();
        self.g = 0;
        if let Some(c) = self.cold.as_mut() {
            c.reset();
        }
        self.bad = false;
        self.abs = false;
        self.pend = 0;
    }

    /// Like [`BodyEnc::finish`], but takes `code` / `fix` / `binds` in place so the boxed encoder stays pooled.
    pub fn finish_keep(&mut self, mut cuts: Vec<[u32; 3]>) -> Option<Blob> {
        if self.bad || self.sn != 0 {
            return None;
        }
        let len = (self.code.len() - self.top) as u32;
        for f in &mut self.fix {
            f.0 = len - f.0;
        }
        for b in &mut self.binds {
            b.fe = len - b.fe;
        }
        for c in &mut cuts {
            c[0] = len - c[0];
        }
        self.binds.sort_by_key(|b| (b.fe, u32::MAX - b.g, b.k));
        Some(Blob {
            buf: std::mem::take(&mut self.code),
            start: self.top,
            fix: std::mem::take(&mut self.fix),
            binds: std::mem::take(&mut self.binds),
            cuts,
        })
    }

    /// Reset an existing encoder for forward reuse, keeping all allocated capacities.
    pub fn reset_forward(&mut self, code: usize) {
        let group = code + 64;
        if self.sc.len() < group {
            self.sc.resize(group, 0);
        }
        self.sn = 0;
        self.code.clear();
        self.top = 0;
        self.fix.clear();
        self.gfix = 0;
        self.binds.clear();
        self.gbind = 0;
        self.tramps.clear();
        self.g = 0;
        if let Some(c) = self.cold.as_mut() {
            c.reset();
        }
        self.bad = false;
        self.abs = true;
        self.pend = 0;
    }

    /// Link a forward-only encoder (no body pieces / blob) directly into pooled `Emitted` buffers
    /// without consuming `self` or allocating `Direct` / `code` / `label_off` / `refs`.
    pub fn link_forward_into(
        &self,
        nlabels: u32,
        want: &[bool],
        out: &mut crate::x86::Emitted,
    ) -> Result<(), crate::arch::x86_64::AsmError> {
        use crate::arch::x86_64::AsmError;
        if self.bad || self.pend != 0 {
            return Err(AsmError::OutOfRange);
        }
        out.code.clear();
        out.code.extend_from_slice(&self.sc[..self.sn]);
        out.label_off.clear();
        out.label_off.resize(nlabels as usize, None);
        for b in &self.binds {
            match out.label_off.get_mut(b.l as usize) {
                Some(s @ None) => *s = Some(b.fe as usize),
                _ => return Err(AsmError::OutOfRange),
            }
        }
        out.refs.clear();
        for &(pos, l) in &self.fix {
            let pos = pos as usize;
            let Some(target) = out.label_off.get(l as usize).copied().flatten() else {
                return Err(AsmError::OutOfRange);
            };
            let rel = i32::try_from(target as i64 - (pos as i64 + 4))
                .map_err(|_| AsmError::OutOfRange)?;
            out.code[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
            if want.get(l as usize).copied().unwrap_or(false) {
                out.refs.push((l, pos, pos + 4));
            }
        }
        Ok(())
    }

    /// Forward use: a body piece is placed here: the offsets behind it are no longer those of the final code.
    pub fn piece_placed(&mut self) {
        self.bad |= self.pend != 0;
        self.abs = false;
    }

    /// `k` bytes of `nop` (the general encoder's).
    #[cold]
    #[inline(never)]
    fn nops(&mut self, k: usize) {
        let cold = self
            .cold
            .get_or_insert_with(|| Assembler::with_capacity(64, 0));
        cold.pad(k);
        let at = self.sn;
        if self.sc.len() < at + k + 16 {
            self.sc.resize((at + k + 16) * 2, 0);
        }
        self.sc[at..at + k].copy_from_slice(cold.code());
        self.sn = at + k;
        cold.reset();
    }

    /// The `Align(n)` that waited, with the op behind it: returns true when that op is consumed (the `Pad` of the region). The bytes of
    /// `Assembler::align_pad_skip` / `align`.
    #[cold]
    #[inline(never)]
    fn flush_align(&mut self, op: &Op) -> bool {
        let n = usize::from(std::mem::take(&mut self.pend));
        let pad = (n - (self.sn & (n - 1))) & (n - 1);
        let Op::Pad(extra) = *op else {
            self.nops(pad);
            return false;
        };
        let total = pad + usize::from(extra);
        if total > 9 && total - 2 <= 127 {
            let mut t = T::new();
            t.b(0xEB);
            t.b((total - 2) as u8);
            self.put(&t);
            self.nops(total - 2);
        } else {
            self.nops(total);
        }
        true
    }

    /// Forward use: `(offset, bindings, references)` so far.
    pub fn fwd_mark(&self) -> (u32, u32, u32) {
        (
            self.sn as u32,
            self.binds.len() as u32,
            self.fix.len() as u32,
        )
    }

    #[inline(always)]
    fn put(&mut self, t: &T) {
        let at = self.sn;
        match self.sc.get_mut(at..at + 16) {
            Some(d) => d.copy_from_slice(&t.t),
            None => self.put_slow(t),
        }
        self.sn = at + t.n;
    }

    #[cold]
    #[inline(never)]
    fn put_slow(&mut self, t: &T) {
        let at = self.sn;
        self.sc.resize(self.sc.len() * 2 + 64, 0);
        self.sc[at..at + 16].copy_from_slice(&t.t);
    }

    /// A writer at the end of the group, with [`ROOM`] bytes of room.
    #[inline(always)]
    fn wr(&mut self) -> Wr {
        if self.sc.len() < self.sn + ROOM {
            self.sc_grow();
        }
        // SAFETY: `sn + ROOM <= sc.len()`.
        let p = unsafe { self.sc.as_mut_ptr().add(self.sn) };
        Wr { p, p0: p }
    }

    #[cold]
    #[inline(never)]
    fn sc_grow(&mut self) {
        self.sc.resize(self.sc.len() * 2 + 2 * ROOM, 0);
    }

    #[inline(always)]
    fn wdone(&mut self, w: Wr) {
        self.sn += w.len();
    }

    /// `jcc rel32` (`cc` < 16) to `to` through the writer (the reference is noted at the rel32 field).
    #[inline(always)]
    unsafe fn wjcc(&mut self, w: &mut Wr, cc: u8, to: L) {
        unsafe {
            w.b(0x0F);
            w.b(0x80 | cc);
            self.fix.push(((self.sn + w.len()) as u32, to));
            w.dn(0, 4);
        }
    }

    /// `jcc rel32` / `jmp rel32` to label `to`, appended to `t`.
    #[inline(always)]
    fn jcc(&mut self, t: &mut T, cc: u8, to: L) {
        t.b(0x0F);
        t.b(0x80 | cc);
        self.fix.push(((self.sn + t.n) as u32, to));
        t.n += 4;
    }

    /// `op reg, [m]`-shaped instruction.
    #[inline(always)]
    fn m_op(&mut self, prefix: u8, w: bool, esc: bool, opc: u8, reg: u8, m: &M, force: bool) {
        let mut wr = self.wr();
        // SAFETY: one instruction of at most 15 bytes in the writer's room.
        unsafe { wr.head_mem(prefix, w, esc, opc, reg, base_of(m), m.off, force) };
        self.wdone(wr);
    }

    /// `cmp`-shaped instruction on memory with an immediate, then `jcc to`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn m_imm_jcc(
        &mut self,
        prefix: u8,
        w: bool,
        opc: u8,
        digit: u8,
        m: &M,
        imm: u32,
        ilen: u8,
        cc: u8,
        to: L,
    ) {
        let mut wr = self.wr();
        // SAFETY: an instruction of at most 15 bytes and a `jcc` of 6 in the writer's room.
        unsafe {
            wr.head_mem(prefix, w, false, opc, digit, base_of(m), m.off, false);
            wr.dn(imm, usize::from(ilen));
            self.wjcc(&mut wr, cc, to);
        }
        self.wdone(wr);
    }

    /// `op r/m64, imm` of the ALU group (`imm8` form when the value fits), on a register.
    #[inline(always)]
    fn alu_ri(t: &mut T, op: u8, d: u8, imm: i32) {
        if i8::try_from(imm).is_ok() {
            t.head(0, true, false, 0x83, op, d, false);
            t.rr(op, d);
            t.b(imm as u8);
        } else {
            t.head(0, true, false, 0x81, op, d, false);
            t.rr(op, d);
            t.d32(imm as u32);
        }
    }

    /// [`BodyEnc::alu_ri`] through the writer.
    #[inline(always)]
    unsafe fn walu_ri(w: &mut Wr, op: u8, d: u8, imm: i32) {
        unsafe {
            // (MUTANT `benc_imm8_wide`: an immediate that fits a byte is written in four: the same instruction, other bytes)
            if i8::try_from(imm).is_ok() && !crate::tr_mut_benc_imm8_wide() {
                w.head_rr(0, true, false, 0x83, op, d);
                w.b(imm as u8);
            } else {
                w.head_rr(0, true, false, 0x81, op, d);
                w.dn(imm as u32, 4);
            }
        }
    }

    #[inline(always)]
    pub(crate) fn alu(&mut self, op: u8, d: V, s: Src) {
        let mut wr = self.wr();
        let d = vr(d);
        // SAFETY: one instruction of at most 7 bytes in the writer's room.
        unsafe {
            match s {
                Src::V(v) => wr.head_rr(0, true, false, (op << 3) | 1, vr(v), d),
                Src::Imm(i) => Self::walu_ri(&mut wr, op, d, i),
            }
        }
        self.wdone(wr);
    }

    // ---- section 115D (stage 2): one entry point per frequent kind -------------------------------------------------------------------------
    // `Cx::push` calls these directly for a micro-op it builds (the kind is known at the call site: no `Op` value, no dispatch on the kind, a
    // small function); [`BodyEnc::op`] dispatches to the same bodies, so that both give the same bytes.

    #[inline(always)]
    pub(crate) fn ld_raw(&mut self, dst: V, w: W, m: M) {
        let d = vr(dst);
        match w {
            W::B1 => self.m_op(0, false, true, 0xB6, d, &m, false),
            W::B4 => self.m_op(0, false, false, 0x8B, d, &m, false),
            W::B8 => self.m_op(0, true, false, 0x8B, d, &m, false),
        }
    }

    #[inline(always)]
    pub(crate) fn st_raw(&mut self, w: W, m: M, src: Src) {
        match src {
            Src::V(v) => {
                let s = vr(v);
                match w {
                    W::B1 => self.m_op(0, false, false, 0x88, s, &m, (4..8).contains(&s)),
                    W::B4 => self.m_op(0, false, false, 0x89, s, &m, false),
                    W::B8 => self.m_op(0, true, false, 0x89, s, &m, false),
                }
            }
            Src::Imm(i) => {
                let mut wr = self.wr();
                let b = base_of(&m);
                // SAFETY: at most 13 bytes in the writer's room.
                unsafe {
                    match w {
                        W::B1 => {
                            wr.head_mem(0, false, false, 0xC6, 0, b, m.off, false);
                            wr.b(i as u8);
                        }
                        W::B4 | W::B8 => {
                            wr.head_mem(0, w == W::B8, false, 0xC7, 0, b, m.off, false);
                            wr.dn(i as u32, 4);
                        }
                    }
                }
                self.wdone(wr);
            }
        }
    }

    #[inline(always)]
    pub(crate) fn brm_raw(&mut self, cc: Cc, w: W, m: M, imm: i32, to: L) {
        match w {
            W::B1 => self.m_imm_jcc(0, false, 0x80, 7, &m, imm as u32, 1, cond(cc), to),
            W::B4 | W::B8 => {
                let (opc, il) = if i8::try_from(imm).is_ok() {
                    (0x83, 1)
                } else {
                    (0x81, 4)
                };
                self.m_imm_jcc(0, w == W::B8, opc, 7, &m, imm as u32, il, cond(cc), to);
            }
        }
    }

    #[inline(always)]
    pub(crate) fn brmr_raw(&mut self, cc: Cc, m: M, src: V, to: L) {
        let mut wr = self.wr();
        let s = vr(src);
        // SAFETY: an instruction of at most 8 bytes and a `jcc` of 6 in the writer's room.
        unsafe {
            wr.head_mem(0, true, false, 0x39, s, base_of(&m), m.off, false);
            self.wjcc(&mut wr, cond(cc), to);
        }
        self.wdone(wr);
    }

    /// `AddM` (`add [m], imm`, 4 or 8 bytes wide).
    #[inline(always)]
    pub(crate) fn addm_raw(&mut self, w: W, m: M, imm: i32) {
        let mut t = T::new();
        let b = base_of(&m);
        if i8::try_from(imm).is_ok() {
            t.head(0, w == W::B8, false, 0x83, 0, b, false);
            t.mem(0, b, m.off);
            t.b(imm as u8);
        } else {
            t.head(0, w == W::B8, false, 0x81, 0, b, false);
            t.mem(0, b, m.off);
            t.d32(imm as u32);
        }
        self.put(&t);
    }

    /// Section 209BR (`fastemit` bit 64): `lea d, [m]`.
    #[inline(always)]
    pub(crate) fn lea_raw(&mut self, d: V, m: M) {
        self.m_op(0, true, false, 0x8D, vr(d), &m, false);
    }

    /// Section 209BR: `movsd xmm, [m]` (`LdF`, `k` = 1) / `movsd [m], xmm` (`StF`, `k` = 2).
    #[inline(always)]
    pub(crate) fn fmem_raw(&mut self, k: u8, x: u8, m: M) {
        self.m_op(0xF2, false, true, 0x0F + k, x, &m, false);
    }

    /// Section 209BR: `shl/shr/sar r64, imm8` (`shift_ri`: `REX.W C1 /digit ib`).
    #[inline(always)]
    pub(crate) fn shli_raw(&mut self, v: V, n: u8) {
        self.shift_ri_raw(4, v, n);
    }

    #[inline(always)]
    fn shift_ri_raw(&mut self, digit: u8, v: V, n: u8) {
        let mut wr = self.wr();
        // SAFETY: four bytes in the writer's room.
        unsafe {
            wr.head_rr(0, true, false, 0xC1, digit, vr(v));
            wr.b(n);
        }
        self.wdone(wr);
    }

    /// Direct encoding of `x86::callh_tramp`: `mov edx, a; mov ecx, b; call l; mov esi, eax`.
    #[inline(always)]
    fn callh_tramp_raw(&mut self, a: u32, b: u32, l: L) {
        let mut wr = self.wr();
        // SAFETY: 17 bytes in the writer's room.
        unsafe {
            wr.b(0xBA);
            wr.dn(a, 4);
            wr.b(0xB9);
            wr.dn(b, 4);
            wr.b(0xE8);
            self.fix.push(((self.sn + wr.len()) as u32, l));
            wr.dn(0, 4);
            wr.b(0x89);
            wr.b(0xC6);
        }
        self.wdone(wr);
    }

    /// Direct encoding of `x86::tramp_body`: `mov rdi, r12; mov rsi, r13; [mutant swap]; movabs rax, f; jmp rax`.
    #[inline(always)]
    fn tramp_body_raw(&mut self, f: u64) {
        let mut wr = self.wr();
        // SAFETY: at most 24 bytes in the writer's room.
        unsafe {
            for x in [0x4Cu8, 0x89, 0xE7, 0x4C, 0x89, 0xEE] {
                wr.b(x);
            }
            if crate::tr_mut_htramp_swap() {
                for x in [0x4Cu8, 0x89, 0xEF, 0x4C, 0x89, 0xE6] {
                    wr.b(x);
                }
            }
            wr.b(0x48);
            wr.b(0xB8);
            wr.dn(f as u32, 4);
            wr.dn((f >> 32) as u32, 4);
            wr.b(0xFF);
            wr.b(0xE0);
        }
        self.wdone(wr);
    }

    /// Direct encoding of `Op::CountSub { n, exit }`: `sub dword [r15], n; js exit`.
    #[inline(always)]
    fn countsub_raw(&mut self, n: u32, exit: L) {
        let mut wr = self.wr();
        let imm = n as i32;
        // SAFETY: at most 13 bytes in the writer's room.
        unsafe {
            if i8::try_from(imm).is_ok() {
                wr.head_mem(0, false, false, 0x83, 5, 15, 0, false);
                wr.b(imm as u8);
            } else {
                wr.head_mem(0, false, false, 0x81, 5, 15, 0, false);
                wr.dn(imm as u32, 4);
            }
            self.wjcc(&mut wr, 8, exit);
        }
        self.wdone(wr);
    }

    /// Direct encoding of `Op::Ret(c)`: `mov eax, c; mov rdx, r13; add rsp, 8; pop r15..rbp; ret`.
    #[inline(always)]
    fn ret_raw(&mut self, c: u32) {
        self.mov_raw(7, u64::from(c));
        let mut wr = self.wr();
        // SAFETY: 18 bytes in the writer's room.
        unsafe {
            for x in [
                0x4Cu8, 0x89, 0xEA, // mov rdx, r13
                0x48, 0x83, 0xC4, 0x08, // add rsp, THUNK_PAD (8)
                0x41, 0x5F, // pop r15
                0x41, 0x5E, // pop r14
                0x41, 0x5D, // pop r13
                0x41, 0x5C, // pop r12
                0x5B, // pop rbx
                0x5D, // pop rbp
                0xC3, // ret
            ] {
                wr.b(x);
            }
        }
        self.wdone(wr);
    }

    /// Direct encoding of `movq xmm, r64` (`0x6E`) or `movq r64, xmm` (`0x7E`).
    #[inline(always)]
    fn movq_raw(&mut self, to_xmm: bool, x: u8, r: u8) {
        let mut wr = self.wr();
        // SAFETY: 5 bytes in the writer's room.
        unsafe {
            if to_xmm {
                wr.head_rr(0x66, true, true, 0x6E, x, r);
            } else {
                wr.head_rr(0x66, true, true, 0x7E, x, r);
            }
        }
        self.wdone(wr);
    }

    /// Direct encoding of `Op::FAdd/FSub/FMul/FDiv`: `movq xmm0, d; movq xmm1, s; <op>sd xmm0, xmm1; movq d, xmm0`.
    #[inline(always)]
    fn fop_raw(&mut self, opc: u8, d: V, s: V) {
        let (dr, sr) = (vr(d), vr(s));
        self.movq_raw(true, 0, dr);
        self.movq_raw(true, 1, sr);
        let mut wr = self.wr();
        // SAFETY: 4 bytes in the writer's room.
        unsafe {
            wr.head_rr(0xF2, false, true, opc, 0, 1);
        }
        self.wdone(wr);
        self.movq_raw(false, 0, dr);
    }

    /// Direct encoding of `Op::ReloadFrame { stack_off }`.
    #[inline(always)]
    fn reload_frame_raw(&mut self, stack_off: i32) {
        use rn_core::jit_layout::callinfo;
        // mov rax, [r12 + stack_off]
        self.m_op(
            0,
            true,
            false,
            0x8B,
            0,
            &M {
                base: Base::Thread,
                off: stack_off,
            },
            false,
        );
        // mov rdx, [r13 + callinfo::FUNC]
        self.m_op(
            0,
            true,
            false,
            0x8B,
            2,
            &M {
                base: Base::Ci,
                off: callinfo::FUNC as i32,
            },
            false,
        );
        // shl rdx, 4; add rax, rdx; lea rbx, [rax + 16]
        let mut wr = self.wr();
        // SAFETY: 11 bytes in the writer's room.
        unsafe {
            wr.head_rr(0, true, false, 0xC1, 4, 2);
            wr.b(4);
            wr.head_rr(0, true, false, 0x01, 2, 0);
            wr.head_mem(0, true, false, 0x8D, 3, 0, 16, false);
        }
        self.wdone(wr);
    }

    /// Direct encoding of `Op::ShlV/ShrV`: `shl/shr r64, cl`.
    #[inline(always)]
    fn shift_cl_raw(&mut self, digit: u8, d: V) {
        let mut wr = self.wr();
        // SAFETY: 3 bytes in the writer's room.
        unsafe { wr.head_rr(0, true, false, 0xD3, digit, vr(d)) };
        self.wdone(wr);
    }

    /// Direct encoding of `Op::FBr`: `movq xmm0, a; movq xmm1, b; ucomisd + jcc`.
    #[inline(always)]
    fn fbr_raw(&mut self, cc: Cc, a: V, b: V, to: L) {
        self.movq_raw(true, 0, vr(a));
        self.movq_raw(true, 1, vr(b));
        let (x, y, c1) = match cc {
            Cc::Lt => (1, 0, 7),
            Cc::Le => (1, 0, 3),
            Cc::Gt => (0, 1, 7),
            Cc::Ge => (0, 1, 3),
            _ => (0, 1, 0),
        };
        let mut wr = self.wr();
        // SAFETY: at most 16 bytes in the writer's room.
        unsafe {
            wr.head_rr(0x66, false, true, 0x2E, x, y);
            match cc {
                Cc::Eq => {
                    wr.b(0x0F);
                    wr.b(0x8A);
                    wr.dn(6, 4);
                    self.wjcc(&mut wr, 4, to);
                }
                Cc::Ne => {
                    self.wjcc(&mut wr, 10, to);
                    self.wjcc(&mut wr, 5, to);
                }
                _ => self.wjcc(&mut wr, c1, to),
            }
        }
        self.wdone(wr);
    }

    /// Direct encoding of `Op::SDivRem` (`q = a / b, r = a % b`, signed 64-bit).
    #[inline(always)]
    fn sdivrem_raw(&mut self, q: V, r: V, a: V, b: V) {
        let mut wr = self.wr();
        // SAFETY: at most 14 bytes in the writer's room.
        unsafe {
            wr.head_rr(0, true, false, 0x89, vr(a), 0); // mov rax, a
            wr.b(0x48);
            wr.b(0x99); // cqo
            wr.head_rr(0, true, false, 0xF7, 7, vr(b)); // idiv b
            wr.head_rr(0, true, false, 0x89, 0, vr(q)); // mov q, rax
            wr.head_rr(0, true, false, 0x89, 2, vr(r)); // mov r, rdx
        }
        self.wdone(wr);
    }

    /// Direct encoding of `Op::UDiv` (`dst = a / b`, unsigned 64-bit).
    #[inline(always)]
    fn udiv_raw(&mut self, dst: V, a: V, b: V) {
        let mut wr = self.wr();
        // SAFETY: at most 11 bytes in the writer's room.
        unsafe {
            wr.head_rr(0, true, false, 0x89, vr(a), 0); // mov rax, a
            wr.head_rr(0, false, false, 0x31, 2, 2); // xor edx, edx
            wr.head_rr(0, true, false, 0xF7, 6, vr(b)); // div b
            wr.head_rr(0, true, false, 0x89, 0, vr(dst)); // mov dst, rax
        }
        self.wdone(wr);
    }

    /// Direct encoding of `Op::CallF`: `movabs rax, f; call rax`.
    #[inline(always)]
    fn callf_raw(&mut self, f: u64) {
        let mut wr = self.wr();
        // SAFETY: 12 bytes in the writer's room.
        unsafe {
            wr.b(0x48);
            wr.b(0xB8);
            wr.dn(f as u32, 4);
            wr.dn((f >> 32) as u32, 4);
            wr.b(0xFF);
            wr.b(0xD0);
        }
        self.wdone(wr);
    }

    /// Direct encoding of `Op::I2F`: `cvtsi2sd xmm0, r; movq r, xmm0`.
    #[inline(always)]
    fn i2f_raw(&mut self, d: V) {
        let dr = vr(d);
        let mut wr = self.wr();
        // SAFETY: 5 bytes in the writer's room.
        unsafe {
            wr.head_rr(0xF2, true, true, 0x2A, 0, dr);
        }
        self.wdone(wr);
        self.movq_raw(false, 0, dr);
    }

    /// Direct encoding of `Op::Neg` (`digit = 3`) / `Op::Not` (`digit = 2`).
    #[inline(always)]
    fn unary_raw(&mut self, digit: u8, d: V) {
        let mut wr = self.wr();
        // SAFETY: 3 bytes in the writer's room.
        unsafe { wr.head_rr(0, true, false, 0xF7, digit, vr(d)) };
        self.wdone(wr);
    }

    /// Direct encoding of `Op::Mul(d, Src::Imm(imm))`: `imul d, d, imm`.
    #[inline(always)]
    fn mul_imm_raw(&mut self, d: V, imm: i32) {
        let dr = vr(d);
        let mut wr = self.wr();
        // SAFETY: at most 7 bytes in the writer's room.
        unsafe {
            if i8::try_from(imm).is_ok() {
                wr.head_rr(0, true, false, 0x6B, dr, dr);
                wr.b(imm as u8);
            } else {
                wr.head_rr(0, true, false, 0x69, dr, dr);
                wr.dn(imm as u32, 4);
            }
        }
        self.wdone(wr);
    }

    /// Section 209BR: `Op::CallH { f, a, b }` without the trampolines (the assembler's bytes: `mov rdi, r12; mov rsi, r13; mov edx, a;
    /// mov ecx, b; movabs rax, f; call rax; mov esi, eax`).
    #[inline(always)]
    pub(crate) fn callh_raw(&mut self, f: u64, a: u32, b: u32) {
        let mut wr = self.wr();
        // SAFETY: 34 bytes in the writer's room.
        unsafe {
            for x in [0x4Cu8, 0x89, 0xE7, 0x4C, 0x89, 0xEE, 0xBA] {
                wr.b(x);
            }
            wr.dn(a, 4);
            wr.b(0xB9);
            wr.dn(b, 4);
            wr.b(0x48);
            wr.b(0xB8);
            wr.dn(f as u32, 4);
            wr.dn((f >> 32) as u32, 4);
            for x in [0xFFu8, 0xD0, 0x89, 0xC6] {
                wr.b(x);
            }
        }
        self.wdone(wr);
    }

    /// Section 209BR: is the direct encoder free of a waiting `Align` (the lean emitters skip the per-op check)?
    #[inline(always)]
    pub(crate) fn fe_ok(&self) -> bool {
        self.pend == 0
    }

    #[inline(always)]
    pub(crate) fn movr_raw(&mut self, d: V, s: V) {
        let mut wr = self.wr();
        // SAFETY: three bytes in the writer's room.
        unsafe { wr.head_rr(0, true, false, 0x89, vr(s), vr(d)) };
        self.wdone(wr);
    }

    #[inline(always)]
    pub(crate) fn mov_raw(&mut self, v: V, i: u64) {
        let mut wr = self.wr();
        let d = vr(v);
        let imm = i as i64;
        // SAFETY: at most ten bytes in the writer's room.
        unsafe {
            if let Ok(x) = u32::try_from(imm) {
                wr.bc(0x41, d >= 8);
                wr.b(0xB8 + (d & 7));
                wr.dn(x, 4);
            } else if let Ok(x) = i32::try_from(imm) {
                wr.head_rr(0, true, false, 0xC7, 0, d);
                wr.dn(x as u32, 4);
            } else {
                wr.b(0x48 | (d >> 3));
                wr.b(0xB8 + (d & 7));
                wr.dn(i as u32, 4);
                wr.dn((i >> 32) as u32, 4);
            }
        }
        self.wdone(wr);
    }

    #[inline(always)]
    pub(crate) fn br_raw(&mut self, cc: Cc, a: V, b: Src, to: L) {
        let mut wr = self.wr();
        let x = vr(a);
        // SAFETY: an instruction of at most 7 bytes and a `jcc` of 6 in the writer's room.
        unsafe {
            match b {
                Src::V(v) => wr.head_rr(0, true, false, 0x39, vr(v), x),
                // (section 132F: `test r, r` for `cmp r, 0`, as `x86::emit_ex`)
                Src::Imm(0) if crate::cmp0_test() => {
                    let r = if crate::tr_mut_cmp0_test_reg() { 0 } else { x };
                    wr.head_rr(0, true, false, 0x85, r, x)
                }
                Src::Imm(i) => Self::walu_ri(&mut wr, 7, x, i),
            }
            self.wjcc(&mut wr, cond(cc), to);
        }
        self.wdone(wr);
    }

    #[inline(always)]
    pub(crate) fn jmp_raw(&mut self, l: L) {
        let mut wr = self.wr();
        // SAFETY: five bytes in the writer's room.
        unsafe {
            wr.b(0xE9);
            self.fix.push(((self.sn + 1) as u32, l));
            wr.dn(0, 4);
        }
        self.wdone(wr);
    }

    #[inline(always)]
    pub(crate) fn bind_raw(&mut self, l: L) {
        self.binds.push(Bind {
            l,
            fe: self.sn as u32,
            g: self.g,
            k: (self.binds.len() - self.gbind) as u32,
        });
    }

    /// `[nop5] mov eax, exitno; jmp to` (the compact generic stub).
    #[inline(always)]
    fn exitstub_raw(&mut self, exitno: u32, to: L, nop: bool) {
        let mut wr = self.wr();
        // SAFETY: at most 15 bytes in the writer's room.
        unsafe {
            if nop {
                wr.dn(0x0044_1F0F, 4);
                wr.b(0x00);
            }
            wr.b(0xB8);
            wr.dn(exitno, 4);
            wr.b(0xE9);
            self.fix.push(((self.sn + wr.len()) as u32, to));
            wr.dn(0, 4);
        }
        self.wdone(wr);
    }

    /// `ExitStub`.
    #[inline(never)]
    pub fn f_exitstub(&mut self, exitno: u32, to: L, nop: bool) {
        if self.pend != 0 {
            return self.op(Op::ExitStub { exitno, to, nop });
        }
        self.exitstub_raw(exitno, to, nop);
    }

    /// `Ld`.
    #[inline(never)]
    pub fn f_ld(&mut self, dst: V, w: W, m: M) {
        if self.pend != 0 {
            return self.op(Op::Ld { dst, w, m });
        }
        self.ld_raw(dst, w, m);
    }

    /// `St`.
    #[inline(never)]
    pub fn f_st(&mut self, w: W, m: M, src: Src) {
        if self.pend != 0 {
            return self.op(Op::St { w, m, src });
        }
        self.st_raw(w, m, src);
    }

    /// `Lea`, `LdF`, `StF`: `op reg, [m]` (`k`: 0 `Lea`, 1 `LdF`, 2 `StF`).
    #[inline(never)]
    pub fn f_mreg(&mut self, k: u8, reg: u8, m: M) {
        if self.pend != 0 {
            return self.op(match k {
                0 => Op::Lea(reg, m),
                1 => Op::LdF { dst: reg, m },
                _ => Op::StF { m, src: reg },
            });
        }
        match k {
            0 => self.m_op(0, true, false, 0x8D, vr(reg), &m, false),
            1 => self.m_op(0xF2, false, true, 0x10, reg, &m, false),
            _ => self.m_op(0xF2, false, true, 0x11, reg, &m, false),
        }
    }

    /// `BrM`.
    #[inline(never)]
    pub fn f_brm(&mut self, cc: Cc, w: W, m: M, imm: i32, to: L) {
        if self.pend != 0 {
            return self.op(Op::BrM { cc, w, m, imm, to });
        }
        self.brm_raw(cc, w, m, imm, to);
    }

    /// `BrM16`.
    #[inline(never)]
    pub fn f_brm16(&mut self, cc: Cc, m: M, imm: u16, to: L) {
        if self.pend != 0 {
            return self.op(Op::BrM16 { cc, m, imm, to });
        }
        self.m_imm_jcc(0x66, false, 0x81, 7, &m, u32::from(imm), 2, cond(cc), to);
    }

    /// `BrMR`.
    #[inline(never)]
    pub fn f_brmr(&mut self, cc: Cc, m: M, src: V, to: L) {
        if self.pend != 0 {
            return self.op(Op::BrMR { cc, m, src, to });
        }
        self.brmr_raw(cc, m, src, to);
    }

    /// `MovR`.
    #[inline(never)]
    pub fn f_movr(&mut self, d: V, s: V) {
        if self.pend != 0 {
            return self.op(Op::MovR(d, s));
        }
        self.movr_raw(d, s);
    }

    /// `Mov`.
    #[inline(never)]
    pub fn f_mov(&mut self, v: V, i: u64) {
        if self.pend != 0 {
            return self.op(Op::Mov(v, i));
        }
        self.mov_raw(v, i);
    }

    /// `Add`, `Or`, `And`, `Sub`, `Xor` (`op`: the ALU group digit 0, 1, 4, 5, 6).
    #[inline(never)]
    pub fn f_alu(&mut self, op: u8, d: V, s: Src) {
        if self.pend != 0 {
            return self.op(match op {
                0 => Op::Add(d, s),
                1 => Op::Or(d, s),
                4 => Op::And(d, s),
                5 => Op::Sub(d, s),
                _ => Op::Xor(d, s),
            });
        }
        self.alu(op, d, s);
    }

    /// `Br`.
    #[inline(never)]
    pub fn f_br(&mut self, cc: Cc, a: V, b: Src, to: L) {
        if self.pend != 0 {
            return self.op(Op::Br { cc, a, b, to });
        }
        self.br_raw(cc, a, b, to);
    }

    /// `Jmp`.
    #[inline(never)]
    pub fn f_jmp(&mut self, l: L) {
        if self.pend != 0 {
            return self.op(Op::Jmp(l));
        }
        self.jmp_raw(l);
    }

    /// `Bind`.
    #[inline(never)]
    pub fn f_bind(&mut self, l: L) {
        if self.pend != 0 {
            return self.op(Op::Bind(l));
        }
        self.bind_raw(l);
    }

    /// Section 193BB: the machine code of a whole program encoded forwards by [`emit_program`] (no body piece, no reference wanted): the
    /// group buffer is the code, the references are resolved in place. `None`: a label bound twice or never, a reference out of range
    /// (what [`Direct::link`] reports as an error).
    fn finish_program(self, nprog: u32, nlabels: usize) -> Option<crate::x86::Emitted> {
        if self.bad || self.pend != 0 {
            return None;
        }
        let mut lo = LABEL_OFF_POOL.with(|p| p.take());
        lo.clear();
        lo.resize(nlabels, u32::MAX);
        for b in &self.binds {
            let Some(slot) = lo.get_mut(b.l as usize) else {
                if lo.capacity() <= 65536 {
                    LABEL_OFF_POOL.with(|p| p.set(lo));
                }
                return None;
            };
            if *slot != u32::MAX {
                if lo.capacity() <= 65536 {
                    LABEL_OFF_POOL.with(|p| p.set(lo));
                }
                return None;
            }
            *slot = b.fe;
        }
        let mut code = self.sc[..self.sn].to_vec();
        for &(pos, l) in &self.fix {
            let pos = pos as usize;
            let Some(&t) = lo.get(l as usize) else {
                if lo.capacity() <= 65536 {
                    LABEL_OFF_POOL.with(|p| p.set(lo));
                }
                return None;
            };
            if t == u32::MAX {
                if lo.capacity() <= 65536 {
                    LABEL_OFF_POOL.with(|p| p.set(lo));
                }
                return None;
            }
            let rel = i32::try_from(t as i64 - (pos as i64 + 4)).ok();
            let Some(rel) = rel else {
                if lo.capacity() <= 65536 {
                    LABEL_OFF_POOL.with(|p| p.set(lo));
                }
                return None;
            };
            code[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
        }
        let label_off: Vec<Option<usize>> = lo
            .iter()
            .take(nprog as usize)
            .map(|&t| (t != u32::MAX).then_some(t as usize))
            .collect();
        if lo.capacity() <= 65536 {
            LABEL_OFF_POOL.with(|p| p.set(lo));
        }
        Some(crate::x86::Emitted {
            code,
            label_off,
            refs: Vec::new(),
        })
    }

    /// Hot loop of [`emit_program`]: single match per micro-op, no `self.pend != 0` check until an `Op::Align(n > 1)` is seen.
    fn emit_ops_nopend<const HTRAMP: bool>(
        &mut self,
        ops: &[Op],
        nprog: u32,
        tramps: &mut Vec<(u64, L)>,
    ) {
        for (idx, op) in ops.iter().enumerate() {
            if self.op_body_ex::<HTRAMP>(op, nprog, tramps) {
                self.emit_ops_pend::<HTRAMP>(&ops[idx + 1..], nprog, tramps);
                return;
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn emit_ops_pend<const HTRAMP: bool>(
        &mut self,
        ops: &[Op],
        nprog: u32,
        tramps: &mut Vec<(u64, L)>,
    ) {
        for op in ops {
            if self.pend != 0 && self.flush_align(op) {
                continue;
            }
            let _ = self.op_body_ex::<HTRAMP>(op, nprog, tramps);
        }
    }

    /// Encodes `op`.
    #[inline]
    pub fn op(&mut self, op: Op) {
        if self.pend != 0 && self.flush_align(&op) {
            return;
        }
        let mut none = Vec::new();
        let _ = self.op_body_ex::<false>(&op, 0, &mut none);
    }

    /// [`BodyEnc::op`] assuming `self.pend == 0`. Returns `true` if `Op::Align(n > 1)` set `self.pend`.
    #[inline(always)]
    fn op_body_ex<const HTRAMP: bool>(
        &mut self,
        op: &Op,
        nprog: u32,
        tramps: &mut Vec<(u64, L)>,
    ) -> bool {
        match *op {
            Op::Bind(l) => self.bind_raw(l),
            Op::Ld { dst, w, m } => self.ld_raw(dst, w, m),
            Op::St { w, m, src } => self.st_raw(w, m, src),
            Op::Lea(d, m) => self.m_op(0, true, false, 0x8D, vr(d), &m, false),
            Op::LdF { dst, m } => self.m_op(0xF2, false, true, 0x10, dst, &m, false),
            Op::StF { m, src } => self.m_op(0xF2, false, true, 0x11, src, &m, false),
            Op::BrM { cc, w, m, imm, to } => self.brm_raw(cc, w, m, imm, to),
            Op::BrM16 { cc, m, imm, to } => {
                self.m_imm_jcc(0x66, false, 0x81, 7, &m, u32::from(imm), 2, cond(cc), to)
            }
            Op::TstM { cc, m, imm, to } => {
                self.m_imm_jcc(0, false, 0xF6, 0, &m, u32::from(imm), 1, cond(cc), to)
            }
            Op::BrMR { cc, m, src, to } => self.brmr_raw(cc, m, src, to),
            Op::AddM { w, m, imm } if w != W::B1 => self.addm_raw(w, m, imm),
            Op::MovR(d, s) => self.movr_raw(d, s),
            Op::Mov(v, i) => self.mov_raw(v, i),
            Op::Add(d, s) => self.alu(0, d, s),
            Op::Or(d, s) => self.alu(1, d, s),
            Op::And(d, s) => self.alu(4, d, s),
            Op::Sub(d, s) => self.alu(5, d, s),
            Op::Xor(d, s) => self.alu(6, d, s),
            Op::Br { cc, a, b, to } => self.br_raw(cc, a, b, to),
            Op::SubJl { d, imm, to } => {
                let mut t = T::new();
                Self::alu_ri(&mut t, 5, vr(d), imm);
                self.jcc(&mut t, 12, to);
                self.put(&t);
            }
            Op::SubJae { d, imm, to } => {
                let mut t = T::new();
                Self::alu_ri(&mut t, 5, vr(d), imm);
                self.jcc(&mut t, 3, to);
                self.put(&t);
            }
            Op::Jmp(l) => self.jmp_raw(l),
            Op::Mul(d, Src::V(v)) => {
                let mut t = T::new();
                let (d, s) = (vr(d), vr(v));
                t.head(0, true, true, 0xAF, d, s, false);
                t.rr(d, s);
                self.put(&t);
            }
            Op::Mul(d, Src::Imm(i)) => self.mul_imm_raw(d, i),
            Op::Neg(d) => self.unary_raw(3, d),
            Op::Not(d) => self.unary_raw(2, d),
            Op::Shl(d, n) | Op::ShlI(d, n) => self.shift_ri_raw(4, d, n),
            Op::ShrI(d, n) => self.shift_ri_raw(5, d, n),
            Op::SarI(d, n) => self.shift_ri_raw(7, d, n),
            Op::ShlV(d) => self.shift_cl_raw(4, d),
            Op::ShrV(d) => self.shift_cl_raw(5, d),
            Op::SDivRem { q, r, a, b } => self.sdivrem_raw(q, r, a, b),
            Op::UDiv { dst, a, b } => self.udiv_raw(dst, a, b),
            Op::MulHiUR { dst, a, b } => {
                assert!(b != 7, "MulHiUR multiplicand b must not be V7 (rax)");
                let mut wr = self.wr();
                // SAFETY: at most 9 bytes in the writer's room.
                unsafe {
                    if a != 7 {
                        wr.head_rr(0, true, false, 0x89, vr(a), 0); // mov rax, a
                    }
                    wr.head_rr(0, true, false, 0xF7, 4, vr(b)); // mul b
                    if dst != 8 {
                        wr.head_rr(0, true, false, 0x89, 2, vr(dst)); // mov dst, rdx
                    }
                }
                self.wdone(wr);
            }
            Op::CountSub { n, exit } => self.countsub_raw(n, exit),
            Op::Ret(c) => self.ret_raw(c),
            Op::CallH { f, a, b } => {
                if HTRAMP {
                    let l = match tramps.iter().find(|t| t.0 == f) {
                        Some(t) => t.1,
                        None => {
                            let l = nprog + tramps.len() as L;
                            tramps.push((f, l));
                            l
                        }
                    };
                    self.callh_tramp_raw(a, b, l);
                } else {
                    self.callh_raw(f, a, b);
                }
            }
            Op::CallCnt(off) => {
                let mut wr = self.wr();
                // SAFETY: at most 7 bytes in the writer's room (`call qword ptr [r15 + off]`).
                unsafe {
                    wr.b(0x41);
                    wr.b(0xFF);
                    if (-128..=127).contains(&off) {
                        wr.b(0x57);
                        wr.b(off as i8 as u8);
                    } else {
                        wr.b(0x97);
                        wr.dn(off as u32, 4);
                    }
                }
                self.wdone(wr);
            }
            Op::CallF { f, .. } => self.callf_raw(f),
            Op::SetFrame(v) => {
                let mut wr = self.wr();
                // mov rbx, vr(v)
                unsafe { wr.head_rr(0, true, false, 0x89, vr(v), 3) };
                self.wdone(wr);
            }
            Op::AddFrame(i) => {
                let mut wr = self.wr();
                unsafe { Self::walu_ri(&mut wr, 0, 3, i) };
                self.wdone(wr);
            }
            Op::SetCi(v) => {
                let mut wr = self.wr();
                // mov r13, vr(v)
                unsafe { wr.head_rr(0, true, false, 0x89, vr(v), 13) };
                self.wdone(wr);
            }
            Op::SetK(v) => {
                let mut wr = self.wr();
                // mov r14, vr(v)
                unsafe { wr.head_rr(0, true, false, 0x89, vr(v), 14) };
                self.wdone(wr);
            }
            Op::ReloadK => {
                let off = rn_core::jit_layout::callinfo::KCACHE as i32;
                self.m_op(
                    0,
                    true,
                    false,
                    0x8B,
                    14,
                    &M {
                        base: Base::Ci,
                        off,
                    },
                    false,
                );
            }
            Op::ReloadFrame { stack_off } => self.reload_frame_raw(stack_off),
            Op::FAdd(d, s) => self.fop_raw(0x58, d, s),
            Op::FSub(d, s) => self.fop_raw(0x5C, d, s),
            Op::FMul(d, s) => self.fop_raw(0x59, d, s),
            Op::FDiv(d, s) => self.fop_raw(0x5E, d, s),
            Op::I2F(d) => self.i2f_raw(d),
            Op::FBr { cc, a, b, to } if !matches!(cc, Cc::Ult | Cc::Uge) => {
                self.fbr_raw(cc, a, b, to)
            }
            Op::FNanX { a, to } => {
                let mut wr = self.wr();
                // SAFETY: 10 bytes in the writer's room.
                unsafe {
                    wr.head_rr(0x66, false, true, 0x2E, a, a);
                    self.wjcc(&mut wr, 10, to);
                }
                self.wdone(wr);
            }
            Op::GtoF(x, v) => self.movq_raw(true, x, vr(v)),
            Op::FtoG(v, x) => self.movq_raw(false, x, vr(v)),
            Op::FBin { op, dst, src } => {
                let o = match op {
                    FOp::Add => 0x58,
                    FOp::Sub => 0x5C,
                    FOp::Mul => 0x59,
                    FOp::Div => 0x5E,
                    FOp::Min => 0x5D,
                    FOp::Max => 0x5F,
                };
                let mut t = T::new();
                t.head(0xF2, false, true, o, dst, src, false);
                t.rr(dst, src);
                self.put(&t);
            }
            Op::FBin3 { op, dst, a, b } => {
                let o = match op {
                    FOp::Add => 0x58,
                    FOp::Sub => 0x5C,
                    FOp::Mul => 0x59,
                    FOp::Div => 0x5E,
                    FOp::Min => 0x5D,
                    FOp::Max => 0x5F,
                };
                let mut t = T::new();
                let r_inv = (!(dst >> 3)) & 1;
                let vvvv = (!a) & 0x0F;
                if (b >> 3) == 0 {
                    t.b(0xC5);
                    t.b((r_inv << 7) | (vvvv << 3) | 3);
                } else {
                    t.b(0xC4);
                    t.b((r_inv << 7) | 0x40 | 1);
                    t.b((vvvv << 3) | 3);
                }
                t.b(o);
                t.rr(dst, b);
                self.put(&t);
            }
            Op::FZero(d) => {
                let mut t = T::new();
                t.head(0, false, true, 0x57, d, d, false);
                t.rr(d, d);
                self.put(&t);
            }
            Op::MovF(d, s) => {
                let mut t = T::new();
                t.head(0, false, true, 0x28, d, s, false);
                t.rr(d, s);
                self.put(&t);
            }
            Op::FBrX { cc, a, b, to } if !matches!(cc, Cc::Ult | Cc::Uge) => {
                // (`ucomisd` + jump with the NaN rules of `x86::fbr`)
                let (x, y, c1) = match cc {
                    Cc::Lt => (b, a, 7),
                    Cc::Le => (b, a, 3),
                    Cc::Gt => (a, b, 7),
                    Cc::Ge => (a, b, 3),
                    _ => (a, b, 0),
                };
                let mut t = T::new();
                t.head(0x66, false, true, 0x2E, x, y, false);
                t.rr(x, y);
                match cc {
                    Cc::Eq => {
                        // `jp` over the `je`
                        t.b(0x0F);
                        t.b(0x8A);
                        t.d32(6);
                        self.put(&t);
                        let mut t = T::new();
                        self.jcc(&mut t, 4, to);
                        self.put(&t);
                    }
                    Cc::Ne => {
                        self.jcc(&mut t, 10, to);
                        self.put(&t);
                        let mut t = T::new();
                        self.jcc(&mut t, 5, to);
                        self.put(&t);
                    }
                    _ => {
                        self.jcc(&mut t, c1, to);
                        self.put(&t);
                    }
                }
            }
            Op::FBrNotX { cc, a, b, to } if matches!(cc, Cc::Lt | Cc::Le | Cc::Gt | Cc::Ge) => {
                let (x, y, c1) = match cc {
                    Cc::Lt => (b, a, 6),
                    Cc::Le => (b, a, 2),
                    Cc::Gt => (a, b, 6),
                    Cc::Ge => (a, b, 2),
                    _ => unreachable!(),
                };
                let mut t = T::new();
                t.head(0x66, false, true, 0x2E, x, y, false);
                t.rr(x, y);
                self.jcc(&mut t, c1, to);
                self.put(&t);
            }
            Op::ExitStub { exitno, to, nop } => self.exitstub_raw(exitno, to, nop),
            Op::JmpR(v) => {
                let mut t = T::new();
                let r = vr(v);
                t.head(0, false, false, 0xFF, 4, r, false);
                t.rr(4, r);
                self.put(&t);
            }
            // (`asm::KEEP_R14`: a marker for a pass over the micro-op list; emits nothing)
            Op::Align(1) => {}
            Op::Align(n) if self.abs && n.is_power_of_two() => {
                self.pend = n;
                return true;
            }
            Op::Sel(_) | Op::Align(_) | Op::Blob { .. } => self.bad = true,
            o => self.cold_op(o),
        }
        false
    }

    /// An op without its own encoder: through the general encoder into the scratch assembler, then copied.
    #[cold]
    #[inline(never)]
    fn cold_op(&mut self, o: Op) {
        self.cold_with(|a, lab| crate::x86::emit_plain(a, o, &lab));
    }

    /// Code written by `f` through the general assembler (`f` gets the assembler and the labels of the program by number), then copied.
    fn cold_with(&mut self, f: impl FnOnce(&mut Assembler, &dyn Fn(L) -> Label)) {
        let cold = self
            .cold
            .get_or_insert_with(|| Assembler::with_capacity(64, 0));
        let first = cold.label_at(0);
        // (a program label carries `Assembler::EXT`: the encoder's own labels, e.g. of a double compare, are the assembler's)
        f(cold, &|l| Label::renumber(first, l | Assembler::EXT));
        cold.resolve_own();
        let at = self.sn;
        let code = cold.code();
        let n = code.len();
        if self.sc.len() < at + n + 16 {
            self.sc.resize((at + n + 16) * 2, 0);
        }
        self.sc[at..at + n].copy_from_slice(code);
        self.sn = at + n;
        let (fix, bad) = (&mut self.fix, &mut self.bad);
        cold.ext_fixups(|pos, l, plain| {
            *bad |= !plain;
            fix.push(((at + pos) as u32, l));
        });
        self.bad |= cold.error().is_some();
        cold.reset();
    }

    /// Section 200BI (`fastemit=check`): the extent of the current group so far (bytes, references, bindings).
    #[inline]
    pub fn chk_mark(&self) -> [usize; 3] {
        [self.sn, self.fix.len(), self.binds.len()]
    }

    /// Section 200BI: what was encoded since `m` (bytes, references `(position, label)`, bindings `(label, offset, number)`), and whether the
    /// encoder is in a state the comparison understands.
    pub fn chk_peek(&self, m: [usize; 3]) -> (Vec<u8>, Vec<(u32, L)>, Vec<(L, u32, u32)>, bool) {
        (
            self.sc[m[0]..self.sn].to_vec(),
            self.fix[m[1]..].to_vec(),
            self.binds[m[2]..]
                .iter()
                .map(|b| (b.l, b.fe, b.k))
                .collect(),
            self.pend == 0 && !self.bad,
        )
    }

    /// Section 200BI: drops what was encoded since `m`.
    pub fn chk_rewind(&mut self, m: [usize; 3]) {
        self.sn = m[0];
        self.fix.truncate(m[1]);
        self.binds.truncate(m[2]);
    }

    /// The current place inside the group, for [`BodyEnc::end_group`]'s base: `(offset in the group, group, bindings of the group so far)`.
    #[inline]
    pub fn cut(&self) -> [u32; 3] {
        [
            self.sn as u32,
            self.g,
            (self.binds.len() - self.gbind) as u32,
        ]
    }

    /// Places the group in front of the body so far and starts the next one. Returns the distance of the group's start from the end of the
    /// body: an offset `o` inside the group ([`BodyEnc::cut`]) is `base - o` from the end.
    #[inline]
    pub fn end_group(&mut self) -> u32 {
        let n = self.sn;
        if n > self.top {
            self.grow(n);
        }
        let top = self.top - n;
        self.code[top..top + n].copy_from_slice(&self.sc[..n]);
        self.top = top;
        let base = (self.code.len() - top) as u32;
        for f in &mut self.fix[self.gfix..] {
            f.0 = base - f.0;
        }
        for b in &mut self.binds[self.gbind..] {
            b.fe = base - b.fe;
        }
        self.gfix = self.fix.len();
        self.gbind = self.binds.len();
        self.g += 1;
        self.sn = 0;
        base
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, need: usize) {
        let old = self.code.len();
        let len = old - self.top;
        let cap = old * 2 + need + 64;
        let mut v = vec![0u8; cap];
        v[cap - len..].copy_from_slice(&self.code[self.top..]);
        self.code = v;
        self.top = cap - len;
    }

    /// The blob. `cuts`: per IR instruction its [`BodyEnc::cut`] with the offset made a distance from the end (`base - o`).
    pub fn finish(mut self, mut cuts: Vec<[u32; 3]>) -> Option<Blob> {
        if self.bad || self.sn != 0 {
            return None;
        }
        let len = (self.code.len() - self.top) as u32;
        for f in &mut self.fix {
            f.0 = len - f.0;
        }
        for b in &mut self.binds {
            b.fe = len - b.fe;
        }
        for c in &mut cuts {
            c[0] = len - c[0];
        }
        // program order: by offset; at one offset the earlier group (the larger number) first, then the order inside the group
        self.binds.sort_by_key(|b| (b.fe, u32::MAX - b.g, b.k));
        Some(Blob {
            buf: std::mem::take(&mut self.code),
            start: self.top,
            fix: std::mem::take(&mut self.fix),
            binds: std::mem::take(&mut self.binds),
            cuts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Mi, Program};

    /// The bytes of `ops` through the micro-op list and the general encoder.
    fn old(ops: &[Op], nlabels: u32) -> Vec<u8> {
        let mut ops = ops.to_vec();
        for l in 0..nlabels {
            ops.push(Op::Bind(l));
        }
        let p = Program {
            ops,
            nlabels,
            blob: None,
        };
        crate::x86::emit(&p).expect("old encoder").code
    }

    /// The bytes of `ops` through the body encoder (one group per op, pushed last to first as the fused pass does), spliced into a program.
    fn new(ops: &[Op], nlabels: u32) -> Vec<u8> {
        let mut e = BodyEnc::new(8);
        let mut cuts = vec![[0u32; 3]; ops.len()];
        for (i, o) in ops.iter().enumerate().rev() {
            cuts[i] = e.cut();
            e.op(*o);
            let base = e.end_group();
            cuts[i][0] = base - cuts[i][0];
        }
        let blob = e.finish(cuts).expect("blob");
        let mut prog = vec![Op::Blob {
            from: 0,
            to: blob.end(),
        }];
        for l in 0..nlabels {
            prog.push(Op::Bind(l));
        }
        let p = Program {
            ops: prog,
            nlabels,
            blob: Some(std::sync::Arc::new(blob)),
        };
        crate::x86::emit(&p).expect("new encoder").code
    }

    fn mems() -> Vec<M> {
        let mut v = Vec::new();
        let mut bases = vec![Base::Frame, Base::Ci, Base::Thread, Base::K, Base::Cnt];
        bases.extend((0..crate::ir::NV as u8).map(Base::Reg));
        for base in bases {
            for off in [0, 8, -8, 127, -128, 128, -129, 0x1234, -0x12345] {
                v.push(M { base, off });
            }
        }
        v
    }

    /// Section 193BB: a tier-1 style program (labels, forward and backward jumps, helper calls through trampolines or not, ops the lean
    /// encoders do not take) through [`emit_program`] gives the code and the label offsets of `x86::emit` (with the tier-1 settings).
    #[test]
    fn emit_program_matches_emit() {
        let m = |base, off| M { base, off };
        let mut ops = vec![Op::Bind(0)];
        for k in 0..40u32 {
            let r = (k % 7) as u8;
            ops.push(Op::Ld {
                dst: r,
                w: [W::B1, W::B4, W::B8][(k % 3) as usize],
                m: m(Base::Frame, (k as i32 - 20) * 16),
            });
            ops.push(Op::Br {
                cc: Cc::Eq,
                a: r,
                b: Src::Imm(k as i32 % 3),
                to: 1 + k % 3,
            });
            ops.push(Op::CallH {
                f: 0x1000 + u64::from(k % 4),
                a: k,
                b: 7,
            });
            ops.push(Op::Mov(r, u64::from(k) << (k % 40)));
            ops.push(Op::St {
                w: W::B8,
                m: m(Base::Ci, 8 * k as i32),
                src: Src::V(r),
            });
            ops.push(Op::ShlV(r.min(5)));
            ops.push(Op::CountSub { n: 3, exit: 2 });
            if k % 5 == 0 {
                ops.push(Op::Bind(4 + k));
                ops.push(Op::Jmp(0));
            }
        }
        ops.push(Op::ReloadFrame { stack_off: 24 });
        ops.push(Op::Ret(2));
        for l in 1..4 {
            ops.push(Op::Bind(l));
        }
        ops.push(Op::Ret(0));
        let p = Program {
            ops,
            nlabels: 44,
            blob: None,
        };
        for htramp in [false, true] {
            let want = crate::x86::with_tier1(htramp, || crate::x86::emit(&p)).expect("emit");
            let got = emit_program(&p, htramp).expect("emit_program");
            assert_eq!(got.code, want.code, "code, htramp {htramp}");
            assert_eq!(got.label_off, want.label_off, "labels, htramp {htramp}");
            let via = crate::x86::emit_t1(&p, htramp).expect("emit_t1");
            assert_eq!(via.code, want.code);
        }
        // a program the direct encoder does not take (a label never bound) falls back and fails as `emit` does
        let bad = Program {
            ops: vec![Op::Jmp(1), Op::Bind(0)],
            nlabels: 2,
            blob: None,
        };
        assert!(emit_program(&bad, false).is_none());
        assert_eq!(
            crate::x86::emit_t1(&bad, false).is_err(),
            crate::x86::emit(&bad).is_err()
        );
    }

    /// Section 209BR: the raw encoders the lean `TNEW` emitter uses directly (`shl r, imm8`, `CallH`, `lea`, `movsd`, `add [m], imm`) give the
    /// general encoder's bytes.
    #[test]
    fn wave15_tier1_direct_encoders_match_x86() {
        let mut p = Program::default();
        let l0 = p.label();
        let l1 = p.label();
        p.push(Op::CountSub { n: 5, exit: l0 });
        p.push(Op::CountSub { n: 200, exit: l1 });
        p.push(Op::Neg(0));
        p.push(Op::Neg(6));
        p.push(Op::Not(1));
        p.push(Op::Mul(2, Src::Imm(7)));
        p.push(Op::Mul(3, Src::Imm(1000)));
        p.push(Op::Shl(0, 4));
        p.push(Op::ShlI(4, 3));
        p.push(Op::ShrI(5, 1));
        p.push(Op::SarI(2, 63));
        p.push(Op::ShlV(0));
        p.push(Op::ShrV(1));
        p.push(Op::SDivRem {
            q: 0,
            r: 1,
            a: 2,
            b: 3,
        });
        p.push(Op::UDiv { dst: 4, a: 0, b: 5 });
        p.push(Op::MulHiUR { dst: 8, a: 7, b: 1 });
        p.push(Op::MulHiUR { dst: 2, a: 3, b: 4 });
        p.push(Op::SetFrame(0));
        p.push(Op::AddFrame(32));
        p.push(Op::SetCi(1));
        p.push(Op::SetK(2));
        p.push(Op::ReloadK);
        p.push(Op::ReloadFrame { stack_off: 48 });
        p.push(Op::FAdd(0, 1));
        p.push(Op::FSub(2, 3));
        p.push(Op::FMul(4, 5));
        p.push(Op::FDiv(0, 2));
        p.push(Op::I2F(3));
        p.push(Op::FBr {
            cc: Cc::Lt,
            a: 0,
            b: 1,
            to: l0,
        });
        p.push(Op::FBr {
            cc: Cc::Le,
            a: 2,
            b: 3,
            to: l1,
        });
        p.push(Op::FBr {
            cc: Cc::Gt,
            a: 4,
            b: 5,
            to: l0,
        });
        p.push(Op::FBr {
            cc: Cc::Ge,
            a: 0,
            b: 2,
            to: l1,
        });
        p.push(Op::FBr {
            cc: Cc::Eq,
            a: 1,
            b: 3,
            to: l0,
        });
        p.push(Op::FBr {
            cc: Cc::Ne,
            a: 2,
            b: 4,
            to: l1,
        });
        p.push(Op::FNanX { a: 0, to: l0 });
        p.push(Op::FNanX { a: 9, to: l1 });
        p.push(Op::GtoF(2, 3));
        p.push(Op::FtoG(4, 11));
        p.push(Op::CallF {
            f: 0x1234_5678_9abc_def0,
            two_args: false,
        });
        p.push(Op::CallH {
            f: 0xdead_beef_cafe_babe,
            a: 11,
            b: 22,
        });
        p.push(Op::CallH {
            f: 0xdead_beef_cafe_babe,
            a: 33,
            b: 44,
        });
        p.push(Op::Ret(0));
        p.push(Op::Ret(5));
        p.push(Op::Bind(l0));
        p.push(Op::Bind(l1));
        for htramp in [false, true] {
            let direct = emit_program(&p, htramp).expect("direct emit_program");
            let ref_em =
                crate::x86::with_tier1(htramp, || crate::x86::emit(&p)).expect("x86::emit");
            assert_eq!(direct.code, ref_em.code, "mismatch for htramp={htramp}");
            assert_eq!(direct.label_off, ref_em.label_off);
        }
    }

    #[test]
    fn tnew_raw_encoders_match_the_general_encoder() {
        let nv = crate::ir::NV as u8;
        let fwd = |f: &dyn Fn(&mut BodyEnc)| {
            let mut e = BodyEnc::forward(64);
            f(&mut e);
            assert!(!e.bad);
            e.sc[..e.sn].to_vec()
        };
        for d in 0..nv {
            for n in [1u8, 8, 31] {
                let got = fwd(&|e| e.shli_raw(d, n));
                assert_eq!(got, old(&[Op::ShlI(d, n)], 0), "shl {d} {n}");
            }
        }
        for f in [0u64, 1, 0x7fff_dead_beef, u64::MAX, 0x1234_5678_9abc_def0] {
            for (a, b) in [(0u32, 0u32), (0x100, 3), (0x300, 4), (u32::MAX, u32::MAX)] {
                let got = fwd(&|e| e.callh_raw(f, a, b));
                assert_eq!(got, old(&[Op::CallH { f, a, b }], 0), "callh {f:x} {a} {b}");
            }
        }
        for m in mems() {
            for r in 0..nv {
                assert_eq!(fwd(&|e| e.lea_raw(r, m)), old(&[Op::Lea(r, m)], 0));
            }
            for x in 0..16u8 {
                assert_eq!(
                    fwd(&|e| e.fmem_raw(1, x, m)),
                    old(&[Op::LdF { dst: x, m }], 0)
                );
                assert_eq!(
                    fwd(&|e| e.fmem_raw(2, x, m)),
                    old(&[Op::StF { m, src: x }], 0)
                );
            }
            for imm in [0, 1, -1, 127, 128, -128, -129, 0x7fff_ffff] {
                for w in [W::B4, W::B8] {
                    assert_eq!(
                        fwd(&|e| e.addm_raw(w, m, imm)),
                        old(&[Op::AddM { w, m, imm }], 0)
                    );
                }
            }
        }
    }

    #[test]
    fn lean_encoders_match_the_general_encoder() {
        let nv = crate::ir::NV as u8;
        let imms = [0i32, 1, -1, 127, -128, 128, -129, 0x7FFF_FFFF, i32::MIN];
        let ccs = [
            Cc::Eq,
            Cc::Ne,
            Cc::Lt,
            Cc::Le,
            Cc::Gt,
            Cc::Ge,
            Cc::Ult,
            Cc::Uge,
        ];
        let mut ops: Vec<Op> = Vec::new();
        for m in mems() {
            for r in 0..nv {
                for w in [W::B1, W::B4, W::B8] {
                    ops.push(Op::Ld { dst: r, w, m });
                    ops.push(Op::St {
                        w,
                        m,
                        src: Src::V(r),
                    });
                }
                ops.push(Op::Lea(r, m));
                ops.push(Op::BrMR {
                    cc: ccs[usize::from(r) % 8],
                    m,
                    src: r,
                    to: 1,
                });
            }
            for x in 0..16u8 {
                ops.push(Op::LdF { dst: x, m });
                ops.push(Op::StF { m, src: x });
            }
            for (k, &imm) in imms.iter().enumerate() {
                for w in [W::B1, W::B4, W::B8] {
                    ops.push(Op::St {
                        w,
                        m,
                        src: Src::Imm(imm),
                    });
                    ops.push(Op::BrM {
                        cc: ccs[k % 8],
                        w,
                        m,
                        imm,
                        to: 0,
                    });
                }
                ops.push(Op::AddM { w: W::B4, m, imm });
                ops.push(Op::AddM { w: W::B8, m, imm });
                ops.push(Op::BrM16 {
                    cc: if k % 2 == 0 { Cc::Eq } else { Cc::Ne },
                    m,
                    imm: imm as u16,
                    to: 1,
                });
                ops.push(Op::TstM {
                    cc: if k % 2 == 0 { Cc::Eq } else { Cc::Ne },
                    m,
                    imm: imm as u8,
                    to: 0,
                });
            }
        }
        for d in 0..nv {
            for s in 0..nv {
                ops.push(Op::MovR(d, s));
                for (k, mk) in [Op::Add, Op::Sub, Op::And, Op::Or, Op::Xor, Op::Mul]
                    .iter()
                    .enumerate()
                {
                    ops.push(mk(d, Src::V(s)));
                    ops.push(mk(d, Src::Imm(imms[(usize::from(d + s) + k) % imms.len()])));
                }
                for &cc in &ccs {
                    ops.push(Op::Br {
                        cc,
                        a: d,
                        b: Src::V(s),
                        to: 0,
                    });
                }
            }
            for &imm in &imms {
                ops.push(Op::Br {
                    cc: ccs[usize::from(d) % 8],
                    a: d,
                    b: Src::Imm(imm),
                    to: 1,
                });
                ops.push(Op::SubJl { d, imm, to: 0 });
                ops.push(Op::SubJae { d, imm, to: 1 });
            }
            for i in [
                0u64,
                1,
                0xFFFF_FFFF,
                0x1_0000_0000,
                u64::MAX,
                (-129i64) as u64,
                0x8000_0000,
                (i64::from(i32::MIN)) as u64,
                0x7FF8_0000_0000_0001,
            ] {
                ops.push(Op::Mov(d, i));
            }
        }
        for a in 0..16u8 {
            ops.push(Op::FZero(a));
            for b in 0..16u8 {
                ops.push(Op::MovF(a, b));
                for op in [FOp::Add, FOp::Sub, FOp::Mul, FOp::Div, FOp::Min, FOp::Max] {
                    ops.push(Op::FBin { op, dst: a, src: b });
                }
                for &cc in &ccs[..6] {
                    ops.push(Op::FBrX { cc, a, b, to: 1 });
                }
                for &cc in &[Cc::Lt, Cc::Le, Cc::Gt, Cc::Ge] {
                    ops.push(Op::FBrNotX { cc, a, b, to: 1 });
                }
            }
        }
        ops.push(Op::Jmp(0));
        ops.push(Op::Jmp(1));
        // ops without an encoder of their own (the general encoder's bytes are copied), with labels of their own and of the program
        ops.push(Op::LdI {
            dst: 1,
            w: W::B8,
            m: Mi {
                base: 2,
                idx: 3,
                scale: 8,
                off: 16,
            },
        });
        ops.push(Op::FBr {
            cc: Cc::Eq,
            a: 1,
            b: 2,
            to: 1,
        });
        ops.push(Op::F2IExact {
            dst: 7,
            src: 3,
            to: 0,
        });
        ops.push(Op::CountSub { n: 5, exit: 1 });
        ops.push(Op::ShlI(3, 4));
        // every op alone (the bytes of one instruction), then all of them in one body (offsets, references, growth of the buffers)
        for o in &ops {
            assert_eq!(new(&[*o], 2), old(&[*o], 2), "{o:?}");
        }
        assert_eq!(new(&ops, 2), old(&ops, 2));
    }

    #[test]
    fn bindings_and_cuts_keep_the_program_order() {
        // two groups; the second (earlier in the program) ends with a binding, the first starts with one: a cut between them keeps each on its side
        let mut e = BodyEnc::new(8);
        let mut cuts = vec![[0u32; 3]; 2];
        e.op(Op::Bind(1));
        cuts[1] = e.cut();
        e.op(Op::Jmp(0));
        let base = e.end_group();
        cuts[1][0] = base - cuts[1][0];
        cuts[0] = e.cut();
        e.op(Op::Jmp(1));
        e.op(Op::Bind(0));
        let base = e.end_group();
        cuts[0][0] = base - cuts[0][0];
        let blob = e.finish(cuts).expect("blob");
        let end = blob.end();
        let p = Program {
            ops: vec![
                Op::Blob { from: 0, to: 2 },
                Op::Mov(0, 1),
                Op::Blob { from: 2, to: end },
            ],
            nlabels: 2,
            blob: Some(std::sync::Arc::new(blob)),
        };
        let got = crate::x86::emit(&p).expect("emit");
        let want = crate::x86::emit(&Program {
            ops: vec![
                Op::Jmp(1),
                Op::Bind(0),
                Op::Bind(1),
                Op::Mov(0, 1),
                Op::Jmp(0),
            ],
            nlabels: 2,
            blob: None,
        })
        .expect("emit");
        assert_eq!(got.code, want.code);
        assert_eq!(got.label_off, want.label_off);
    }

    /// A whole program through the forward encoder and the linker (a trace the fused pass did not take, a deferred stub): the head
    /// padding of a loop at every offset inside its line, exit stubs, labels in both directions, the references asked for.
    #[test]
    fn forward_programs_link_like_the_general_encoder() {
        for lead in 0..70usize {
            let mut ops = vec![Op::Bind(0)];
            // (`lead` bytes in front of the padding: every alignment case, the short `jmp` over a long padding and the plain `nop`s)
            ops.extend(std::iter::repeat_n(Op::Pad(1), lead));
            ops.extend([
                Op::Br {
                    cc: Cc::Lt,
                    a: 1,
                    b: Src::Imm(7),
                    to: 3,
                },
                Op::Align(64),
                Op::Pad((lead % 40) as u8),
                Op::Bind(1),
                Op::Ld {
                    dst: 2,
                    w: W::B8,
                    m: M {
                        base: Base::Frame,
                        off: 24,
                    },
                },
                Op::Align(1),
                Op::SubJae {
                    d: 2,
                    imm: 1,
                    to: 1,
                },
                Op::Align(16),
                Op::Bind(2),
                Op::ExitStub {
                    exitno: 5,
                    to: 3,
                    nop: true,
                },
                Op::ExitStub {
                    exitno: 6,
                    to: 3,
                    nop: false,
                },
                Op::Bind(3),
                Op::Mov(7, 0x1234_5678_9ABC),
                Op::JmpR(7),
                Op::Pad(5),
                Op::Jmp(2),
            ]);
            let want_refs = [false, false, true, true];
            let old = crate::x86::emit_ex(
                &Program {
                    ops: ops.clone(),
                    nlabels: 4,
                    blob: None,
                },
                &want_refs,
            )
            .expect("old");
            let mut f = BodyEnc::forward(0);
            for o in &ops {
                f.op(*o);
            }
            let new = Direct {
                f,
                blob: None,
                pieces: Vec::new(),
                nlabels: 4,
            }
            .link(&want_refs)
            .expect("link");
            assert_eq!(new.code, old.code, "lead {lead}");
            assert_eq!(new.label_off, old.label_off, "lead {lead}");
            assert_eq!(new.refs, old.refs, "lead {lead}");
        }
        // an alignment behind a body piece has no offset to align: refused (the trace falls back)
        let mut f = BodyEnc::forward(0);
        f.piece_placed();
        f.op(Op::Align(64));
        assert!(f.bad);
    }

    /// Not a test: `BENC_N=1000000 BENC_MODE=ld|br|grp perf stat -e instructions:u cargo test --release ... bench_encode -- --ignored`.
    #[test]
    #[ignore]
    fn bench_encode() {
        let n: usize = std::env::var("BENC_N")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mode = std::env::var("BENC_MODE").unwrap_or_default();
        let mut e = BodyEnc::new(1 << 20);
        let mut sum = 0u32;
        for i in 0..n {
            let r = (i % 9) as u8;
            let m = M {
                base: if i % 3 == 0 {
                    Base::Frame
                } else {
                    Base::Reg(r)
                },
                off: (i % 64) as i32 * 8,
            };
            match mode.as_str() {
                "ld" => e.op(std::hint::black_box(Op::Ld {
                    dst: r,
                    w: W::B8,
                    m,
                })),
                "br" => e.op(std::hint::black_box(Op::Br {
                    cc: Cc::Lt,
                    a: r,
                    b: Src::Imm(5),
                    to: 3,
                })),
                "grp" => {}
                _ => {}
            }
            if mode == "grp" || i % 4 == 3 {
                if mode == "grp" {
                    e.op(std::hint::black_box(Op::Ld {
                        dst: r,
                        w: W::B8,
                        m,
                    }));
                }
                sum = sum.wrapping_add(e.end_group());
            }
            if e.code.len() - e.top > 1 << 19 {
                e.top = e.code.len();
                e.fix.clear();
                e.gfix = 0;
            }
        }
        std::hint::black_box(sum);
    }
}
