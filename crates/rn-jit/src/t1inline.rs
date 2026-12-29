//! BUNDLE-T1I: inline fast paths for the cheapest, very hot built-ins in the tier-1 `CALL` template.
//!
//! A native call through `jit_call` costs about 185 instructions (the template, the helper's native path, the library
//! body); the body of `type`, `math.floor`, `string.byte` ... is a handful of instructions. When the callee of a `CALL` is
//! not a Lua closure, the template tests its *identity* (the light C function pointer, or for `type` a C closure whose
//! function pointer is `type`'s) against the addresses registered by the library (`jit_hooks`), and for a match runs the
//! built-in's fast path inline: argument guards, the result stored exactly where `post_call` would leave it (`R[A]`),
//! `top` = the end of the result, and the result also stored in the slot above the arguments where the native would have
//! pushed it (a dead copy, so that the stack above `top` is what the generic path leaves, TR3). Anything else (a user replaced the
//! function, another argument count or type, a value the fast path does not cover, an error) takes the generic `jit_call`
//! path *with nothing changed*, so the library raises the identical error. The entry guards (hooks, Ctrl-C, instruction
//! count, `top`, `savedpc`) are those of the generic path and run before.
//!
//! The table [`BUILTINS`] is the whole design: one row per built-in with its limit bit, call shape, identity and emitter.
//! The limit `t1inline` (`CallEnv::inl`) is a bit mask of the rows (ablation); mutants flip single guards (`CallEnv::inl_mut`).

use super::{ciw, fr, thw, Cx};
use crate::ir::{Base, Cc, Mi, Op, Src, L, M, V, W, X};
use rn_core::func::Proto;
use rn_core::instruction::Instruction;
use rn_core::jit_hooks::{self, libfn, thread as thr};
use rn_core::jit_layout::{callinfo as ci, cclosure, lclosure, proto, string as lstr, table};
use rn_core::value::{
    ctb, LUA_VCCL, LUA_VLCF, LUA_VLNGSTR, LUA_VNUMFLT, LUA_VNUMINT, LUA_VSHRSTR, LUA_VTABLE,
    LUA_VTHREAD, LUA_VTRUE,
};
use rn_core::ver::active::OpCode;

/// Limit bit of [`CallEnv::inl`](super::calls::CallEnv::inl): `type`.
pub const B_TYPE: u16 = 1;
/// `math.floor`.
pub const B_FLOOR: u16 = 2;
/// `math.abs`.
pub const B_ABS: u16 = 4;
/// `math.max`.
pub const B_MAX: u16 = 8;
/// `math.min`.
pub const B_MIN: u16 = 16;
/// `math.sqrt`.
pub const B_SQRT: u16 = 32;
/// `string.byte`.
pub const B_BYTE: u16 = 64;
/// `string.len`.
pub const B_LEN: u16 = 128;
/// `select('#', ...)`.
pub const B_SELECT: u16 = 256;
/// `rawlen`.
pub const B_RAWLEN: u16 = 512;
/// H2a: `setmetatable(t, mt)` (also as a statement and in tail position).
pub const B_SETMT: u16 = 1024;
/// All rows of the `t1inline` limit.
pub const B_ALL: u16 = 2047;
/// Section 118 (`coent` bit 6, not a `t1inline` bit): `coroutine.yield(...)` as a statement or with one result, through `jit_t1_yield`.
pub const B_YIELD: u16 = 2048;
/// Section 118 (`coent` bit 7, not a `t1inline` bit): `coroutine.resume(co, ...)` with 0..=3 results, through `jit_t1_resume`.
pub const B_RESUME: u16 = 4096;

/// Mutant bit of [`CallEnv::inl_mut`](super::calls::CallEnv::inl_mut) (test-only; always 0 without the `tr_mutants` feature): the `type` identity test is skipped.
pub const M_TYPE_IDENT: u16 = 1;
/// The light-C-function identity test is skipped.
pub const M_LCF_IDENT: u16 = 2;
/// `math.floor` of a float uses the truncation when the value is not exactly an integer (NaN, infinities, huge).
pub const M_FLOOR_EXACT: u16 = 4;
/// `math.max` / `math.min` of floats compares with `<=` (picks the second operand for equal values: -0.0 / 0.0).
pub const M_MM_LE: u16 = 8;
/// `string.byte` accepts an index below 1.
pub const M_BYTE_LO: u16 = 16;
/// `math.abs` of a float keeps the sign.
pub const M_ABS_FLT: u16 = 32;
/// `select('#', ...)` answers the argument count instead of count - 1.
pub const M_SELECT_N: u16 = 64;
/// `rawlen` of a table does not check that the element after the length hint is empty.
pub const M_RAWLEN_NEXT: u16 = 128;
/// `math.sqrt` of an integer reads the integer's bits as a float.
pub const M_SQRT_INT: u16 = 256;
/// `type` answers the upvalue of the *next* basic type.
pub const M_TYPE_IDX: u16 = 512;
/// H2a: `setmetatable` does not check that the new metatable has the cached "no `__gc`" bit (a `__gc` metatable would not register the finalizer).
pub const M_SETMT_GC: u16 = 1024;
/// H2a: `setmetatable` does not check that the table is not black (the collector's barrier would be missing).
pub const M_SETMT_BLACK: u16 = 2048;
/// H2a: `setmetatable` does not check that the table has no metatable yet (a `__metatable` field would not protect it).
pub const M_SETMT_OLD: u16 = 4096;
/// H2a: `setmetatable` does not check that the second argument is a table (`nil`, a number or nothing is stored as a metatable).
pub const M_SETMT_ARG: u16 = 8192;
/// H2a: the inline tail call of a built-in also charges the instruction count of the `RETURN` it replaces (the interpreter does not execute it).
pub const M_TAIL_COUNT: u16 = 16384;
/// H2a: the inline tail call of a built-in is also taken in a metamethod frame.
pub const M_TAIL_MM: u16 = 32768;

/// The call site being compiled.
#[derive(Clone, Copy)]
pub(crate) struct Site {
    pub a: u32,
    pub b: u32,
    pub next: L,
    pub slow: L,
    pub mu: u16,
    /// `C` of the `CALL` (a `TAILCALL` counts as 0: one result in `R[A]`, `top` after it).
    pub c: u32,
    /// Section 118: the pc of the `CALL`.
    pub pc: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A light C function: `R[A]` has tag `LUA_VLCF` and the function pointer as payload.
    Light,
    /// A C closure whose function pointer (`CClosure::f`) is the registered address.
    Closure,
}

/// Per-prototype call-site masks: key = address of the prototype's code, value = one limit mask per instruction.
pub type SiteHints = std::collections::HashMap<usize, Box<[u16]>>;

type Emit = fn(&mut Cx<'_>, &Site);

struct Builtin {
    bit: u16,
    /// Lower-case fragments of the callee names that make the row worth emitting at a site (see [`site_hints`]).
    names: &'static [&'static str],
    kind: Kind,
    /// The registered address (0 = unknown: the row is skipped).
    addr: fn() -> usize,
    /// Call shapes (`B` of the `CALL`) the emitter handles.
    shape: fn(u32) -> bool,
    /// The emitter also handles `C == 1` (no result wanted: the call as a statement).
    c1: bool,
    emit: Emit,
}

fn a_type() -> usize {
    jit_hooks::type_fn_addr()
}
fn a_floor() -> usize {
    jit_hooks::intrinsic_addr(jit_hooks::intr::FLOOR)
}
fn a_abs() -> usize {
    jit_hooks::intrinsic_addr(jit_hooks::intr::ABS)
}
fn a_max() -> usize {
    jit_hooks::intrinsic_addr(jit_hooks::intr::MAX)
}
fn a_min() -> usize {
    jit_hooks::intrinsic_addr(jit_hooks::intr::MIN)
}
fn a_sqrt() -> usize {
    jit_hooks::intrinsic_addr(jit_hooks::intr::SQRT)
}
fn a_byte() -> usize {
    jit_hooks::libfn_addr(libfn::STR_BYTE)
}
fn a_len() -> usize {
    jit_hooks::strlen_addr()
}
fn a_select() -> usize {
    jit_hooks::select_addr()
}
fn a_rawlen() -> usize {
    jit_hooks::libfn_addr(libfn::RAWLEN)
}

fn a_setmt() -> usize {
    jit_hooks::setmt_addr()
}

fn a_yield() -> usize {
    rn_std::lib_coroutine::jit_yield_addr()
}

fn fixed_args(b: u32) -> bool {
    b >= 1
}

fn a_resume() -> usize {
    rn_std::lib_coroutine::jit_resume_addr()
}

fn resume_args(b: u32) -> bool {
    b >= 2
}

fn one_arg(b: u32) -> bool {
    b == 2
}
fn two_args(b: u32) -> bool {
    b == 3
}
fn byte_shape(b: u32) -> bool {
    b == 2 || b == 3
}
fn select_shape(b: u32) -> bool {
    b == 0 || b >= 2
}

/// The rows, most frequent first (the identity tests are tried in this order).
static BUILTINS: &[Builtin] = &[
    Builtin {
        bit: B_TYPE,
        names: &["type"],
        kind: Kind::Closure,
        addr: a_type,
        shape: one_arg,
        c1: false,
        emit: |c, s| c.t1i_type(s),
    },
    Builtin {
        bit: B_FLOOR,
        names: &["floor"],
        kind: Kind::Light,
        addr: a_floor,
        shape: one_arg,
        c1: false,
        emit: |c, s| c.t1i_floor(s),
    },
    Builtin {
        bit: B_BYTE,
        names: &["byte"],
        kind: Kind::Light,
        addr: a_byte,
        shape: byte_shape,
        c1: false,
        emit: |c, s| c.t1i_byte(s),
    },
    Builtin {
        bit: B_MAX,
        names: &["max"],
        kind: Kind::Light,
        addr: a_max,
        shape: two_args,
        c1: false,
        emit: |c, s| c.t1i_max(s),
    },
    Builtin {
        bit: B_MIN,
        names: &["min"],
        kind: Kind::Light,
        addr: a_min,
        shape: two_args,
        c1: false,
        emit: |c, s| c.t1i_min(s),
    },
    Builtin {
        bit: B_ABS,
        names: &["abs"],
        kind: Kind::Light,
        addr: a_abs,
        shape: one_arg,
        c1: false,
        emit: |c, s| c.t1i_abs(s),
    },
    Builtin {
        bit: B_SQRT,
        names: &["sqrt"],
        kind: Kind::Light,
        addr: a_sqrt,
        shape: one_arg,
        c1: false,
        emit: |c, s| c.t1i_sqrt(s),
    },
    Builtin {
        bit: B_LEN,
        names: &["len"],
        kind: Kind::Light,
        addr: a_len,
        shape: one_arg,
        c1: false,
        emit: |c, s| c.t1i_len(s),
    },
    Builtin {
        bit: B_SELECT,
        names: &["select"],
        kind: Kind::Light,
        addr: a_select,
        shape: select_shape,
        c1: false,
        emit: |c, s| c.t1i_select(s),
    },
    Builtin {
        bit: B_RAWLEN,
        names: &["rawlen"],
        kind: Kind::Light,
        addr: a_rawlen,
        shape: one_arg,
        c1: false,
        emit: |c, s| c.t1i_rawlen(s),
    },
    Builtin {
        bit: B_SETMT,
        names: &["setmetatable"],
        kind: Kind::Light,
        addr: a_setmt,
        shape: two_args,
        c1: true,
        emit: |c, s| c.t1i_setmt(s),
    },
    Builtin {
        bit: B_YIELD,
        names: &["yield"],
        kind: Kind::Light,
        addr: a_yield,
        shape: fixed_args,
        c1: true,
        emit: |c, s| c.t1i_yield(s),
    },
    Builtin {
        bit: B_RESUME,
        names: &["resume"],
        kind: Kind::Light,
        addr: a_resume,
        shape: resume_args,
        c1: true,
        emit: |c, s| c.t1i_resume(s),
    },
];

/// The limit bits whose rows exist for this process (addresses registered, CPU features present).
pub fn available() -> u16 {
    let mut m = 0;
    for r in BUILTINS {
        if usable(r) {
            m |= r.bit;
        }
    }
    m
}

fn usable(r: &Builtin) -> bool {
    (r.addr)() != 0 && (r.bit != B_FLOOR || std::is_x86_feature_detected!("sse4.1"))
}

/// The rows whose names occur in `name` (lower-cased).
fn name_mask(name: &[u8]) -> u16 {
    let lower = name.to_ascii_lowercase();
    let mut m = 0;
    for r in BUILTINS {
        if r.names
            .iter()
            .any(|n| lower.windows(n.len()).any(|w| w == n.as_bytes()))
        {
            m |= r.bit;
        }
    }
    m
}

/// The name the code gives the callee of the `CALL` at `pc` whose function register is `reg`: the constant key of the `GETTABUP` /
/// `GETFIELD` / `SELF` that loaded it, the name of the upvalue (`GETUPVAL`) or local (`MOVE`) it was copied from. 0 = no known name
/// (or not a built-in's): the site gets no inline code.
fn callee_mask(p: &Proto, pc: usize, reg: u32, depth: u32) -> u16 {
    let code = p.code();
    let k = p.k();
    let key = |idx: u32| {
        k.get(idx as usize)
            .and_then(|v| v.as_string())
            .map_or(0, |s| name_mask(s.as_bytes()))
    };
    for q in (pc.saturating_sub(256)..pc).rev() {
        let i = Instruction(code[q]);
        let Some(op) = i.opcode() else { continue };
        if i.a() != reg {
            continue;
        }
        return match op {
            OpCode::Gettabup | OpCode::Getfield => key(i.c()),
            OpCode::SelfOp => {
                if i.k() != 0 {
                    key(i.c())
                } else {
                    0
                }
            }
            OpCode::Getupval => p
                .upvalue_descs()
                .get(i.b() as usize)
                .and_then(|u| u.name())
                .map_or(0, |n| name_mask(n.get().as_bytes())),
            OpCode::Move => match p.local_name(i.b() as i32 + 1, pc as i32) {
                Some(n) => name_mask(n.get().as_bytes()),
                None if depth < 3 => callee_mask(p, q, i.b(), depth + 1),
                None => 0,
            },
            OpCode::Gettable
            | OpCode::Geti
            | OpCode::Loadk
            | OpCode::Loadkx
            | OpCode::Loadi
            | OpCode::Loadf
            | OpCode::Loadfalse
            | OpCode::Loadtrue
            | OpCode::Closure
            | OpCode::Newtable
            | OpCode::Call
            | OpCode::Concat
            | OpCode::Vararg => 0,
            _ => continue,
        };
    }
    0
}

/// The per-instruction masks of `p`: at a `CALL` with one or no wanted result, the rows whose names the callee carries (a stripped chunk
/// has no names: every row). A site whose callee has no recognisable name gets no inline code: the identity tests of the rows
/// cost instructions on every call of another native, so only the call sites that look like the built-in are given them.
pub fn site_hints(p: &Proto) -> Box<[u16]> {
    let code = p.code();
    let stripped = p.source().is_none();
    let mut out = vec![0u16; code.len()];
    for pc in 0..code.len() {
        let i = Instruction(code[pc]);
        let op = i.opcode();
        // (`C` = 1, a call as a statement, is only done for the rows that handle it; a `TAILCALL` has one result like `C` = 0)
        // (section 118: `coroutine.resume` with two or three results too, `C` 3 / 4)
        if (op == Some(OpCode::Call) && i.c() <= 4) || op == Some(OpCode::Tailcall) {
            let m = if stripped {
                B_ALL | B_YIELD | B_RESUME
            } else {
                callee_mask(p, pc, i.a(), 0)
            };
            out[pc] = if op == Some(OpCode::Call) && i.c() >= 3 {
                m & B_RESUME
            } else if op == Some(OpCode::Call) && i.c() == 1 {
                m & (B_SETMT | B_YIELD | B_RESUME)
            } else if op != Some(OpCode::Call) || i.c() == 0 {
                m & !(B_YIELD | B_RESUME) // (the coroutine rows: fixed results of a `CALL` only)
            } else {
                m
            };
        }
    }
    out.into_boxed_slice()
}

fn m_reg(v: V, off: i32) -> M {
    M {
        base: Base::Reg(v),
        off,
    }
}

impl Cx<'_> {
    /// The rows enabled for a call shape.
    fn t1i_rows(inl: u16, b: u32, c: u32) -> Vec<&'static Builtin> {
        BUILTINS
            .iter()
            .filter(|r| {
                inl & r.bit != 0
                    && (r.shape)(b)
                    && (c != 1 || r.c1)
                    && ((r.bit != B_YIELD && r.bit != B_RESUME) || c >= 1)
                    && (r.bit == B_RESUME || c <= 2)
                    && usable(r)
            })
            .collect()
    }

    /// The limit mask of the rows worth emitting at the `CALL` at `pc` (the prototype's [`site_hints`]; every row without them).
    fn t1i_site_mask(&self, pc: u32) -> u16 {
        let env = self.env();
        if env.hints.is_null() {
            return B_ALL;
        }
        // SAFETY: the map lives in the state's `JitData`, which outlives every lowering (see `CallEnv::hints`).
        let m = unsafe { &*env.hints };
        m.get(&self.cfg.code_addr)
            .map_or(B_ALL, |v| v.get(pc as usize).copied().unwrap_or(0))
    }

    /// Whether any row applies to a call with `B` = `b`, `C` = `c` (then the caller branches non-Lua-closures to the label it
    /// passes to [`Cx::t1i_emit`]).
    pub(crate) fn t1i_applies(&self, pc: u32, b: u32, c: u32) -> bool {
        let inl = self.env().inl & self.t1i_site_mask(pc);
        inl != 0
            && (c <= 2 || (inl & B_RESUME != 0 && c <= 4))
            && !Self::t1i_rows(inl, b, c).is_empty()
    }

    /// Emits the inline built-ins at `notlcl` (`V0` = the callee's tag byte, `V5` = `top`). Control leaves to `next` (done) or
    /// `slow` (nothing has been changed: the generic call).
    pub(crate) fn t1i_emit(
        &mut self,
        pc: u32,
        (a, b, c): (u32, u32, u32),
        next: L,
        slow: L,
        notlcl: L,
    ) {
        let env = self.env();
        let rows = Self::t1i_rows(env.inl & self.t1i_site_mask(pc), b, c);
        let mu = env.inl_mut;
        let site = Site {
            a,
            b,
            next,
            slow,
            mu,
            c,
            pc,
        };
        self.op(Op::Bind(notlcl));
        let lights: Vec<&Builtin> = rows
            .iter()
            .copied()
            .filter(|r| r.kind == Kind::Light)
            .collect();
        let closures: Vec<&Builtin> = rows
            .iter()
            .copied()
            .filter(|r| r.kind == Kind::Closure)
            .collect();
        if !lights.is_empty() {
            let not_lcf = self.p.label();
            self.br(Cc::Ne, 0, Src::Imm(i32::from(LUA_VLCF)), not_lcf);
            self.ld(1, W::B8, fr(a, 8));
            for r in lights {
                let fail = self.p.label();
                if mu & M_LCF_IDENT == 0 {
                    self.op(Op::Mov(2, (r.addr)() as u64));
                    self.br(Cc::Ne, 1, Src::V(2), fail);
                }
                (r.emit)(self, &site);
                self.op(Op::Bind(fail));
            }
            self.op(Op::Jmp(slow));
            self.op(Op::Bind(not_lcf));
        }
        if !closures.is_empty() {
            self.br(Cc::Ne, 0, Src::Imm(i32::from(ctb(LUA_VCCL))), slow);
            self.ld(1, W::B8, fr(a, 8));
            for r in closures {
                let fail = self.p.label();
                if mu & M_TYPE_IDENT == 0 {
                    self.ld(2, W::B8, m_reg(1, cclosure::F as i32));
                    self.op(Op::Mov(3, (r.addr)() as u64));
                    self.br(Cc::Ne, 2, Src::V(3), fail);
                }
                (r.emit)(self, &site);
                self.op(Op::Bind(fail));
            }
        }
        self.op(Op::Jmp(slow));
    }

    /// Stores the result `(tag, payload)` in `R[A]` and the dead copy above the arguments, sets `top` after the result and
    /// leaves to the continuation.
    fn t1i_store(&mut self, s: &Site, tag: Src, pay: V, dead: bool) {
        self.t1i_store_d(s, tag, pay, dead.then_some(s.a + s.b + 1));
    }

    /// [`Cx::t1i_store`] with the register of the dead copy given (`None`: no dead copy).
    fn t1i_store_d(&mut self, s: &Site, tag: Src, pay: V, dead: Option<u32>) {
        if s.c != 1 {
            self.op(Op::St {
                w: W::B8,
                m: fr(s.a, 0),
                src: tag,
            });
            self.st(W::B8, fr(s.a, 8), pay);
        }
        if let Some(d) = dead {
            self.op(Op::St {
                w: W::B8,
                m: fr(d, 0),
                src: tag,
            });
            self.st(W::B8, fr(d, 8), pay);
        }
        self.t1i_done(s);
    }

    fn t1i_store_int(&mut self, s: &Site, pay: V) {
        self.t1i_store(s, Src::Imm(i32::from(LUA_VNUMINT)), pay, true);
    }

    /// `top` = `R[A + 1]` (one result), continue.
    fn t1i_done(&mut self, s: &Site) {
        // (`C` = 1: no result wanted, `top` = `R[A]`, like `moveresults` of the generic path)
        self.ld(5, W::B8, ciw(ci::FUNC));
        self.op(Op::Add(5, Src::Imm((s.a + 2 - u32::from(s.c == 1)) as i32)));
        self.st(W::B8, thw(thr::TOP), 5);
        self.op(Op::Jmp(s.next));
    }

    /// `type(x)`: the closure's upvalue of `x`'s basic type (`V1` = the closure).
    pub(crate) fn t1i_type(&mut self, s: &Site) {
        self.ld(2, W::B1, fr(s.a + 1, 0));
        self.op(Op::And(2, Src::Imm(0x0f)));
        if s.mu & M_TYPE_IDX != 0 {
            self.op(Op::Add(2, Src::Imm(1)));
        }
        self.ld(3, W::B1, m_reg(1, cclosure::NUPVALUES as i32));
        self.br(Cc::Uge, 2, Src::V(3), s.slow);
        self.op(Op::ShlI(2, 4));
        self.op(Op::Add(2, Src::V(1)));
        self.ld(3, W::B8, m_reg(2, cclosure::UPVALS as i32));
        self.ld(4, W::B8, m_reg(2, cclosure::UPVALS as i32 + 8));
        self.t1i_store(s, Src::V(3), 4, true);
    }

    /// `math.floor(x)` (`x` an integer: itself; a float whose floor is exactly an integer: that integer).
    pub(crate) fn t1i_floor(&mut self, s: &Site) {
        let flt = self.p.label();
        self.ld(2, W::B1, fr(s.a + 1, 0));
        self.ld(3, W::B8, fr(s.a + 1, 8));
        self.br(Cc::Ne, 2, Src::Imm(i32::from(LUA_VNUMINT)), flt);
        self.t1i_store_int(s, 3);
        self.op(Op::Bind(flt));
        self.br(Cc::Ne, 2, Src::Imm(i32::from(LUA_VNUMFLT)), s.slow);
        const X2: X = 2;
        self.op(Op::GtoF(X2, 3));
        self.op(Op::FFloor(X2, X2));
        if s.mu & M_FLOOR_EXACT != 0 {
            let ok = self.p.label();
            self.op(Op::F2IExact {
                dst: 4,
                src: X2,
                to: ok,
            });
            self.op(Op::Bind(ok));
        } else {
            self.op(Op::F2IExact {
                dst: 4,
                src: X2,
                to: s.slow,
            });
        }
        self.t1i_store_int(s, 4);
    }

    /// `math.abs(x)`.
    pub(crate) fn t1i_abs(&mut self, s: &Site) {
        let flt = self.p.label();
        self.ld(2, W::B1, fr(s.a + 1, 0));
        self.ld(3, W::B8, fr(s.a + 1, 8));
        self.br(Cc::Ne, 2, Src::Imm(i32::from(LUA_VNUMINT)), flt);
        self.op(Op::MovR(4, 3));
        self.op(Op::SarI(4, 63));
        self.op(Op::Xor(3, Src::V(4)));
        self.op(Op::Sub(3, Src::V(4)));
        self.t1i_store_int(s, 3);
        self.op(Op::Bind(flt));
        self.br(Cc::Ne, 2, Src::Imm(i32::from(LUA_VNUMFLT)), s.slow);
        if s.mu & M_ABS_FLT == 0 {
            self.op(Op::Mov(4, 0x7fff_ffff_ffff_ffff));
            self.op(Op::And(3, Src::V(4)));
        }
        self.t1i_store(s, Src::Imm(i32::from(LUA_VNUMFLT)), 3, true);
    }

    pub(crate) fn t1i_max(&mut self, s: &Site) {
        self.t1i_minmax(s, true);
    }
    pub(crate) fn t1i_min(&mut self, s: &Site) {
        self.t1i_minmax(s, false);
    }

    /// `math.max(a, b)` / `math.min(a, b)` of two integers or two floats (T6: or one of each) (`imax = a; if imax < b then imax = b`,
    /// `imin = a; if b < imin then imin = b`: the result is one of the operands, copied with its tag).
    fn t1i_minmax(&mut self, s: &Site, max: bool) {
        let (ints, p1, p2) = (self.p.label(), self.p.label(), self.p.label());
        self.ld(2, W::B1, fr(s.a + 1, 0));
        self.ld(3, W::B1, fr(s.a + 2, 0));
        self.ld(4, W::B8, fr(s.a + 1, 8));
        self.ld(6, W::B8, fr(s.a + 2, 8));
        let cc = if s.mu & M_MM_LE != 0 { Cc::Le } else { Cc::Lt };
        if self.env().tset & 0x40 != 0 {
            // T6 (`t6` bit 1): one integer and one float compare as numbers (`LTintfloat`: exact when the integer fits a float, which the guard ensures; NaN
            // never wins, as in the interpreter's `lua_compare`); the result is the winning operand itself, with its own tag
            let (same, a_int) = (self.p.label(), self.p.label());
            self.br(Cc::Eq, 2, Src::V(3), same);
            self.br(Cc::Eq, 2, Src::Imm(i32::from(LUA_VNUMINT)), a_int);
            self.br(Cc::Ne, 2, Src::Imm(i32::from(LUA_VNUMFLT)), s.slow);
            self.br(Cc::Ne, 3, Src::Imm(i32::from(LUA_VNUMINT)), s.slow);
            // a = float (V4), b = integer (V6) -> V5 = float bits of b
            self.t1i_mm_int_to_float(s, 6);
            let (x, y) = if max { (4, 5) } else { (5, 4) };
            self.op(Op::FBr {
                cc,
                a: x,
                b: y,
                to: p2,
            });
            self.op(Op::Jmp(p1));
            self.op(Op::Bind(a_int));
            self.br(Cc::Ne, 3, Src::Imm(i32::from(LUA_VNUMFLT)), s.slow);
            // a = integer (V4) -> V5 = float bits of a, b = float (V6)
            self.t1i_mm_int_to_float(s, 4);
            let (x, y) = if max { (5, 6) } else { (6, 5) };
            self.op(Op::FBr {
                cc,
                a: x,
                b: y,
                to: p2,
            });
            self.op(Op::Jmp(p1));
            self.op(Op::Bind(same));
        } else {
            self.br(Cc::Ne, 2, Src::V(3), s.slow);
        }
        self.br(Cc::Eq, 2, Src::Imm(i32::from(LUA_VNUMINT)), ints);
        self.br(Cc::Ne, 2, Src::Imm(i32::from(LUA_VNUMFLT)), s.slow);
        let (x, y) = if max { (4, 6) } else { (6, 4) };
        self.op(Op::FBr {
            cc,
            a: x,
            b: y,
            to: p2,
        });
        self.op(Op::Jmp(p1));
        self.op(Op::Bind(ints));
        self.br(Cc::Lt, x, Src::V(y), p2);
        self.op(Op::Bind(p1));
        self.t1i_store(s, Src::V(2), 4, true);
        self.op(Op::Bind(p2));
        self.t1i_store(s, Src::V(3), 6, true);
    }

    /// T6: `V5` = the float bits of the integer in `V{v}` when it is exactly representable (`|i| <= 2^53`); a larger one takes the generic path
    /// (`LTintfloat` compares those through the float's integer part). Clobbers `X2`.
    fn t1i_mm_int_to_float(&mut self, s: &Site, v: V) {
        const X2: X = 2;
        #[cfg(feature = "trace")]
        let (m_big, m_conv) = crate::tr::t6_minmax_mut();
        #[cfg(not(feature = "trace"))]
        let (m_big, m_conv) = (false, false);
        if !m_big {
            self.op(Op::Mov(5, 1u64 << 53));
            self.br(Cc::Gt, v, Src::V(5), s.slow);
            self.op(Op::Mov(5, (-(1i64 << 53)) as u64));
            self.br(Cc::Lt, v, Src::V(5), s.slow);
        }
        if m_conv {
            self.op(Op::GtoF(X2, v));
        } else {
            self.op(Op::I2Fx(X2, v));
        }
        self.op(Op::FtoG(5, X2));
    }

    /// `math.sqrt(x)` of a number.
    pub(crate) fn t1i_sqrt(&mut self, s: &Site) {
        let (int, go) = (self.p.label(), self.p.label());
        const X2: X = 2;
        self.ld(2, W::B1, fr(s.a + 1, 0));
        self.ld(3, W::B8, fr(s.a + 1, 8));
        self.br(Cc::Eq, 2, Src::Imm(i32::from(LUA_VNUMINT)), int);
        self.br(Cc::Ne, 2, Src::Imm(i32::from(LUA_VNUMFLT)), s.slow);
        self.op(Op::GtoF(X2, 3));
        self.op(Op::Jmp(go));
        self.op(Op::Bind(int));
        if s.mu & M_SQRT_INT != 0 {
            self.op(Op::GtoF(X2, 3));
        } else {
            self.op(Op::I2Fx(X2, 3));
        }
        self.op(Op::Bind(go));
        self.op(Op::FSqrt(X2, X2));
        self.op(Op::FtoG(4, X2));
        self.t1i_store(s, Src::Imm(i32::from(LUA_VNUMFLT)), 4, true);
    }

    /// `string.byte(s)` / `string.byte(s, i)` of a short string with `1 <= i <= #s`: one result.
    pub(crate) fn t1i_byte(&mut self, s: &Site) {
        self.ld(2, W::B1, fr(s.a + 1, 0));
        self.br(Cc::Ne, 2, Src::Imm(i32::from(ctb(LUA_VSHRSTR))), s.slow);
        self.ld(1, W::B8, fr(s.a + 1, 8));
        self.ld(3, W::B1, m_reg(1, lstr::SHRLEN as i32));
        if s.b == 3 {
            self.ld(2, W::B1, fr(s.a + 2, 0));
            self.br(Cc::Ne, 2, Src::Imm(i32::from(LUA_VNUMINT)), s.slow);
            self.ld(2, W::B8, fr(s.a + 2, 8));
        } else {
            self.op(Op::Mov(2, 1));
        }
        if s.mu & M_BYTE_LO == 0 {
            self.br(Cc::Lt, 2, Src::Imm(1), s.slow);
        }
        self.br(Cc::Gt, 2, Src::V(3), s.slow);
        self.op(Op::Add(1, Src::V(2)));
        self.ld(4, W::B1, m_reg(1, lstr::CONTENTS as i32 - 1));
        self.t1i_store_int(s, 4);
    }

    /// `string.len(s)` of a string.
    pub(crate) fn t1i_len(&mut self, s: &Site) {
        let lng = self.p.label();
        self.ld(2, W::B1, fr(s.a + 1, 0));
        self.ld(1, W::B8, fr(s.a + 1, 8));
        self.br(Cc::Ne, 2, Src::Imm(i32::from(ctb(LUA_VSHRSTR))), lng);
        self.ld(3, W::B1, m_reg(1, lstr::SHRLEN as i32));
        self.t1i_store_int(s, 3);
        self.op(Op::Bind(lng));
        self.br(Cc::Ne, 2, Src::Imm(i32::from(ctb(LUA_VLNGSTR))), s.slow);
        self.ld(3, W::B8, m_reg(1, lstr::LNGLEN as i32));
        self.t1i_store_int(s, 3);
    }

    /// `select('#', ...)`: the number of arguments minus one (`B == 0`: from `top`).
    pub(crate) fn t1i_select(&mut self, s: &Site) {
        let dyn_top = s.b == 0;
        if dyn_top {
            // V5 = top (slot index); V6 = top - func; V3 = nargs - 1 = top - func - (A + 3), must be >= 0 (an argument exists)
            self.ld(2, W::B8, ciw(ci::FUNC));
            self.op(Op::MovR(6, 5));
            self.op(Op::Sub(6, Src::V(2)));
            self.op(Op::MovR(3, 6));
            self.op(Op::Sub(3, Src::Imm((s.a + 3) as i32)));
            self.br(Cc::Lt, 3, Src::Imm(0), s.slow);
            // the generic path wants `LUA_MINSTACK` free slots above `top`
            self.ld(4, W::B8, thw(thr::STACK_SIZE));
            self.op(Op::Sub(4, Src::V(5)));
            self.br(
                Cc::Le,
                4,
                Src::Imm(rn_core::state::LUA_MINSTACK as i32),
                s.slow,
            );
        } else {
            self.op(Op::Mov(3, u64::from(s.b - 2)));
        }
        self.ld(2, W::B1, fr(s.a + 1, 0));
        self.br(Cc::Ne, 2, Src::Imm(i32::from(ctb(LUA_VSHRSTR))), s.slow);
        self.ld(1, W::B8, fr(s.a + 1, 8));
        self.ld(2, W::B1, m_reg(1, lstr::SHRLEN as i32));
        self.br(Cc::Lt, 2, Src::Imm(1), s.slow);
        self.ld(2, W::B1, m_reg(1, lstr::CONTENTS as i32));
        self.br(Cc::Ne, 2, Src::Imm(i32::from(b'#')), s.slow);
        if s.mu & M_SELECT_N != 0 {
            self.op(Op::Add(3, Src::Imm(1)));
        }
        if dyn_top {
            // the dead copy goes to the slot `top` (the native pushed there): frame base + 16 * (top - func - 1)
            self.op(Op::ShlI(6, 4));
            self.op(Op::Lea(4, fr(0, -16)));
            self.op(Op::Add(4, Src::V(6)));
            self.st_imm(W::B8, m_reg(4, 0), i32::from(LUA_VNUMINT));
            self.st(W::B8, m_reg(4, 8), 3);
            self.t1i_store(s, Src::Imm(i32::from(LUA_VNUMINT)), 3, false);
        } else {
            self.t1i_store_int(s, 3);
        }
    }

    /// `rawlen(v)` of a string, or (5.5) of a table whose length hint is a border (`t[h] ~= nil`, `t[h + 1] == nil`, `h < asize`): the
    /// library's `luaH_getn` then returns `h` and leaves the hint as it is.
    /// Section 118 (`coent` bit 6): `coroutine.yield(...)`: `jit_t1_yield` pushes the yield's frame and leaves with the status `Yield` (the
    /// shared error exit); a refusal (`H_EXIT`, nothing changed) takes the generic call. A `TAILCALL` / a multiple-result `CALL` (`C` = 0)
    /// is not given the row ([`site_hints`], `t1i_rows`).
    pub(crate) fn t1i_yield(&mut self, s: &Site) {
        // section 121D (`coent` bit 9): the helper answers `H_YIELD` and compiled code leaves through the yield exit (no recorded status)
        let yexit = rn_core::coro::coent() & 512 != 0;
        let err = if yexit {
            self.l_exit(3)
        } else {
            self.l_exit(1)
        };
        let env = self.env();
        // Direct inline yield fast path: sets up the CIST_FASTY yield frame and exits with YIELD_EXIT_CODE
        // without calling Rust `jit_t1_yield_x`. Falls back to `jit_t1_yield_x` on any non-trivial condition.
        if yexit
            && s.b >= 1
            && env.co_thunk_off != 0
            && !jit_hooks::stress_stackmove()
            && !rn_core::coro::mut_cofuse_any()
        {
            let slow_y = self.p.label();
            self.ld(0, W::B1, thw(thr::HOOKMASK));
            self.br(Cc::Ne, 0, Src::Imm(0), slow_y);
            self.ld(0, W::B4, thw(thr::NCALLS));
            self.op(Op::And(0, Src::Imm(0xffff_0000u32 as i32)));
            self.br(Cc::Ne, 0, Src::Imm(0), slow_y);
            self.ld(2, W::B8, ciw(ci::NEXT));
            self.br(Cc::Eq, 2, Src::Imm(0), slow_y);
            self.ld(0, W::B8, thw(thr::STACK_SIZE));
            self.op(Op::Sub(0, Src::V(5)));
            self.br(
                Cc::Le,
                0,
                Src::Imm(rn_core::state::LUA_MINSTACK as i32),
                slow_y,
            );
            // Commit `yci` (`V2 = ci.next`): exact mirror of `jit_helpers::t1_yield::<true>`.
            self.ld(3, W::B8, ciw(ci::FUNC));
            self.op(Op::Add(3, Src::Imm((s.a + 1) as i32)));
            self.st(W::B8, m_reg(2, ci::FUNC as i32), 3);
            let cs = s.c | ci::CIST_C | ci::CIST_NFAST | ci::CIST_FASTY;
            self.st_imm(W::B4, m_reg(2, ci::CALLSTATUS as i32), cs as i32);
            self.op(Op::MovR(4, 5));
            self.op(Op::Add(4, Src::Imm(rn_core::state::LUA_MINSTACK as i32)));
            self.st(W::B8, m_reg(2, ci::TOP as i32), 4);
            self.st_imm(W::B8, m_reg(2, ci::K as i32), 0);
            self.st_imm(W::B4, m_reg(2, ci::U2 as i32), (s.b - 1) as i32);
            self.st(W::B8, thw(thr::CI), 2);
            self.st_imm(W::B1, thw(thr::STATUS), 1); // Status::Yield
            self.op(Op::Jmp(err));
            self.op(Op::Bind(slow_y));
        }
        let code = if yexit {
            rn_core::jit_helpers::H_YIELD
        } else {
            rn_core::jit_helpers::H_ERR
        };
        let f = if yexit {
            rn_core::jit_helpers::jit_t1_yield_x as *const () as usize as u64
        } else {
            rn_core::jit_helpers::jit_t1_yield as *const () as usize as u64
        };
        self.op(Op::CallH {
            f,
            a: s.a | (s.b << 8) | (s.c << 16),
            b: 0,
        });
        self.br(Cc::Eq, 0, Src::Imm(code as i32), err);
        self.op(Op::Jmp(s.slow));
    }

    /// Section 118 (`coent` bit 7): `coroutine.resume(co, ...)`: direct inline JIT-to-JIT switch (`Op::CallCo`)
    /// when `co` is suspended in a `CIST_FASTY` loop frame with a resolved `Proto::co_target`, falling back to
    /// `jit_t1_resume` before commit (or `jit_t1_resume_finish` if `co` exits without a plain unhooked yield).
    pub(crate) fn t1i_resume(&mut self, s: &Site) {
        let err = self.l_exit(1);
        let done = self.p.label();
        let env = self.env();
        let direct = env.co_thunk_off != 0
            && (s.b == 2 || s.b == 3)
            && (1..=3).contains(&s.c)
            && rn_core::coro::coent() & (256 | 512) == (256 | 512)
            && !jit_hooks::stress_stackmove()
            && !rn_core::coro::mut_cofuse_any();
        if direct {
            let call_helper = self.p.label();
            let co_slow_fin = self.p.label();
            let no_arg_copy = self.p.label();
            let skip_tb = self.p.label();
            // 1. Check `frame[a + 1]` is a coroutine (`LUA_VTHREAD`) -> V1 = co (*mut Thread).
            self.ld(0, W::B1, fr(s.a + 1, 0));
            self.br(
                Cc::Ne,
                0,
                Src::Imm(i32::from(ctb(LUA_VTHREAD))),
                call_helper,
            );
            self.ld(1, W::B8, fr(s.a + 1, 8));
            // 2. Check `co.hookmask == 0` and `co.status == Status::Yield (1)`.
            self.ld(0, W::B1, m_reg(1, thr::HOOKMASK as i32));
            self.br(Cc::Ne, 0, Src::Imm(0), call_helper);
            self.ld(0, W::B1, m_reg(1, thr::STATUS as i32));
            self.br(Cc::Ne, 0, Src::Imm(1), call_helper);
            // 3. Check `yci = co.ci` has `CIST_FASTY` and `fw = callstatus & NRESULTS_MASK` in {1, 2}.
            self.ld(3, W::B8, m_reg(1, thr::CI as i32));
            self.ld(0, W::B4, m_reg(3, ci::CALLSTATUS as i32));
            self.op(Op::MovR(2, 0));
            self.op(Op::And(2, Src::Imm(ci::CIST_FASTY as i32)));
            self.br(Cc::Eq, 2, Src::Imm(0), call_helper);
            self.op(Op::And(0, Src::Imm(ci::NRESULTS_MASK as i32)));
            self.br(Cc::Eq, 0, Src::Imm(0), call_helper);
            self.br(Cc::Gt, 0, Src::Imm(2), call_helper);
            // 4. Resolve `prev = yci.previous` (`V0`) and check `Proto::co_loop == prev.savedpc` && `Proto::co_target != 0` (`V2`).
            self.ld(0, W::B8, m_reg(3, ci::PREVIOUS as i32));
            self.ld(4, W::B8, m_reg(1, env.stack_off));
            self.ld(2, W::B8, m_reg(0, ci::FUNC as i32));
            self.op(Op::Shl(2, 4));
            self.op(Op::Add(2, Src::V(4)));
            self.ld(6, W::B8, m_reg(2, 8));
            self.ld(6, W::B8, m_reg(6, lclosure::PROTO as i32));
            self.ld(2, W::B8, m_reg(6, proto::CO_LOOP as i32));
            self.ld(4, W::B8, m_reg(0, ci::SAVEDPC as i32));
            self.br(Cc::Ne, 2, Src::V(4), call_helper);
            self.ld(2, W::B8, m_reg(6, proto::CO_TARGET as i32));
            self.br(Cc::Eq, 2, Src::Imm(0), call_helper);
            // 5. Check `JitData.enabled != 0` and `JitData.co_thunk != 0`.
            self.ld(
                4,
                W::B1,
                M {
                    base: Base::Cnt,
                    off: env.co_enabled_off,
                },
            );
            self.br(Cc::Eq, 4, Src::Imm(0), call_helper);
            self.ld(
                4,
                W::B8,
                M {
                    base: Base::Cnt,
                    off: env.co_thunk_off,
                },
            );
            self.br(Cc::Eq, 4, Src::Imm(0), call_helper);
            // 6. Check resumer preconditions: `caller.next != 0`, `nc < LUAI_MAXCCALLS`, stack room, `!INTERRUPT`, `!REC_ARMED`.
            self.ld(6, W::B8, ciw(ci::NEXT));
            self.br(Cc::Eq, 6, Src::Imm(0), call_helper);
            self.ld(4, W::B4, thw(thr::NCALLS));
            self.op(Op::And(4, Src::Imm(0xffff)));
            self.br(
                Cc::Ge,
                4,
                Src::Imm(rn_core::state::LUAI_MAXCCALLS as i32),
                call_helper,
            );
            self.ld(4, W::B8, thw(thr::STACK_SIZE));
            self.op(Op::Sub(4, Src::V(5)));
            self.br(
                Cc::Le,
                4,
                Src::Imm(rn_core::state::LUA_MINSTACK as i32),
                call_helper,
            );
            self.op(Op::Mov(4, jit_hooks::interrupt_flag_addr() as u64));
            self.ld(4, W::B1, m_reg(4, 0));
            self.br(Cc::Ne, 4, Src::Imm(0), call_helper);
            let rec_addr = jit_hooks::rec_armed_addr();
            if rec_addr != 0 {
                self.op(Op::Mov(4, rec_addr as u64));
                self.ld(4, W::B8, m_reg(4, 0));
                self.br(Cc::Ne, 4, Src::Imm(0), call_helper);
            }
            // ---- Committed: V0 = prev, V1 = co, V2 = target, V3 = yci, V5 = stop, V6 = caller.next ----
            // 7. Populate resumer's fake C frame `V6` and update `resumer.ci` / `resumer.top`.
            self.ld(4, W::B8, ciw(ci::FUNC));
            self.op(Op::Add(4, Src::Imm((s.a + 1) as i32)));
            self.st(W::B8, m_reg(6, ci::FUNC as i32), 4);
            let rcs = s.c | ci::CIST_C | ci::CIST_NFAST;
            self.st_imm(W::B4, m_reg(6, ci::CALLSTATUS as i32), rcs as i32);
            self.op(Op::Add(5, Src::Imm(rn_core::state::LUA_MINSTACK as i32)));
            self.st(W::B8, m_reg(6, ci::TOP as i32), 5);
            self.st_imm(W::B8, m_reg(6, ci::K as i32), 0);
            self.st(W::B8, thw(thr::CI), 6);
            self.op(Op::Add(4, Src::Imm(2))); // a0 = func + 2
            self.st(W::B8, thw(thr::TOP), 4);
            // 8. Pass arg to `co` when `fw == 2`, and set `co.top`.
            self.ld(5, W::B8, m_reg(3, ci::FUNC as i32)); // yf
            self.ld(4, W::B4, m_reg(3, ci::CALLSTATUS as i32));
            self.op(Op::And(4, Src::Imm(ci::NRESULTS_MASK as i32)));
            self.br(Cc::Ne, 4, Src::Imm(2), no_arg_copy);
            self.ld(6, W::B8, m_reg(1, env.stack_off));
            self.op(Op::MovR(4, 5));
            self.op(Op::Shl(4, 4));
            self.op(Op::Add(6, Src::V(4)));
            if s.b == 2 {
                self.st_imm(W::B8, m_reg(6, 0), 0);
                self.st_imm(W::B8, m_reg(6, 8), 0);
            } else {
                self.ld(4, W::B8, fr(s.a + 2, 0));
                self.st(W::B8, m_reg(6, 0), 4);
                self.ld(4, W::B8, fr(s.a + 2, 8));
                self.st(W::B8, m_reg(6, 8), 4);
            }
            self.op(Op::Add(5, Src::Imm(1)));
            self.op(Op::Bind(no_arg_copy));
            self.st(W::B8, m_reg(1, thr::TOP as i32), 5);
            // 9. Update `co` state (`ci = prev`, `ncalls = nc + 1`, `prot_depth += 1`, `status = Ok`).
            self.st(W::B8, m_reg(1, thr::CI as i32), 0);
            self.ld(4, W::B4, thw(thr::NCALLS));
            self.op(Op::And(4, Src::Imm(0xffff)));
            self.op(Op::Add(4, Src::Imm(1)));
            self.st(W::B4, m_reg(1, thr::NCALLS as i32), 4);
            self.ld(4, W::B4, m_reg(1, thr::PROT_DEPTH as i32));
            self.op(Op::Add(4, Src::Imm(1)));
            self.st(W::B4, m_reg(1, thr::PROT_DEPTH as i32), 4);
            self.st_imm(W::B1, m_reg(1, thr::STATUS as i32), 0);
            // 10. Compute `V3 = co_base = co.stack + (prev.func + 1) * 16`, `V4 = thunk`, and switch via `Op::CallCo`!
            self.ld(3, W::B8, m_reg(0, ci::FUNC as i32));
            self.op(Op::Add(3, Src::Imm(1)));
            self.op(Op::Shl(3, 4));
            self.ld(5, W::B8, m_reg(1, env.stack_off));
            self.op(Op::Add(3, Src::V(5)));
            self.ld(
                4,
                W::B8,
                M {
                    base: Base::Cnt,
                    off: env.co_thunk_off,
                },
            );
            self.op(Op::CallCo);
            // 11. Reload resumer frame (in case GC inside `co` shrank/moved resumer's stack).
            self.op(Op::ReloadFrame {
                stack_off: env.stack_off,
            });
            // 12. Check plain unhooked yield return (`V0 == YIELD_EXIT_CODE && resumer.hookmask == 0`).
            self.br(
                Cc::Ne,
                0,
                Src::Imm(jit_hooks::YIELD_EXIT_CODE as i32),
                co_slow_fin,
            );
            self.ld(4, W::B1, thw(thr::HOOKMASK));
            self.br(Cc::Ne, 4, Src::Imm(0), co_slow_fin);
            // 13. Fast yield completion: exact mirror of `coro.rs:1116-1132` (`co_place` + thread pointers).
            self.ld(1, W::B8, fr(s.a + 1, 8)); // V1 = co
            self.ld(4, W::B4, m_reg(1, thr::PROT_DEPTH as i32));
            self.op(Op::Sub(4, Src::Imm(1)));
            self.st(W::B4, m_reg(1, thr::PROT_DEPTH as i32), 4);
            self.ld(6, W::B4, thw(thr::NCALLS));
            self.op(Op::And(6, Src::Imm(0xffff)));
            self.op(Op::Add(6, Src::Imm(1)));
            self.st(W::B4, m_reg(1, thr::NCALLS as i32), 6);
            self.br(Cc::Ne, 4, Src::Imm(0), skip_tb);
            self.st_imm(W::B1, m_reg(1, thr::THROW_BASE as i32), 0);
            self.op(Op::Bind(skip_tb));
            self.ld(2, W::B8, m_reg(1, thr::CI as i32)); // yci
            self.ld(3, W::B4, m_reg(2, ci::U2 as i32)); // n = yielded count
            self.ld(4, W::B8, m_reg(1, thr::TOP as i32));
            self.op(Op::Sub(4, Src::V(3))); // first = co.top - n
            self.st(W::B8, m_reg(1, thr::TOP as i32), 4);
            if s.c >= 2 {
                self.st_imm(W::B1, fr(s.a, 0), i32::from(LUA_VTRUE));
            }
            if s.c == 3 {
                let yld_nil = self.p.label();
                let yld_done = self.p.label();
                self.br(Cc::Eq, 3, Src::Imm(0), yld_nil);
                self.ld(6, W::B8, m_reg(1, env.stack_off));
                self.op(Op::Shl(4, 4));
                self.op(Op::Add(6, Src::V(4)));
                self.ld(2, W::B8, m_reg(6, 0));
                self.st(W::B8, fr(s.a + 1, 0), 2);
                self.ld(2, W::B8, m_reg(6, 8));
                self.st(W::B8, fr(s.a + 1, 8), 2);
                self.op(Op::Jmp(yld_done));
                self.op(Op::Bind(yld_nil));
                self.st_imm(W::B8, fr(s.a + 1, 0), 0);
                self.st_imm(W::B8, fr(s.a + 1, 8), 0);
                self.op(Op::Bind(yld_done));
            }
            self.ld(6, W::B8, ciw(ci::FUNC));
            self.op(Op::Add(6, Src::Imm((s.a + s.c) as i32)));
            self.st(W::B8, thw(thr::TOP), 6);
            self.op(Op::Lea(6, ciw(0)));
            self.st(W::B8, thw(thr::CI), 6);
            self.op(Op::Jmp(s.next));

            // Cold completion when `co` returned, errored, ran out of budget, changed frame, or resumer became hooked.
            let w_pack = s.a | (s.b << 8) | (s.c << 16);
            let fin_fn = rn_core::jit_helpers::jit_t1_resume_finish as *const () as usize as u64;
            self.in_cold(|cx| {
                cx.op(Op::Bind(co_slow_fin));
                let l_err = cx.p.label();
                let l_ret = cx.p.label();
                let l_fc = cx.p.label();
                let l_yld = cx.p.label();
                cx.br(Cc::Eq, 0, Src::Imm(jit_hooks::JitExit::Error as i32), l_err);
                cx.br(
                    Cc::Eq,
                    0,
                    Src::Imm(jit_hooks::JitExit::Returned as i32),
                    l_ret,
                );
                cx.br(
                    Cc::Eq,
                    0,
                    Src::Imm(jit_hooks::JitExit::FrameChanged as i32),
                    l_fc,
                );
                cx.br(
                    Cc::Eq,
                    0,
                    Src::Imm(jit_hooks::YIELD_EXIT_CODE as i32),
                    l_yld,
                );
                for (lbl, code) in [
                    (None, jit_hooks::JitExit::Continue as u32),
                    (Some(l_err), jit_hooks::JitExit::Error as u32),
                    (Some(l_ret), jit_hooks::JitExit::Returned as u32),
                    (Some(l_fc), jit_hooks::JitExit::FrameChanged as u32),
                    (Some(l_yld), jit_hooks::YIELD_EXIT_CODE),
                ] {
                    if let Some(l) = lbl {
                        cx.op(Op::Bind(l));
                    }
                    cx.op(Op::CallH {
                        f: fin_fn,
                        a: w_pack,
                        b: code,
                    });
                    cx.br(
                        Cc::Eq,
                        0,
                        Src::Imm(rn_core::jit_helpers::H_DONE as i32),
                        done,
                    );
                    cx.op(Op::Jmp(err));
                }
            });
            self.op(Op::Bind(call_helper));
        }
        self.op(Op::CallH {
            f: rn_core::jit_helpers::jit_t1_resume as *const () as usize as u64,
            a: s.a | (s.b << 8) | (s.c << 16),
            b: 0,
        });
        self.br(
            Cc::Eq,
            0,
            Src::Imm(rn_core::jit_helpers::H_DONE as i32),
            done,
        );
        self.br(Cc::Eq, 0, Src::Imm(rn_core::jit_helpers::H_ERR as i32), err);
        self.op(Op::Jmp(s.slow));
        self.op(Op::Bind(done));
        self.op(Op::ReloadFrame {
            stack_off: env.stack_off,
        });
        let xh = self.exit_trap(s.pc + 1);
        self.ld(0, W::B1, thw(thr::HOOKMASK));
        self.br(Cc::Ne, 0, Src::Imm(0), xh);
        self.op(Op::Jmp(s.next));
    }

    pub(crate) fn t1i_rawlen(&mut self, s: &Site) {
        let (shr, lng, tbl) = (self.p.label(), self.p.label(), self.p.label());
        self.ld(2, W::B1, fr(s.a + 1, 0));
        self.ld(1, W::B8, fr(s.a + 1, 8));
        self.br(Cc::Eq, 2, Src::Imm(i32::from(ctb(LUA_VSHRSTR))), shr);
        self.br(Cc::Eq, 2, Src::Imm(i32::from(ctb(LUA_VLNGSTR))), lng);
        if !rn_core::jit_layout::LUA54 {
            self.br(Cc::Eq, 2, Src::Imm(i32::from(ctb(LUA_VTABLE))), tbl);
        }
        self.op(Op::Jmp(s.slow));
        self.op(Op::Bind(shr));
        self.ld(3, W::B1, m_reg(1, lstr::SHRLEN as i32));
        self.t1i_store_int(s, 3);
        self.op(Op::Bind(lng));
        self.ld(3, W::B8, m_reg(1, lstr::LNGLEN as i32));
        self.t1i_store_int(s, 3);
        self.op(Op::Bind(tbl));
        if rn_core::jit_layout::LUA54 {
            self.op(Op::Jmp(s.slow));
            return;
        }
        self.ld(2, W::B4, m_reg(1, table::ASIZE as i32));
        self.br(Cc::Eq, 2, Src::Imm(0), s.slow);
        self.ld(3, W::B8, m_reg(1, table::ARRAY as i32));
        self.ld(4, W::B4, m_reg(3, table::LENHINT as i32));
        self.br(Cc::Eq, 4, Src::Imm(0), s.slow);
        let full = self.p.label();
        self.br(Cc::Eq, 4, Src::V(2), full);
        self.br(Cc::Uge, 4, Src::V(2), s.slow);
        let tag = |off: i32| Mi {
            base: 3,
            idx: 4,
            scale: 1,
            off,
        };
        self.op(Op::LdI {
            dst: 6,
            w: W::B1,
            m: tag(table::ARRAY_TAG_BASE as i32 - 1),
        });
        self.op(Op::And(6, Src::Imm(0x0f)));
        self.br(Cc::Eq, 6, Src::Imm(0), s.slow);
        if s.mu & M_RAWLEN_NEXT == 0 {
            self.op(Op::LdI {
                dst: 6,
                w: W::B1,
                m: tag(table::ARRAY_TAG_BASE as i32),
            });
            self.op(Op::And(6, Src::Imm(0x0f)));
            self.br(Cc::Ne, 6, Src::Imm(0), s.slow);
        }
        self.t1i_store_int(s, 4);
        // the hint is the array size: the last element is present and the hash part is the dummy node (no `asize + 1` key): the length
        // is `asize` and the hint stays
        self.op(Op::Bind(full));
        self.op(Op::LdI {
            dst: 6,
            w: W::B1,
            m: tag(table::ARRAY_TAG_BASE as i32 - 1),
        });
        self.op(Op::And(6, Src::Imm(0x0f)));
        self.br(Cc::Eq, 6, Src::Imm(0), s.slow);
        self.ld(6, W::B1, m_reg(1, table::FLAGS as i32));
        self.op(Op::And(6, Src::Imm(i32::from(table::BITDUMMY))));
        self.br(Cc::Eq, 6, Src::Imm(0), s.slow);
        self.t1i_store_int(s, 4);
    }

    /// H2a: `setmetatable(t, mt)` of a table `t` without a metatable and a table `mt` whose cached "no `__gc`" bit is set, on a table the
    /// collector's barrier ignores (not black): store the pointer; the result is `t`. The same guards as the trace compiler's inline
    /// form (`Asm::setmt_fast`): a protected old metatable (`__metatable` field), `__gc`, a black table, a nil or non-table second
    /// argument, a missing argument (`B` = 3 is two arguments), every error: the generic call, with nothing changed.
    pub(crate) fn t1i_setmt(&mut self, s: &Site) {
        // a metamethod frame (`CIST_MMRET`: a tier-1 arithmetic / comparison / index frame) keeps the generic call: the instruction counts of
        // `bd_mm_depth` (recursion through metamethods to the C-stack limit) are not those of the interpreter with the inline store there
        self.ld(6, W::B4, ciw(ci::CALLSTATUS));
        self.op(Op::And(6, Src::Imm(ci::CIST_MMRET as i32)));
        self.br(Cc::Ne, 6, Src::Imm(0), s.slow);
        self.ld(2, W::B1, fr(s.a + 1, 0));
        self.br(Cc::Ne, 2, Src::Imm(i32::from(ctb(LUA_VTABLE))), s.slow);
        if s.mu & M_SETMT_ARG == 0 {
            self.ld(3, W::B1, fr(s.a + 2, 0));
            self.br(Cc::Ne, 3, Src::Imm(i32::from(ctb(LUA_VTABLE))), s.slow);
        }
        self.ld(1, W::B8, fr(s.a + 1, 8)); // t
        self.ld(4, W::B8, fr(s.a + 2, 8)); // mt
        if s.mu & M_SETMT_GC == 0 {
            // `fast_tm(mt, Gc)` is `None` without a lookup only when the "absent" bit is cached
            self.ld(6, W::B1, m_reg(4, table::FLAGS as i32));
            self.op(Op::And(6, Src::Imm(1 << rn_core::meta::Tm::Gc as u8)));
            self.br(Cc::Eq, 6, Src::Imm(0), s.slow);
        }
        if s.mu & M_SETMT_BLACK == 0 {
            self.ld(6, W::B1, m_reg(1, table::MARKED as i32));
            self.op(Op::And(6, Src::Imm(i32::from(rn_core::gc::BLACKBIT))));
            self.br(Cc::Ne, 6, Src::Imm(0), s.slow);
        }
        if s.mu & M_SETMT_OLD == 0 {
            self.ld(6, W::B8, m_reg(1, table::METATABLE as i32));
            self.br(Cc::Ne, 6, Src::Imm(0), s.slow);
        }
        self.st(W::B8, m_reg(1, table::METATABLE as i32), 4);
        // (the native pushes its result at `top`, the slot after its arguments)
        self.t1i_store_d(s, Src::Imm(i32::from(ctb(LUA_VTABLE))), 1, Some(s.a + s.b));
    }
}
