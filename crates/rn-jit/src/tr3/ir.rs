//! 138P: the IR of the v3 core, LuaJIT's `lj_ir.h` layout.
//!
//! One array of 8-byte [`Ins`] indexed by the ref itself: constants at refs below [`BIAS`] (growing down from it), instructions
//! at refs from [`REF_FIRST`] up. An operand is a 16-bit ref; a literal operand (a slot number, a field id, flags) is any value
//! below [`BIAS`] that is not a constant's ref by the opcode's operand mode (as in LuaJIT, literals are only compared with
//! `op12`, never followed). `prev` links the instructions of one opcode (the CSE chain); its head is `Ir::chain[op]`.
//! 64-bit constant payloads (numbers, pointers) live in `Ir::k64`, indexed by the constant's `op12`.

use super::{ix, ixm};

/// A biased reference: `< BIAS` constant, `>= REF_FIRST` instruction.
pub type IRef = u32;

/// A typed reference as the recorder holds it: `ref | type << 24 | flags`.
pub type TRef = u32;

pub const BIAS: u32 = 0x8000;
/// `BASE` (the frame base) is the first instruction.
pub const REF_BASE: u32 = BIAS;
pub const REF_FIRST: u32 = BIAS + 1;
pub const REF_NIL: u32 = BIAS - 1;
pub const REF_FALSE: u32 = BIAS - 2;
pub const REF_TRUE: u32 = BIAS - 3;
/// Instruction capacity per trace (the recorder aborts once a bytecode leaves fewer than [`EMIT_SLACK`] free).
pub const MAX_INS: u32 = 4096;
/// Constant capacity per trace.
pub const MAX_K: u32 = 4096;
/// The most instructions + constants one recorded bytecode may emit (the recorder's per-bytecode capacity check).
pub const EMIT_SLACK: u32 = 64;
/// Capacity of the 64-bit payload array.
pub const MAX_K64: u32 = MAX_K;

/// Result of a fold that removed a guard which is statically true.
pub const TREF_DROP: TRef = 0;
/// Result of a fold that found a guard statically false: the recording must abort.
pub const TREF_FAIL: TRef = 1;

/// `TRef` flags above the type byte's low bits (LuaJIT `TREF_FRAME` / `TREF_CONT`): the slot holds a frame link.
pub const TREF_FRAME: u32 = 0x0001_0000;
pub const TREF_CONT: u32 = 0x0002_0000;
pub const TREF_REFMASK: u32 = 0x0000_FFFF;

#[inline(always)]
pub const fn tref(r: IRef, t: u8) -> TRef {
    r | (t as u32) << 24
}
#[inline(always)]
pub const fn tref_ref(tr: TRef) -> IRef {
    tr & TREF_REFMASK
}
#[inline(always)]
pub const fn tref_t(tr: TRef) -> u8 {
    (tr >> 24) as u8 & T_MASK
}
#[inline(always)]
pub const fn is_k(r: IRef) -> bool {
    r < BIAS
}

/// One instruction: LuaJIT's `IRIns` (`op1`, `op2`, `t`, `o`, `prev`; 8 bytes).
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ins {
    pub op1: u16,
    pub op2: u16,
    pub t: u8,
    pub o: u8,
    pub prev: u16,
}

impl Ins {
    #[inline(always)]
    pub const fn op12(&self) -> u32 {
        self.op1 as u32 | (self.op2 as u32) << 16
    }
    #[inline(always)]
    pub const fn new(o: u8, t: u8, op1: u32, op2: u32) -> Ins {
        Ins {
            op1: op1 as u16,
            op2: op2 as u16,
            t,
            o,
            prev: 0,
        }
    }
}

// ---- types (the low 5 bits of `t`; `T_GUARD` marks a guard) ----
pub const T_NIL: u8 = 0;
pub const T_FALSE: u8 = 1;
pub const T_TRUE: u8 = 2;
pub const T_INT: u8 = 3;
pub const T_NUM: u8 = 4;
pub const T_STR: u8 = 5;
pub const T_TAB: u8 = 6;
pub const T_LFN: u8 = 7;
pub const T_CFN: u8 = 8;
pub const T_UDATA: u8 = 9;
pub const T_THREAD: u8 = 10;
pub const T_LUD: u8 = 11;
/// A raw pointer (node vector, slot address).
pub const T_P64: u8 = 12;
/// A 32-bit unsigned field value.
pub const T_U32: u8 = 13;
pub const T_MASK: u8 = 0x1F;
pub const T_GUARD: u8 = 0x80;
/// Marks an instruction that must not be removed or moved (stores, calls): LuaJIT's `IRM_S` / `irt_isphi` analogue for v3.
pub const T_MARK: u8 = 0x40;

#[inline(always)]
pub const fn t_isnum(t: u8) -> bool {
    t & T_MASK == T_NUM
}
#[inline(always)]
pub const fn t_isguard(t: u8) -> bool {
    t & T_GUARD != 0
}

// ---- opcodes (u8 constants: they index tables). Order as LuaJIT where it matters: the comparisons first (their low bit
// inverts the condition pairwise), loads and stores at a fixed distance (`DELTA_L2S`). ----
pub const LT: u8 = 0;
pub const GE: u8 = 1;
pub const LE: u8 = 2;
pub const GT: u8 = 3;
pub const ULT: u8 = 4;
pub const UGE: u8 = 5;
pub const EQ: u8 = 6;
pub const NE: u8 = 7;
// misc
pub const NOP: u8 = 8;
pub const BASE: u8 = 9;
pub const LOOP: u8 = 10;
pub const PHI: u8 = 11;
// constants
pub const KPRI: u8 = 12;
pub const KINT: u8 = 13;
pub const KNUM: u8 = 14;
pub const KGC: u8 = 15;
pub const KPTR: u8 = 16;
pub const KNULL: u8 = 17;
pub const KSLOT: u8 = 18;
// arithmetic (integer and float by the type)
pub const ADD: u8 = 19;
pub const SUB: u8 = 20;
pub const MUL: u8 = 21;
pub const DIV: u8 = 22;
pub const NEG: u8 = 23;
pub const ABS: u8 = 24;
pub const MIN: u8 = 25;
pub const MAX: u8 = 26;
pub const FSQRT: u8 = 27;
pub const CONV: u8 = 28;
// memory references
pub const HREFK: u8 = 29;
pub const HREF: u8 = 30;
pub const NEWREF: u8 = 31;
pub const AREF: u8 = 32;
pub const UREF: u8 = 33;
// loads
pub const HLOAD: u8 = 34;
pub const ALOAD: u8 = 35;
pub const ULOAD: u8 = 36;
pub const FLOAD: u8 = 37;
pub const SLOAD: u8 = 38;
// stores (load + DELTA_L2S)
pub const HSTORE: u8 = 39;
pub const ASTORE: u8 = 40;
pub const USTORE: u8 = 41;
pub const FSTORE: u8 = 42;
// allocations, barriers, calls
pub const TNEW: u8 = 43;
pub const TBAR: u8 = 44;
pub const CALLN: u8 = 45;
/// Shape guard of our tables (the node vector's key layout id): op1 the table, op2 the layout constant.
pub const HSHAPE: u8 = 46;
/// Our runtime's protocol guards (the old IR's ops of the same names): the interrupt poll, the tier-1 step budget of the
/// iteration (op1 = steps), the upvalue range guard (op1 = `UREF`, op2 = the root frame's byte size), the absence of a key in
/// one node of a chain (op1 = node vector, op2 = `KSLOT` key @ node), the prototype of a closure (op1 = closure, op2 = `KGC` proto).
pub const POLL: u8 = 47;
pub const BUDGET: u8 = 48;
pub const UVGE: u8 = 49;
pub const HMISS: u8 = 50;
pub const EQREF: u8 = 51;
/// 141C: a call argument list (LuaJIT `CARG`): op1 = the arguments before, op2 = this argument. `CALLN` op1 is the list (or the single
/// argument, or 0 for none), op2 the call id (`tr3::call`).
pub const CARG: u8 = 52;
/// 141C: integer bit operations (op1, op2 integers; shifts by Lua's rules: `BSHL` / `BSHR` with a constant count in 0..64).
pub const BAND: u8 = 53;
pub const BOR: u8 = 54;
pub const BXOR: u8 = 55;
pub const BSHL: u8 = 56;
pub const BSHR: u8 = 57;
/// 141C: a float that must be an exact integer (guard): the integer (`F2iExact` of the old IR).
pub const TOINT: u8 = 58;
/// 141C: integer `NOT` (`~x`).
pub const BNOT: u8 = 59;
/// 142C: `RETF kpc kbits`: the root frame of a side trace returns into its Lua caller for real (the old recorder's `TOp::Retf`, LuaJIT's
/// down-recursion): guards that the frame was called for `nresults` by a Lua `CALL` suspended at the code address `kpc` (a `KPTR`), then
/// `r13 = ci.previous`, `thread.ci = r13`, `rbx -= 16 * delta`, `r14 = ci.kcache`. `kbits` (a `KINT`): `nresults + 1 | delta << 8 | k << 16`
/// (`k`: the `RETURN` closes upvalues: no to-be-closed variable and no open upvalue at or above the frame base). Slots after it are relative to
/// the caller's base; never CSE'd, and the `SLOAD` chain starts again behind it.
pub const RETF: u8 = 60;
/// 142C: `TAILF cl kproto`: the root frame of a side trace is replaced by a tail call of the Lua closure `cl` (prototype `kproto`, a `KPTR`, a
/// dependency): the closure is stored into the frame's function slot, `ci.top = ci.func + 1 + maxstacksize`, `ci.savedpc` / `ci.kcache` /
/// `r14` from the prototype, `CIST_TAIL` set (the native half of `luaD_pretailcall`; the old recorder's `TOp::Tailf`). The moved arguments are
/// slots of the following snapshots. Not a guard; never CSE'd.
pub const TAILF: u8 = 61;
/// 143F: the dense float arrays of the old core (`rn_core::table::BITFARR`, docs/JIT_TRACE.md 116.4) in v3. `FARR t` (guard): table `t`
/// is a float array (every slot of its array part a float, or nil / empty with a NaN payload). CSE'd like a load of the table's flags
/// byte: an instruction that may clear the bit (`FCLR`, a call, a key insertion) ends it, so a loop that cannot clear it checks it once
/// in the pre-roll.
pub const FARR: u8 = 62;
/// 143F: `FCLR t`: ends the float-array invariant of table `t` (in front of an `ASTORE` of a value that is neither a float nor nil).
/// CSE'd with the same rule (an earlier clear of the same table with nothing in between that could grant the bit again: the old core's
/// `farrdup`).
pub const FCLR: u8 = 63;
/// 143F: `ALOADF aref` (guard, type `num`): an element of a float array (an `FARR` guard of its table precedes): the payload is read
/// without the tag byte (the 5.5 layout keeps the tags on other cache lines than the payloads), and only a NaN looks at the tag (a
/// float NaN is a value, a nil / empty slot exits). Operands as `ALOAD`.
pub const ALOADF: u8 = 64;
/// 143F: `ASREF aref nidx`: the address of an array store (not materialised): the slot of `aref` (`AREF array idx`) and the negated index
/// (`fold::aload_nidx`, as an `ALOAD`'s second operand), so that `ASTORE asref val` addresses the tag and the payload as `ALOAD` does.
pub const ASREF: u8 = 65;
pub const NOPS: usize = 66;

pub const DELTA_L2S: u8 = HSTORE - HLOAD;

pub const OPNAMES: [&str; NOPS] = [
    "LT", "GE", "LE", "GT", "ULT", "UGE", "EQ", "NE", "NOP", "BASE", "LOOP", "PHI", "KPRI", "KINT",
    "KNUM", "KGC", "KPTR", "KNULL", "KSLOT", "ADD", "SUB", "MUL", "DIV", "NEG", "ABS", "MIN",
    "MAX", "FSQRT", "CONV", "HREFK", "HREF", "NEWREF", "AREF", "UREF", "HLOAD", "ALOAD", "ULOAD",
    "FLOAD", "SLOAD", "HSTORE", "ASTORE", "USTORE", "FSTORE", "TNEW", "TBAR", "CALLN", "HSHAPE",
    "POLL", "BUDGET", "UVGE", "HMISS", "EQREF", "CARG", "BAND", "BOR", "BXOR", "BSHL", "BSHR",
    "TOINT", "BNOT", "RETF", "TAILF", "FARR", "FCLR", "ALOADF", "ASREF",
];

// ---- FLOAD field ids (op2 literal) ----
pub const FL_TAB_META: u32 = 0;
pub const FL_TAB_NODE: u32 = 1;
pub const FL_TAB_LSIZENODE: u32 = 2;
pub const FL_TAB_ARRAY: u32 = 3;
pub const FL_TAB_ASIZE: u32 = 4;
pub const FL_FUNC_PROTO: u32 = 5;
/// 141C: the length byte of a short string.
pub const FL_STR_SHRLEN: u32 = 6;
/// 141C: a table's flag byte (the cached absence bits of the fast metamethods).
pub const FL_TAB_FLAGS: u32 = 7;

// ---- SLOAD flags (op2 literal) ----
pub const SL_TYPECHECK: u32 = 1;
pub const SL_INHERIT: u32 = 2;
pub const SL_READONLY: u32 = 4;
pub const SL_PARENT: u32 = 8;
pub const SL_CONVERT: u32 = 16;

/// The IR of one trace and its arenas (allocated once, reused by every compile).
pub struct Ir {
    /// Indexed by ref; `2 * BIAS` entries.
    pub ins: Box<[Ins]>,
    /// 64-bit constant payloads, indexed by the constant's `op12`.
    pub k64: Box<[u64]>,
    /// Lowest constant ref in use.
    pub nk: u32,
    /// Next instruction ref.
    pub nins: u32,
    pub nk64: u32,
    /// Head of each opcode's chain (0 = empty).
    pub chain: [u16; NOPS],
    /// The fold input (LuaJIT `fins`).
    pub fins: Ins,
    /// Type bits of the instructions emitted since the last snapshot (`T_GUARD` set: a guard was emitted).
    pub guardemit: u8,
    /// 141L: while the loop pass copies the iteration, its `LOOP` ref (0 otherwise): folds that look through an operand do not look
    /// through a pre-roll instruction (it may be a loop-carried value: LuaJIT's `PHIBARRIER`).
    pub phibar: u32,
}

impl Default for Ir {
    fn default() -> Self {
        Self::new()
    }
}

impl Ir {
    pub fn new() -> Ir {
        let mut ir = Ir {
            ins: vec![Ins::default(); 2 * BIAS as usize].into_boxed_slice(),
            k64: vec![0u64; MAX_K64 as usize].into_boxed_slice(),
            nk: 0,
            nins: 0,
            nk64: 0,
            chain: [0; NOPS],
            fins: Ins::default(),
            guardemit: 0,
            phibar: 0,
        };
        ir.reset();
        ir
    }

    /// Starts a new trace: the fixed constants (`nil`, `false`, `true`) and `BASE`.
    #[inline]
    pub fn reset(&mut self) {
        self.chain = [0; NOPS];
        self.nk64 = 0;
        self.guardemit = 0;
        self.phibar = 0;
        for (i, t) in [(REF_NIL, T_NIL), (REF_FALSE, T_FALSE), (REF_TRUE, T_TRUE)] {
            *ixm!(self.ins, i) = Ins {
                op1: 0,
                op2: 0,
                t,
                o: KPRI,
                prev: 0,
            };
        }
        self.nk = REF_TRUE;
        *ixm!(self.ins, REF_BASE) = Ins {
            op1: 0,
            op2: 0,
            t: T_P64,
            o: BASE,
            prev: 0,
        };
        self.nins = REF_FIRST;
    }

    #[inline(always)]
    pub fn at(&self, r: IRef) -> Ins {
        ix!(self.ins, r)
    }
    #[inline(always)]
    pub fn at_mut(&mut self, r: IRef) -> &mut Ins {
        ixm!(self.ins, r)
    }

    /// Room for one more recorded bytecode (the recorder asks once per bytecode; the emitters do not check).
    #[inline(always)]
    pub fn has_room(&self) -> bool {
        self.nins + EMIT_SLACK < BIAS + MAX_INS
            && self.nk > BIAS - MAX_K + EMIT_SLACK
            && self.nk64 + EMIT_SLACK < MAX_K64
    }

    /// Appends `fins` unconditionally (LuaJIT `lj_ir_emit`): links the opcode's chain.
    #[inline(always)]
    pub fn emit_raw(&mut self) -> TRef {
        let r = self.nins;
        self.nins = r + 1;
        let o = self.fins.o;
        let mut ins = self.fins;
        ins.prev = ix!(self.chain, o);
        *ixm!(self.chain, o) = r as u16;
        *ixm!(self.ins, r) = ins;
        self.guardemit |= ins.t;
        tref(r, ins.t & T_MASK)
    }

    // ---- constants (LuaJIT `lj_ir_k*`: a walk of the constant opcode's chain, then a new constant below the lowest) ----

    #[inline(always)]
    fn knew(&mut self, ins: Ins) -> IRef {
        let r = self.nk - 1;
        self.nk = r;
        let mut ins = ins;
        ins.prev = ix!(self.chain, ins.o);
        *ixm!(self.chain, ins.o) = r as u16;
        *ixm!(self.ins, r) = ins;
        r
    }

    /// An integer constant.
    #[inline]
    pub fn kint(&mut self, k: i32) -> TRef {
        let mut r = ix!(self.chain, KINT) as u32;
        while r != 0 {
            let ins = ix!(self.ins, r);
            if ins.op12() == k as u32 {
                return tref(r, T_INT);
            }
            r = ins.prev as u32;
        }
        tref(
            self.knew(Ins {
                op1: k as u16,
                op2: (k as u32 >> 16) as u16,
                t: T_INT,
                o: KINT,
                prev: 0,
            }),
            T_INT,
        )
    }

    /// A 64-bit constant of opcode `o` (`KNUM`, `KGC`, `KPTR`) and type `t`.
    #[inline]
    pub fn k64(&mut self, o: u8, t: u8, v: u64) -> TRef {
        let mut r = ix!(self.chain, o) as u32;
        while r != 0 {
            let ins = ix!(self.ins, r);
            if ix!(self.k64, ins.op12()) == v && ins.t == t {
                return tref(r, t);
            }
            r = ins.prev as u32;
        }
        let i = self.nk64;
        self.nk64 = i + 1;
        *ixm!(self.k64, i) = v;
        tref(
            self.knew(Ins {
                op1: i as u16,
                op2: (i >> 16) as u16,
                t,
                o,
                prev: 0,
            }),
            t,
        )
    }

    #[inline(always)]
    pub fn knum(&mut self, n: f64) -> TRef {
        self.k64(KNUM, T_NUM, n.to_bits())
    }
    #[inline(always)]
    pub fn kgc(&mut self, p: u64, t: u8) -> TRef {
        self.k64(KGC, t, p)
    }
    #[inline(always)]
    pub fn kptr(&mut self, p: u64) -> TRef {
        self.k64(KPTR, T_P64, p)
    }

    /// The null pointer of type `t` (one per type).
    #[inline]
    pub fn knull(&mut self, t: u8) -> TRef {
        let mut r = ix!(self.chain, KNULL) as u32;
        while r != 0 {
            let ins = ix!(self.ins, r);
            if ins.t == t {
                return tref(r, t);
            }
            r = ins.prev as u32;
        }
        tref(
            self.knew(Ins {
                op1: 0,
                op2: 0,
                t,
                o: KNULL,
                prev: 0,
            }),
            t,
        )
    }

    /// A key constant with its expected node index (LuaJIT `lj_ir_kslot`): `op1` the key's constant, `op2` the index.
    #[inline]
    pub fn kslot(&mut self, key: TRef, slot: u32) -> TRef {
        let op12 = tref_ref(key) | slot << 16;
        let mut r = ix!(self.chain, KSLOT) as u32;
        while r != 0 {
            let ins = ix!(self.ins, r);
            if ins.op12() == op12 {
                return tref(r, T_P64);
            }
            r = ins.prev as u32;
        }
        tref(
            self.knew(Ins {
                op1: key as u16,
                op2: slot as u16,
                t: T_P64,
                o: KSLOT,
                prev: 0,
            }),
            T_P64,
        )
    }

    /// The payload of a 64-bit constant.
    #[inline(always)]
    pub fn kval(&self, r: IRef) -> u64 {
        ix!(self.k64, self.at(r).op12())
    }
    /// The value of a `KINT`.
    #[inline(always)]
    pub fn kint_val(&self, r: IRef) -> i32 {
        self.at(r).op12() as i32
    }
    /// The value of a `KNUM`.
    #[inline(always)]
    pub fn knum_val(&self, r: IRef) -> f64 {
        f64::from_bits(self.kval(r))
    }

    /// Number of instructions (without `BASE`).
    pub fn len(&self) -> usize {
        (self.nins - REF_FIRST) as usize
    }
    pub fn is_empty(&self) -> bool {
        self.nins == REF_FIRST
    }

    /// Text of one instruction (debugging, comparisons).
    pub fn fmt_ins(&self, r: IRef) -> String {
        let i = self.at(r);
        let op = |x: u16| -> String {
            let x = x as u32;
            if x >= REF_FIRST {
                format!("{:04}", x - BIAS)
            } else if x >= self.nk && x < BIAS {
                self.fmt_k(x)
            } else {
                format!("#{x}")
            }
        };
        format!(
            "{:04} {}{:>3} {:<6} {} {}",
            r - BIAS,
            if t_isguard(i.t) { ">" } else { " " },
            i.t & T_MASK,
            OPNAMES[i.o as usize],
            op(i.op1),
            op(i.op2)
        )
    }

    /// Text of a constant.
    pub fn fmt_k(&self, r: IRef) -> String {
        let i = self.at(r);
        match i.o {
            KINT => format!("{:+}", self.kint_val(r)),
            KNUM => format!("{}", self.knum_val(r)),
            KGC | KPTR => format!("[{:#x}]", self.kval(r)),
            KPRI => ["nil", "false", "true"][(i.t & 3) as usize].to_string(),
            KNULL => "NULL".to_string(),
            KSLOT => format!("{}@{}", self.fmt_k(i.op1 as u32), i.op2),
            _ => format!("k{}", BIAS - r),
        }
    }
}
