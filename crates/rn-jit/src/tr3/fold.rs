//! 138P: the emission path (LuaJIT `lj_opt_fold` + `lj_opt_cse` + the load forwarding of `lj_opt_mem.c`).
//!
//! `Ir::emit` stores the instruction in `fins` and runs [`Ir::fold`]: one dispatch on the opcode (a jump table), the rules of
//! that opcode keyed by the operands' opcodes / constness, then forwarding (loads) or CSE (pure instructions) or a plain append
//! (stores, allocations, calls, control). CSE walks the opcode's chain newest first and stops at the larger operand ref: an
//! equal instruction cannot be older than its operands (LuaJIT's bound). Load forwarding walks the store chain of the load's
//! kind down to the address operand, asking the alias rule of each store; a must-alias store forwards its value, the first
//! may-alias store limits the CSE walk of the loads.

use super::ir::*;
use super::{ix, ixm};

/// Answer of the alias rule.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Alias {
    No,
    May,
    Must,
}

impl Ir {
    /// Emits `o` of type `t` (with `T_GUARD` for a guard) on `a`, `b` through fold, forwarding and CSE.
    #[inline(always)]
    pub fn emit(&mut self, o: u8, t: u8, a: u32, b: u32) -> TRef {
        self.fins = Ins {
            op1: a as u16,
            op2: b as u16,
            t,
            o,
            prev: 0,
        };
        self.fold()
    }

    /// Emits without fold or CSE (stores, control); still links the chain.
    #[inline(always)]
    pub fn emit_nofold(&mut self, o: u8, t: u8, a: u32, b: u32) -> TRef {
        self.fins = Ins {
            op1: a as u16,
            op2: b as u16,
            t,
            o,
            prev: 0,
        };
        self.emit_raw()
    }

    /// The fold engine on `fins`.
    pub fn fold(&mut self) -> TRef {
        match self.fins.o {
            ADD | SUB | MUL | DIV => self.fold_arith(),
            NEG if is_k(self.fins.op1 as u32) && !t_isnum(self.fins.t) => {
                let k = self.kint_val(self.fins.op1 as u32);
                self.kint(k.wrapping_neg())
            }
            LT | GE | LE | GT | ULT | UGE | EQ | NE => self.fold_cmp(),
            HLOAD => self.fwd_ahload(HSTORE),
            ALOAD | ALOADF => {
                if self.fins.op2 == 0 {
                    self.aload_nidx();
                }
                self.fwd_ahload(ASTORE)
            }
            FARR => self.fwd_farr(),
            FCLR => self.fwd_fclr(),
            TBAR => self.fwd_tbar(),
            ASREF => {
                if self.fins.op2 == 0 {
                    self.aload_nidx();
                }
                self.cse()
            }
            ULOAD => self.fwd_uload(),
            FLOAD => self.fwd_fload(),
            HREFK => self.fwd_hrefk(),
            HSHAPE | HREF => self.fwd_hshape(),
            HSTORE | ASTORE | USTORE | FSTORE | NEWREF | TNEW | CALLN | LOOP | PHI | NOP | POLL
            | BUDGET | RETF | TAILF => self.emit_raw(),
            _ => self.cse(),
        }
    }

    /// CSE (LuaJIT `lj_opt_cse`): an equal instruction on the opcode's chain above the larger operand, else append.
    #[inline(always)]
    pub fn cse(&mut self) -> TRef {
        let f = self.fins;
        let op12 = f.op12();
        let lim = if f.op1 > f.op2 { f.op1 } else { f.op2 } as u32;
        let mut r = ix!(self.chain, f.o) as u32;
        while r > lim {
            let ins = ix!(self.ins, r);
            if ins.op12() == op12 {
                return tref(r, ins.t & T_MASK);
            }
            r = ins.prev as u32;
        }
        self.emit_raw()
    }

    /// CSE with an explicit lower bound (LuaJIT `lj_opt_cselim`).
    #[inline(always)]
    pub fn cselim(&mut self, lim: u32) -> TRef {
        let f = self.fins;
        let mut op12 = f.op12();
        let mask = if crate::tr::mutants::active("v3_cse_op1_only") {
            op12 &= 0xFFFF;
            0xFFFF
        } else {
            u32::MAX
        };
        let mut r = ix!(self.chain, f.o) as u32;
        while r > lim {
            let ins = ix!(self.ins, r);
            if ins.op12() & mask == op12 {
                return tref(r, ins.t & T_MASK);
            }
            r = ins.prev as u32;
        }
        self.emit_raw()
    }

    fn fold_arith(&mut self) -> TRef {
        let f = self.fins;
        let (a, b) = (f.op1 as u32, f.op2 as u32);
        if is_k(b) {
            if t_isnum(f.t) {
                if is_k(a) {
                    let (x, y) = (self.knum_val(a), self.knum_val(b));
                    let v = match f.o {
                        ADD => x + y,
                        SUB => x - y,
                        MUL => x * y,
                        _ => x / y,
                    };
                    return self.knum(v);
                }
            } else {
                let y = self.kint_val(b);
                if is_k(a) {
                    let x = self.kint_val(a);
                    let v = match f.o {
                        ADD => x.wrapping_add(y),
                        SUB => x.wrapping_sub(y),
                        MUL => x.wrapping_mul(y),
                        _ => return self.cse(),
                    };
                    return self.kint(v);
                }
                if y == 0 && (f.o == ADD || f.o == SUB) {
                    return tref(a, self.at(a).t & T_MASK);
                }
                // (141L) `(x + k1) + k2` = `x + (k1 + k2)` (integers wrap: exact)
                let ai = self.at(a);
                if (f.o == ADD || f.o == SUB)
                    && ai.o == ADD
                    && !t_isnum(ai.t)
                    && is_k(ai.op2 as u32)
                    && (self.phibar == 0 || a > self.phibar)
                {
                    let k1 = i64::from(self.kint_val(ai.op2 as u32));
                    let k2 = if f.o == ADD {
                        i64::from(y)
                    } else {
                        -i64::from(y)
                    };
                    if let Ok(k) = i32::try_from(k1 + k2) {
                        let kr = tref_ref(self.kint(k));
                        self.fins = Ins::new(ADD, f.t, ai.op1 as u32, kr);
                        return self.fold_arith();
                    }
                }
            }
        }
        self.cse()
    }

    fn fold_cmp(&mut self) -> TRef {
        let f = self.fins;
        let (a, b) = (f.op1 as u32, f.op2 as u32);
        let o = f.o;
        if is_k(a) && is_k(b) {
            let ka = self.at(a);
            let res = match ka.o {
                KINT => cmp_ord(o, self.kint_val(a).cmp(&self.kint_val(b))),
                KNUM => {
                    let (x, y) = (self.knum_val(a), self.knum_val(b));
                    match o {
                        LT => x < y,
                        GE => x >= y,
                        LE => x <= y,
                        GT => x > y,
                        EQ => x == y,
                        NE => x != y,
                        _ => return self.cse(),
                    }
                }
                _ => match o {
                    // pointer constants: equal refs are equal values (interned)
                    EQ => a == b,
                    NE => a != b,
                    _ => return self.cse(),
                },
            };
            return if res { TREF_DROP } else { TREF_FAIL };
        }
        if a == b && !t_isnum(f.t) {
            return match o {
                EQ | LE | GE | UGE => TREF_DROP,
                _ => TREF_FAIL,
            };
        }
        self.cse()
    }

    /// The table and key of a hash reference (`HREFK` through its node load and `KSLOT`, `HREF` / `NEWREF` direct).
    #[inline(always)]
    fn href_tk(&self, r: u32) -> (u32, u32) {
        let mut ins = self.at(r);
        if ins.o == ASREF {
            // (143F: a store's address: its `AREF`)
            ins = self.at(ins.op1 as u32);
        }
        if ins.o == HREFK {
            (
                self.at(ins.op1 as u32).op1 as u32,
                self.at(ins.op2 as u32).op1 as u32,
            )
        } else {
            (ins.op1 as u32, ins.op2 as u32)
        }
    }

    /// Alias rule of two hash references (LuaJIT `aa_ahref`, tables compared by ref; two different allocations never alias).
    #[inline(always)]
    pub fn aa_ahref(&self, ra: u32, rb: u32) -> Alias {
        if ra == rb {
            return Alias::Must;
        }
        let (ta, ka) = self.href_tk(ra);
        let (tb, kb) = self.href_tk(rb);
        if ka == kb {
            if ta == tb {
                return Alias::Must;
            }
            if self.at(ta).o == TNEW && self.at(tb).o == TNEW {
                return Alias::No;
            }
            return Alias::May;
        }
        if is_k(ka) && is_k(kb) {
            return Alias::No;
        }
        // (143F) array indices `x + k1` and `x + k2` with `k1 != k2` are different slots of any two tables (LuaJIT `aa_ahref`'s
        // base + offset rule): `a[child]` against `a[child + 1]`
        let (xa, oa) = self.base_ofs(ka);
        let (xb, ob) = self.base_ofs(kb);
        // (MUTANT `v3_alias_ofs_any`: two keys with different bases are taken for different slots as well)
        if (xa == xb && oa != ob) || crate::tr::mutants::active("v3_alias_ofs_any") {
            return Alias::No;
        }
        Alias::May
    }

    /// 143F: an integer key as `x + k` (`(key, 0)` when it is no constant addition).
    #[inline(always)]
    fn base_ofs(&self, r: u32) -> (u32, i32) {
        if !is_k(r) {
            let i = self.at(r);
            if i.o == ADD && !t_isnum(i.t) && is_k(i.op2 as u32) && self.at(i.op2 as u32).o == KINT
            {
                return (i.op1 as u32, self.kint_val(i.op2 as u32));
            }
        }
        (r, 0)
    }

    /// Forwarding of a hash or array load (LuaJIT `fwd_ahload` without the allocation folds): the chain of the stores `sop` down to the
    /// address.
    #[inline(always)]
    fn fwd_ahload(&mut self, sop: u8) -> TRef {
        let xref = self.fins.op1 as u32;
        // (143I: no forwarding or CSE across a call that writes a table: `tcall_barrier`)
        let mut lim = self.tcall_barrier(xref);
        let bar = lim;
        let mut r = ix!(self.chain, sop) as u32;
        while r > bar {
            let st = self.at(r);
            match self.aa_ahref(xref, st.op1 as u32) {
                Alias::No => {}
                Alias::May if !crate::tr::mutants::active("v3_fwd_may_as_must") => {
                    lim = r;
                    break;
                }
                Alias::Must | Alias::May => {
                    let v = st.op2 as u32;
                    return tref(v, self.at(v).t & T_MASK);
                }
            }
            r = st.prev as u32;
        }
        self.cselim(lim)
    }

    /// 141L: an `ALOAD`'s second operand is the negated index (`NEG idx`, a constant for a constant index): the 5.5 array part keeps
    /// the payload of index `idx` at `array - 8 (idx + 1)`, which x86 addresses as `[array + nidx * 8 - 8]`. As an IR value the negation
    /// is found by CSE (loads with one index share it) and hoisted by the loop pass when the index is loop-invariant.
    #[inline(always)]
    fn aload_nidx(&mut self) {
        let f = self.fins;
        let idx = self.at(f.op1 as u32).op2 as u32;
        let n = if is_k(idx) {
            self.kint(self.kint_val(idx).wrapping_neg())
        } else {
            // an index `x + kc`: the negation of `x` (the back end puts `kc` into the displacements, `asm::aload_index`)
            let ii = self.at(idx);
            let x = if ii.o == ADD
                && is_k(ii.op2 as u32)
                && !is_k(ii.op1 as u32)
                && self.kint_val(ii.op2 as u32).unsigned_abs() < 1 << 24
            {
                ii.op1 as u32
            } else {
                idx
            };
            self.fins = Ins::new(NEG, T_INT, x, 0);
            let n = self.cse();
            self.fins = f;
            n
        };
        self.fins.op2 = tref_ref(n) as u16;
    }

    /// 143F: `FARR t` is CSE'd above the last instruction that may end the float-array invariant of any table: a clear (`FCLR`), a call or
    /// a key insertion (unknown stores). A float or nil `ASTORE` keeps the invariant (the back end stores a NaN payload with a nil).
    #[inline(always)]
    fn fwd_farr(&mut self) -> TRef {
        let mut lim = self.fins.op1 as u32;
        for o in [FCLR, CALLN, NEWREF] {
            lim = lim.max(ix!(self.chain, o) as u32);
        }
        self.cselim(lim)
    }

    /// 143F: `FCLR t` is redundant behind a clear of the same table when nothing in between can make the table a float array again: a
    /// growth of its array part grants the bit (`table::farr_grant`), which only a call or a key insertion can do (the old core's
    /// `farrdup`, section 116.4, and the race its test found: an integer stored after `w[#w + 1] = ...` in the same iteration).
    #[inline(always)]
    fn fwd_fclr(&mut self) -> TRef {
        let mut lim = self.fins.op1 as u32;
        for o in [CALLN, NEWREF] {
            lim = lim.max(ix!(self.chain, o) as u32);
        }
        self.cselim(lim)
    }

    /// 143F: `TBAR t` (the write barrier of a table: a black table exits) is redundant behind a barrier of the same table while no collector
    /// step can run in between (LuaJIT `barrier_tab`): only an allocation or a call can make the table black again.
    #[inline(always)]
    fn fwd_tbar(&mut self) -> TRef {
        let mut lim = self.fins.op1 as u32;
        for o in [CALLN, TNEW] {
            lim = lim.max(ix!(self.chain, o) as u32);
        }
        self.cselim(lim)
    }

    /// Forwarding of an upvalue load: a store through the same `UREF` forwards, any other store limits the CSE.
    fn fwd_uload(&mut self) -> TRef {
        let xref = self.fins.op1 as u32;
        let mut lim = xref;
        let r = ix!(self.chain, USTORE) as u32;
        if r > xref {
            let st = self.at(r);
            if st.op1 as u32 == xref {
                let v = st.op2 as u32;
                return tref(v, self.at(v).t & T_MASK);
            }
            lim = r;
        }
        self.cselim(lim)
    }

    /// `FLOAD`: the node vector and size fields move on a key insertion (`NEWREF` rehashes), the metatable on an `FSTORE`.
    fn fwd_fload(&mut self) -> TRef {
        let f = self.fins;
        // (143I: a table-writing call may resize the table: every field moves)
        let mut lim = self.tcall_barrier(f.op1 as u32);
        let barrier = if f.op2 as u32 == FL_TAB_META {
            ix!(self.chain, FSTORE)
        } else {
            ix!(self.chain, NEWREF)
        } as u32;
        if barrier > lim {
            lim = barrier;
        }
        self.cselim(lim)
    }

    /// `HREFK`: CSE above the node load and any key insertion since.
    #[inline(always)]
    fn fwd_hrefk(&mut self) -> TRef {
        let mut lim = self.tcall_barrier(self.fins.op1 as u32);
        let nr = ix!(self.chain, NEWREF) as u32;
        if nr > lim {
            lim = nr;
        }
        self.cselim(lim)
    }

    /// 143I: the newest call above `lim` that may write a table (142C's `table.insert` store, `CI_TSET`: `set_int` may resize the table, so its
    /// array, size and node fields move and any element may change), else `lim`. Loads, field loads and hash references are not forwarded or
    /// CSE'd across it: within a recording, and across the iterations of a loop (141L's loop pass copies them through this engine: without the
    /// barrier the body's copy would keep the pre-roll's array pointer of a table that the call resized).
    #[inline(always)]
    fn tcall_barrier(&self, lim: u32) -> u32 {
        let mut r = ix!(self.chain, CALLN) as u32;
        while r > lim {
            let i = ix!(self.ins, r);
            if i.op2 == super::call::CI_TSET {
                return r;
            }
            r = i.prev as u32;
        }
        lim
    }

    /// 143I: a shape guard (and an `HREF`, a node pointer) is not CSE'd across a key insertion (`NEWREF`, it may rehash) or a table-writing
    /// call: in the loop pass's copy the guard of an invariant table is checked again in every iteration after one (the rolled loop re-checks
    /// it at the top), and the node is looked up again.
    #[inline(always)]
    fn fwd_hshape(&mut self) -> TRef {
        let f = self.fins;
        let mut lim = self.tcall_barrier(f.op1.max(f.op2) as u32);
        let nr = ix!(self.chain, NEWREF) as u32;
        if nr > lim {
            lim = nr;
        }
        self.cselim(lim)
    }

    /// Marks the instruction as used across the loop (debugging aid of the tests).
    pub fn set_t(&mut self, r: u32, t: u8) {
        ixm!(self.ins, r).t = t;
    }
}

#[inline(always)]
fn cmp_ord(o: u8, c: std::cmp::Ordering) -> bool {
    use std::cmp::Ordering::*;
    match o {
        LT | ULT => c == Less,
        GE | UGE => c != Less,
        LE => c != Greater,
        GT => c == Greater,
        EQ => c == Equal,
        _ => c != Equal,
    }
}
