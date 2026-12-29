//! Register liveness of a prototype's bytecode (F4 snapshot pruning, docs/JIT_TRACE.md TR3 / D7).
//!
//! [`live_in`] computes, per instruction, the set of registers that may be read on some path from the instruction before
//! being written (a backward dataflow over the bytecode CFG). Everything the analysis cannot describe exactly is
//! over-approximated: instructions that read an open range (`CALL B=0`, `RETURN B=0`, `SETLIST B=0`, ...), generic-`for`
//! instructions, `CLOSE`, `VARARGPREP` and unknown opcodes read every register from `A` up (or all); definitions are only
//! recorded where they are unconditional, so a missed definition keeps a register live. A prototype with `TBC`, a jump
//! out of the code, or a CFG the analysis cannot follow has no result (`None`: nothing is pruned).
//!
//! [`prunable`] turns the liveness into the sets a trace snapshot may drop at each pc: the dead *temporaries* (registers
//! at or above the active locals around the pc, never a register an inner closure captures).

use rn_core::func::Proto;
use rn_core::instruction::Instruction;
use rn_core::ver::active::OpCode;

/// A set of registers `0..256`.
pub type Set = [u64; 4];

const EMPTY: Set = [0; 4];

trait Bits: Copy + PartialEq {
    const EMPTY: Self;
    fn one(r: u32) -> Self;
    fn range(a: u32, n: u32) -> Self;
    fn from(a: u32) -> Self;
    fn or(self, b: Self) -> Self;
    fn minus(self, b: Self) -> Self;
}

impl Bits for Set {
    const EMPTY: Self = EMPTY;
    #[inline]
    fn one(r: u32) -> Self {
        one(r)
    }
    #[inline]
    fn range(a: u32, n: u32) -> Self {
        range(a, n)
    }
    #[inline]
    fn from(a: u32) -> Self {
        from(a)
    }
    #[inline]
    fn or(self, b: Self) -> Self {
        or(self, b)
    }
    #[inline]
    fn minus(self, b: Self) -> Self {
        minus(self, b)
    }
}

impl Bits for u64 {
    const EMPTY: Self = 0;
    #[inline]
    fn one(r: u32) -> Self {
        if r < 64 {
            1u64 << r
        } else {
            0
        }
    }
    #[inline]
    fn range(a: u32, n: u32) -> Self {
        let lo = a.min(64);
        let hi = a.saturating_add(n).min(64);
        if lo >= hi {
            0
        } else {
            (!0u64 << lo) & (!0u64 >> (64 - hi))
        }
    }
    #[inline]
    fn from(a: u32) -> Self {
        if a < 64 {
            !0u64 << a
        } else {
            0
        }
    }
    #[inline]
    fn or(self, b: Self) -> Self {
        self | b
    }
    #[inline]
    fn minus(self, b: Self) -> Self {
        self & !b
    }
}

fn one(r: u32) -> Set {
    let mut s = EMPTY;
    s[(r as usize >> 6) & 3] |= 1 << (r & 63);
    s
}

/// Registers `a ..= a + n - 1` (clamped to 256).
fn range(a: u32, n: u32) -> Set {
    let lo = a.min(256);
    let hi = a.saturating_add(n).min(256);
    if lo >= hi {
        return EMPTY;
    }
    let w0 = (lo >> 6) as usize;
    let w1 = ((hi - 1) >> 6) as usize;
    let m0 = !0u64 << (lo & 63);
    let m1 = !0u64 >> ((64 - (hi & 63)) & 63);
    let mut s = EMPTY;
    if w0 == w1 {
        s[w0] = m0 & m1;
    } else {
        s[w0] = m0;
        for w in &mut s[w0 + 1..w1] {
            *w = !0u64;
        }
        s[w1] = m1;
    }
    s
}

/// Registers `a ..`.
fn from(a: u32) -> Set {
    range(a, 256u32.saturating_sub(a))
}

fn or(a: Set, b: Set) -> Set {
    [a[0] | b[0], a[1] | b[1], a[2] | b[2], a[3] | b[3]]
}

fn minus(a: Set, b: Set) -> Set {
    [a[0] & !b[0], a[1] & !b[1], a[2] & !b[2], a[3] & !b[3]]
}

/// Section 76.9: is the set empty?
#[inline]
pub fn is_empty(s: &Set) -> bool {
    s.iter().all(|&w| w == 0)
}

/// Is register `r` in `s`?
pub fn has(s: &Set, r: u32) -> bool {
    r < 256 && s[(r as usize) >> 6] & (1 << (r & 63)) != 0
}

/// Deliberate faults of the analysis, for the mutant runner (all false in production).
#[derive(Clone, Copy, Debug, Default)]
pub struct Faults {
    /// Jumps backwards do not count as successors (loop-carried registers look dead).
    pub no_backedges: bool,
    /// Open-ended reads (`B == 0` of `CALL`, `RETURN`, `TAILCALL`, `SETLIST`) read nothing.
    pub open_empty: bool,
    /// Liveness is ignored: every register is dead.
    pub ignore_live: bool,
    /// Every register is a temporary: the active locals are not protected.
    pub ignore_locals: bool,
    /// B2 (`opencall`, not a fault): a `CALL` with `C == 0` defines every register from `A` up.
    pub open_call_defs: bool,
    /// Mutant `opencall_defs_low` (with `open_call_defs`): the open-result `CALL` defines every register from `A - 2` up (kills the pending
    /// operand of an enclosing expression).
    pub open_defs_low: bool,
}

/// The effect of one instruction: registers read, registers unconditionally written, and the successors (`-1` = none).
struct Eff<B> {
    uses: B,
    defs: B,
    succ: [i32; 2],
}

fn is_arith(op: OpCode) -> bool {
    use OpCode::*;
    matches!(
        op,
        Addi | Addk
            | Subk
            | Mulk
            | Modk
            | Powk
            | Divk
            | Idivk
            | Bandk
            | Bork
            | Bxork
            | Shli
            | Shri
            | Add
            | Sub
            | Mul
            | Mod
            | Pow
            | Div
            | Idiv
            | Band
            | Bor
            | Bxor
            | Shl
            | Shr
    )
}

fn is_mmbin(op: Option<OpCode>) -> bool {
    matches!(op, Some(OpCode::Mmbin | OpCode::Mmbini | OpCode::Mmbink))
}

/// `None`: the proto has an instruction the analysis refuses (`TBC`) or a jump out of range.
fn effect<B: Bits>(code: &[u32], pc: usize, f: Faults) -> Option<Eff<B>> {
    use OpCode::*;
    let n = code.len() as i64;
    let i = Instruction(code[pc]);
    let (a, b, c) = (i.a(), i.b(), i.c());
    let next = pc as i64 + 1;
    let mut e = Eff {
        uses: B::EMPTY,
        defs: B::EMPTY,
        succ: [-1, -1],
    };
    let Some(op) = i.opcode() else {
        e.uses = B::from(0);
        return Some(Eff {
            uses: e.uses,
            defs: e.defs,
            succ: [
                if next >= 0 && next < n {
                    next as i32
                } else {
                    return None;
                },
                -1,
            ],
        });
    };
    // `RK(C)`: a register when `k` is clear
    let open = |a: u32| if f.open_empty { B::EMPTY } else { B::from(a) };
    let rk_c = |i: Instruction| if i.k() == 0 { B::one(i.c()) } else { B::EMPTY };
    let mut succ64: [i64; 2] = [next, -1];
    match op {
        Move => {
            e.uses = B::one(b);
            e.defs = B::one(a);
        }
        Loadi | Loadf | Loadk | Loadfalse | Loadtrue | Getupval | Gettabup | Newtable | Closure => {
            e.defs = B::one(a);
        }
        Loadkx => e.defs = B::one(a),
        Lfalseskip => {
            e.defs = B::one(a);
            succ64 = [pc as i64 + 2, -1];
        }
        Loadnil => e.defs = B::range(a, b + 1),
        Setupval => e.uses = B::one(a),
        Gettable => {
            e.uses = B::or(B::one(b), B::one(c));
            e.defs = B::one(a);
        }
        Geti | Getfield | Unm | Bnot | Not | Len => {
            e.uses = B::one(b);
            e.defs = B::one(a);
        }
        Settabup => e.uses = rk_c(i),
        Settable => e.uses = B::or(B::or(B::one(a), B::one(b)), rk_c(i)),
        Seti | Setfield => e.uses = B::or(B::one(a), rk_c(i)),
        // (the key is a register when `k` is clear: read it conservatively in both versions)
        SelfOp => {
            e.uses = B::or(B::one(b), rk_c(i));
            e.defs = B::or(B::one(a), B::one(a + 1));
        }
        op if is_arith(op) => {
            let two = matches!(
                op,
                Add | Sub | Mul | Mod | Pow | Div | Idiv | Band | Bor | Bxor | Shl | Shr
            );
            e.uses = if two {
                B::or(B::one(b), B::one(c))
            } else {
                B::one(b)
            };
            e.defs = B::one(a);
            if is_mmbin(code.get(pc + 1).and_then(|&w| Instruction(w).opcode())) {
                succ64 = [next, pc as i64 + 2];
            }
        }
        // the metamethod result goes to `A` of the arithmetic instruction before
        Mmbin => {
            e.uses = B::or(B::one(a), B::one(b));
            if pc > 0 {
                e.defs = B::one(Instruction(code[pc - 1]).a());
            }
        }
        Mmbini | Mmbink => {
            e.uses = B::one(a);
            if pc > 0 {
                e.defs = B::one(Instruction(code[pc - 1]).a());
            }
        }
        Concat => {
            e.uses = B::range(a, b);
            e.defs = B::one(a);
        }
        Close => e.uses = B::from(a),
        Tbc => return None,
        Jmp => succ64 = [next + i64::from(i.sj()), -1],
        Eq | Lt | Le => {
            e.uses = B::or(B::one(a), B::one(b));
            succ64 = [next, next + 1];
        }
        Eqk | Eqi | Lti | Lei | Gti | Gei | Test => {
            e.uses = B::one(a);
            succ64 = [next, next + 1];
        }
        Testset => {
            e.uses = B::one(b);
            succ64 = [next, next + 1];
        }
        Call => {
            e.uses = if b == 0 { open(a) } else { B::range(a, b) };
            if c >= 2 {
                e.defs = B::range(a, c - 1);
            } else if c == 0 && f.open_call_defs {
                // B2: the results are `A .. top`; the open reader that follows (`CALL` / `RETURN` / `SETLIST` with `B == 0`) reads only them,
                // and the registers above `top` are free temporaries that the code generator writes before it reads them
                e.defs = B::from(if f.open_defs_low {
                    a.saturating_sub(2)
                } else {
                    a
                });
            }
        }
        Tailcall => {
            e.uses = if b == 0 { open(a) } else { B::range(a, b) };
            succ64 = [-1, -1];
        }
        Return => {
            e.uses = match b {
                0 => open(a),
                1 => B::EMPTY,
                _ => B::range(a, b - 1),
            };
            succ64 = [-1, -1];
        }
        Return0 => succ64 = [-1, -1],
        Return1 => {
            e.uses = B::one(a);
            succ64 = [-1, -1];
        }
        Forloop => {
            e.uses = B::range(a, 3);
            succ64 = [next, next - i64::from(i.bx())];
        }
        Forprep => {
            e.uses = B::range(a, 3);
            succ64 = [next, next + i64::from(i.bx()) + 1];
        }
        Tforprep => {
            e.uses = B::from(a);
            succ64 = [next + i64::from(i.bx()), -1];
        }
        Tforcall => e.uses = B::from(a),
        Tforloop => {
            e.uses = B::from(a);
            succ64 = [next, next - i64::from(i.bx())];
        }
        Setlist => {
            #[cfg(rustynail_lua54)]
            let n = i.b();
            #[cfg(not(rustynail_lua54))]
            let n = i.vb();
            e.uses = if n == 0 { open(a) } else { B::range(a, n + 1) };
        }
        Vararg => {
            if c >= 2 {
                e.defs = B::range(a, c - 1);
            }
        }
        #[cfg(not(rustynail_lua54))]
        Getvarg => {
            e.uses = B::or(B::one(b), B::one(c));
            e.defs = B::one(a);
        }
        #[cfg(not(rustynail_lua54))]
        Errnnil => e.uses = B::one(a),
        Varargprep => e.uses = B::from(0),
        Extraarg => {}
        _ => e.uses = B::from(0),
    }
    let mut succ = [-1i32; 2];
    for k in 0..2 {
        let t = succ64[k];
        if t == -1 {
            continue;
        }
        // a successor past the last instruction is a malformed function: refuse (the compiler always ends with a RETURN)
        if t < 0 || t >= n {
            return None;
        }
        succ[k] = if f.no_backedges && t <= pc as i64 {
            -1
        } else {
            t as i32
        };
    }
    Some(Eff {
        uses: e.uses,
        defs: e.defs,
        succ,
    })
}

/// The registers live before every instruction (`out[pc]`), or `None` when the analysis refuses the code.
pub fn live_in(code: &[u32]) -> Option<Vec<Set>> {
    live_in_with(code, Faults::default())
}

fn live_in_generic<B: Bits>(code: &[u32], f: Faults) -> Option<Vec<B>> {
    let n = code.len();
    let mut eff = Vec::with_capacity(n);
    for pc in 0..n {
        eff.push(effect::<B>(code, pc, f)?);
    }
    let mut live = vec![B::EMPTY; n];
    let mut changed = true;
    while changed {
        changed = false;
        for pc in (0..n).rev() {
            let e = &eff[pc];
            let mut out = B::EMPTY;
            if e.succ[0] >= 0 {
                out = B::or(out, live[e.succ[0] as usize]);
            }
            if e.succ[1] >= 0 {
                out = B::or(out, live[e.succ[1] as usize]);
            }
            let l = B::or(e.uses, B::minus(out, e.defs));
            if l != live[pc] {
                live[pc] = l;
                changed = true;
            }
        }
    }
    Some(live)
}

/// [`live_in`] with deliberate faults (mutants).
pub fn live_in_with(code: &[u32], f: Faults) -> Option<Vec<Set>> {
    live_in_generic::<Set>(code, f)
}

/// For every pc, the registers a snapshot taken before that instruction may leave out of its map when they hold a
/// number: registers that are dead there (no path reads them before writing them), at or above the active local
/// variables of the neighbourhood (`pc - 1 ..= pc + 1`, so a hook that sees `pc` either side of the instruction still
/// finds every local), and not captured by an inner closure. `None`: no pruning for this prototype (no debug information
/// on the locals, `TBC`, ...).
pub fn prunable(p: &Proto) -> Option<Vec<Set>> {
    prunable_with(p, Faults::default())
}

#[derive(Default)]
struct LiveScratch {
    diff: Vec<i32>,
    eff64: Vec<Eff<u64>>,
    live64: Vec<u64>,
    eff256: Vec<Eff<Set>>,
    live256: Vec<Set>,
}

thread_local! {
    static LIVE_POOL: std::cell::Cell<Option<Box<LiveScratch>>> = const { std::cell::Cell::new(None) };
}

fn live_in_pooled<B: Bits>(
    code: &[u32],
    f: Faults,
    eff: &mut Vec<Eff<B>>,
    live: &mut Vec<B>,
) -> Option<()> {
    let n = code.len();
    eff.clear();
    eff.reserve(n);
    for pc in 0..n {
        eff.push(effect::<B>(code, pc, f)?);
    }
    live.clear();
    live.resize(n, B::EMPTY);
    let mut changed = true;
    while changed {
        changed = false;
        for pc in (0..n).rev() {
            let e = &eff[pc];
            let mut out = B::EMPTY;
            if e.succ[0] >= 0 {
                out = B::or(out, live[e.succ[0] as usize]);
            }
            if e.succ[1] >= 0 {
                out = B::or(out, live[e.succ[1] as usize]);
            }
            let l = B::or(e.uses, B::minus(out, e.defs));
            if l != live[pc] {
                live[pc] = l;
                changed = true;
            }
        }
    }
    Some(())
}

/// [`prunable`] with deliberate faults (mutants).
pub fn prunable_with(p: &Proto, f: Faults) -> Option<Vec<Set>> {
    let locvars = p.locvars();
    if locvars.is_empty() {
        return None;
    }
    let mut sc = LIVE_POOL.with(|c| c.take()).unwrap_or_default();
    let res = prunable_with_scratch(p, f, &mut sc);
    if sc.diff.capacity() <= 16384 && sc.eff64.capacity() <= 16384 && sc.eff256.capacity() <= 16384
    {
        LIVE_POOL.with(|c| c.set(Some(sc)));
    }
    res
}

fn prunable_with_scratch(p: &Proto, f: Faults, sc: &mut LiveScratch) -> Option<Vec<Set>> {
    let code = p.code();
    let locvars = p.locvars();
    let n = code.len();
    let maxs = u32::from(p.maxstacksize);
    if !f.ignore_locals {
        sc.diff.clear();
        sc.diff.resize(n + 2, 0);
        for l in locvars {
            if l.startpc < l.endpc && (l.startpc as usize) <= n + 1 {
                let s = l.startpc as usize;
                let e = (l.endpc as usize).min(n + 1);
                if s < e {
                    sc.diff[s] += 1;
                    sc.diff[e] -= 1;
                }
            }
        }
        let mut cur = 0i32;
        for v in &mut sc.diff[..=n] {
            cur += *v;
            *v = cur;
        }
    }
    let nact = &sc.diff;
    let n_loc_at = |pc: usize| -> u32 {
        if f.ignore_locals {
            0
        } else {
            (if pc > 0 { nact[pc - 1] } else { 0 })
                .max(nact[pc])
                .max(nact[pc + 1]) as u32
        }
    };
    if p.maxstacksize <= 64 {
        live_in_pooled::<u64>(code, f, &mut sc.eff64, &mut sc.live64)?;
        if f.ignore_live {
            sc.live64.fill(0);
        }
        let mut captured = 0u64;
        for q in p.protos() {
            for u in q.upvalue_descs() {
                if u.instack {
                    captured |= u64::one(u32::from(u.idx));
                }
            }
        }
        return Some(
            (0..n)
                .map(|pc| {
                    let nl = n_loc_at(pc);
                    [
                        u64::range(nl, maxs.saturating_sub(nl)) & !sc.live64[pc] & !captured,
                        0,
                        0,
                        0,
                    ]
                })
                .collect(),
        );
    }
    live_in_pooled::<Set>(code, f, &mut sc.eff256, &mut sc.live256)?;
    if f.ignore_live {
        sc.live256.iter_mut().for_each(|l| *l = EMPTY);
    }
    let mut captured = EMPTY;
    for q in p.protos() {
        for u in q.upvalue_descs() {
            if u.instack {
                captured = or(captured, one(u32::from(u.idx)));
            }
        }
    }
    Some(
        (0..n)
            .map(|pc| {
                let nl = n_loc_at(pc);
                minus(
                    minus(range(nl, maxs.saturating_sub(nl)), sc.live256[pc]),
                    captured,
                )
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range_naive(a: u32, n: u32) -> Set {
        let mut s = EMPTY;
        for r in a..a.saturating_add(n).min(256) {
            s[(r as usize) >> 6] |= 1 << (r & 63);
        }
        s
    }

    #[test]
    fn sets() {
        assert!(has(&range(3, 2), 3) && has(&range(3, 2), 4) && !has(&range(3, 2), 5));
        assert!(has(&from(250), 255) && !has(&from(250), 249));
        assert!(has(&one(200), 200));
        let a_vals = [0, 1, 3, 63, 64, 65, 127, 128, 191, 192, 250, 255, 256];
        let n_vals = [0, 1, 2, 63, 64, 65, 128, 256, u32::MAX];
        for &a in &a_vals {
            assert_eq!(from(a), range_naive(a, 256u32.saturating_sub(a)));
            assert_eq!(<u64 as Bits>::from(a), from(a)[0]);
            for &n in &n_vals {
                assert_eq!(range(a, n), range_naive(a, n), "range({a}, {n})");
                assert_eq!(
                    <u64 as Bits>::range(a, n),
                    range_naive(a, n)[0],
                    "u64::range({a}, {n})"
                );
            }
        }
    }

    #[test]
    fn straight_line() {
        // r2 = r0 + r1 (+ MMBIN); return r2
        let code = [
            Instruction::abck(OpCode::Add, 2, 0, 1, 0).0,
            Instruction::abck(OpCode::Mmbin, 0, 1, 6, 0).0,
            Instruction::abck(OpCode::Return1, 2, 2, 0, 0).0,
        ];
        let l = live_in(&code).unwrap();
        assert!(has(&l[0], 0) && has(&l[0], 1) && !has(&l[0], 2));
        assert!(has(&l[2], 2) && !has(&l[2], 0));
    }

    #[test]
    fn u64_matches_set_across_faults() {
        let cases: &[&[u32]] = &[
            // straight line + arithmetic + MMBIN
            &[
                Instruction::abck(OpCode::Add, 2, 0, 1, 0).0,
                Instruction::abck(OpCode::Mmbin, 0, 1, 6, 0).0,
                Instruction::abck(OpCode::Return1, 2, 2, 0, 0).0,
            ],
            // FORPREP / FORLOOP + LOADNIL + CALL c=0 + RETURN
            &[
                Instruction::abx(OpCode::Loadnil, 3, 4).0,
                Instruction::abx(OpCode::Forprep, 0, 2).0,
                Instruction::abck(OpCode::Call, 4, 2, 0, 0).0,
                Instruction::abck(OpCode::Return, 4, 0, 0, 0).0,
                Instruction::abx(OpCode::Forloop, 0, 2).0,
                Instruction::abck(OpCode::Return0, 0, 1, 0, 0).0,
            ],
            // TBC refused
            &[
                Instruction::abck(OpCode::Tbc, 0, 0, 0, 0).0,
                Instruction::abck(OpCode::Return0, 0, 1, 0, 0).0,
            ],
        ];
        let faults = [
            Faults::default(),
            Faults {
                no_backedges: true,
                ..Faults::default()
            },
            Faults {
                open_empty: true,
                ..Faults::default()
            },
            Faults {
                open_call_defs: true,
                ..Faults::default()
            },
            Faults {
                open_call_defs: true,
                open_defs_low: true,
                ..Faults::default()
            },
        ];
        for code in cases {
            for &f in &faults {
                let s = live_in_with(code, f);
                let u = live_in_generic::<u64>(code, f);
                match (s, u) {
                    (None, None) => {}
                    (Some(sv), Some(uv)) => {
                        assert_eq!(sv.len(), uv.len());
                        for (sw, uw) in sv.iter().zip(uv.iter()) {
                            assert_eq!(sw[0], *uw);
                        }
                    }
                    (a, b) => panic!("mismatch: {a:?} vs {b:?}"),
                }
            }
        }
    }
}
