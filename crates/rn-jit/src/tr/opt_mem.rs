//! Memory optimisation of the trace compiler (docs/JIT_TRACE.md 6.6, TR13): alias analysis over the memory classes
//! of the prototype (array elements, upvalue cells, table headers), store-to-load forwarding and redundant-load
//! elimination. The rules (TR13) are:
//!
//! 1. different classes never alias (the stack has no class: slots are SSA values on a trace);
//! 2. **array refs (TR13.3):** *must* only if the table refs are the same ref **and** the indices are the same value
//!    (same ref after folding, or the same `(base, offset)` normal form); *no* if the indices are provably different
//!    whatever the tables are (two different constants, or `x + c1` against `x + c2` with `c1 != c2`); *may* otherwise.
//!    Two different table refs may be one table (`a[i] = ..; ..= b[i]` with `a == b`);
//! 3. **upvalues (TR13.5):** the same `UREF` ref is *must*; every other pair *may* alias, including two indices of one
//!    closure (`debug.upvaluejoin`) and the same index of two closures;
//!    (P2 bundle 2, `uvsep`: two `UREF`s recorded on different real `UpVal`s may be moved over each other by forwarding / load CSE under a run-time
//!    `NE uref, uref` guard on the load's snapshot, [`MemLog::find_sep`]; the rule above stays the semantics of [`alias`]);
//! 4. table-header fields never change on a trace **of F1** (nothing can resize a table), so an `FLOAD` is
//!    the same value everywhere the table ref is the same ref. This holds only because F1 emits none of the
//!    ops of [`header_safe`]'s `false` arm (allocation, key insertion, concatenation: each can resize / rehash a table,
//!    change its flags or metatable, or run a finaliser); `opt_loop` refuses to optimise a trace that contains one
//!    (P7b), so the full build cannot inherit the rule silently. `HSTORE` is safe: it only overwrites the value of an
//!    existing key whose old value is not nil (its own guard), which moves no node and clears no flag bit;
//!    4b. **hash refs (F1, `Class::Hash`):** *must* for the same `HREFK` (same table ref and constant key), *no* for two
//!    different constant keys whatever the tables, *may* otherwise (two table refs can be one table);
//! 5. forwarding: a load returns the value of the nearest earlier *must* store if no *may* store lies between; else the
//!    nearest earlier *must* load under the same condition; else it stays a load. A forwarded load keeps its type (the
//!    store's value type) and loses its typecheck; a `nil` value is forwarded only under `fwdnil` (section 151A.1: the nil load's
//!    metatable guard is a separate instruction that stays; without the knob rule 8 holds: never) and a value of another type than the load speculated is not forwarded either (the
//!    load stays and exits at run time, as the original did);
//! 6. dead stores are **not** eliminated (every exit observes the heap, TR13.9); `TBAR`s, calls and guards do not
//!    change any location this module tracks.
//!
//! The log ([`MemLog`]) is kept in emission order by the loop optimiser (`opt_loop`), which feeds it the instructions
//! of the pre-roll and of the peeled body, so a body load sees the pre-roll's stores and loads exactly like the earlier
//! ones of the body (docs/JIT_TRACE.md 6.4, TR24b).

use super::ir::*;
use super::mutants;

/// Result of an alias query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alias {
    /// The locations are provably different.
    No,
    /// Unknown.
    May,
    /// The same location.
    Must,
}

/// Memory class (TR13.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Array-part elements (`ALOAD` / `ASTORE`).
    Array,
    /// Upvalue cells (`ULOAD` / `USTORE`).
    Upval,
    /// Table header fields (`FLOAD`).
    Hdr,
    /// Hash-part values of existing keys (`HLOAD` / `HSTORE` through `HREFK`, F1).
    Hash,
}

/// One logged access. Location fields by class: `Array`: `a` = table ref (or the base ref if it is not an
/// `FLOAD array`), `b` = index ref; `Upval`: `a` = the `UREF`; `Hdr`: `a` = table ref, `b` = field number (raw);
/// `Hash`: `a` = the `HREFK`.
#[derive(Clone, Copy, Debug)]
pub struct MemOp {
    /// The class.
    pub class: Class,
    /// Store (`true`) or load.
    pub store: bool,
    /// Location operand 1.
    pub a: Ref,
    /// Location operand 2.
    pub b: Ref,
    /// The stored value (store) or the load instruction's ref (load).
    pub val: Ref,
    /// Recorded table identity (non-zero on `Class::Array` when `FLOAD Field::Array` carries `aux`), for guarded table disambiguation.
    pub tid: u32,
}

/// P2 bundle 2: the most guards [`MemLog::find_sep`] asks for per load.
pub const SEP_MAX: usize = 4;

/// P2 bundle 2: were the two `UREF`s recorded on different real `UpVal`s (their `aux` identities, see `Rec::uref`)?
pub fn uv_distinct(ir: &TraceIr, x: Ref, y: Ref) -> bool {
    if !TraceIr::is_ins(x) || !TraceIr::is_ins(y) {
        return false;
    }
    let (ix, iy) = (ir.at(x), ir.at(y));
    ix.op == TOp::Uref && iy.op == TOp::Uref && ix.aux != 0 && iy.aux != 0 && ix.aux != iy.aux
}

/// Were the two `Class::Array` accesses recorded on different real `Table`s (non-zero distinct `tid`s on `FLOAD Field::Array`),
/// with table-typed base refs that can be guarded by `TOp::Ne`?
pub fn tab_distinct(ir: &TraceIr, x: &MemOp, y: &MemOp) -> bool {
    x.class == Class::Array
        && y.class == Class::Array
        && x.a != y.a
        && x.tid != 0
        && y.tid != 0
        && x.tid != y.tid
        && ir.ty_of(x.a) == Ty::Tab
        && ir.ty_of(y.a) == Ty::Tab
}

/// Were two `Class::Hash` accesses recorded on different real `Table`s (non-zero distinct `tid`s on `FLOAD Field::Node`),
/// with distinct table-typed base refs `(t1, t2)` that can be guarded by `TOp::Ne`?
pub fn hash_tab_distinct(ir: &TraceIr, x: &MemOp, y: &MemOp) -> Option<(Ref, Ref)> {
    if x.class != Class::Hash
        || y.class != Class::Hash
        || x.tid == 0
        || y.tid == 0
        || x.tid == y.tid
        || !TraceIr::is_ins(x.a)
        || !TraceIr::is_ins(y.a)
    {
        return None;
    }
    let tx = hash_table(ir, ir.at(x.a));
    let ty = hash_table(ir, ir.at(y.a));
    if tx != NOREF && ty != NOREF && tx != ty && ir.ty_of(tx) == Ty::Tab && ir.ty_of(ty) == Ty::Tab
    {
        Some(if tx < ty { (tx, ty) } else { (ty, tx) })
    } else {
        None
    }
}

/// What a lookup found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// The value of an earlier must-alias store.
    Store(Ref),
    /// An earlier must-alias load.
    Load(Ref),
}

/// The access log (emission order).
#[derive(Clone, Debug, Default)]
pub struct MemLog {
    /// Accesses, oldest first.
    pub ops: Vec<MemOp>,
    /// Section 112 (`cspeed` lever `FWD2`): per access of `ops` logged through [`MemLog::push_at`] / [`MemLog::record_store`], the key ref
    /// of a hash access and whether its node address is an `HREFV` (`(NOREF, true)`: not a hash access, or unknown). Used only while it
    /// is as long as `ops`.
    hk: Vec<(Ref, bool)>,
}

/// See [`MemLog::hk`].
fn hash_key(ir: &TraceIr, op: &MemOp) -> (Ref, bool) {
    if op.class == Class::Hash && TraceIr::is_ins(op.a) {
        let h = ir.at(op.a);
        (h.b, h.op != TOp::Hrefk)
    } else {
        (NOREF, true)
    }
}

/// `(base, offset)` normal form of an index: constants have base [`NOREF`]; `x + c` / `x - c` chains are flattened.
pub fn canon(ir: &TraceIr, mut r: Ref) -> (Ref, i64) {
    let mut off = 0i64;
    loop {
        if TraceIr::is_const(r) {
            return match ir.kval(r) {
                KVal::Int(i) => (NOREF, off.wrapping_add(i)),
                _ => (r, off),
            };
        }
        if r == NOREF || !TraceIr::is_ins(r) {
            return (r, off);
        }
        let i = ir.at(r);
        match (i.op, ir.as_int(i.b)) {
            (TOp::Add, Some(c)) => {
                off = off.wrapping_add(c);
                r = i.a;
            }
            (TOp::Sub, Some(c)) => {
                off = off.wrapping_sub(c);
                r = i.a;
            }
            _ => return (r, off),
        }
    }
}

/// The location of a memory instruction of `ir` (`Aload`, `Astore`, `Uload`, `Ustore`, `Fload`) as a log entry
/// without value; `None` when the address operand is not the expected `AREF` / `UREF`. A load that cannot be located
/// is emitted untracked; a **store** that cannot be located must go through [`MemLog::record_store`], which fails
/// closed (it may write anywhere, so it empties the log).
pub fn locate(ir: &TraceIr, i: &Ins) -> Option<MemOp> {
    locate_ex(ir, i, false)
}

/// Section 111A.4 (`hdrbar`): the table a hash address belongs to: the table operand of a `NEWREF`, the table of the `FLOAD node` under an
/// `HREFK` / `HREFV`; `NOREF` when the node vector is not such a load.
pub fn hash_table(ir: &TraceIr, h: &Ins) -> Ref {
    match h.op {
        TOp::Newref => h.a,
        TOp::Hrefv if aux_bits(h.aux) & HREF_DYN != 0 => h.a,
        TOp::Hrefk | TOp::Hrefv if TraceIr::is_ins(h.a) => {
            let f = ir.at(h.a);
            if f.op == TOp::Fload && f.b == Field::Node as Ref {
                f.a
            } else {
                NOREF
            }
        }
        _ => NOREF,
    }
}

/// [`locate`]; with `newref` (section 111A.4, `hdrbar`) an `HSTORE` / `HLOAD` through a `NEWREF` (the store of a constructor field) is the hash
/// cell `(table, key)` too, so that it neither empties the log nor hides the value from the loads of that field.
pub fn locate_ex(ir: &TraceIr, i: &Ins, newref: bool) -> Option<MemOp> {
    let none = |class, store, a, b, tid| MemOp {
        class,
        store,
        a,
        b,
        val: NOREF,
        tid,
    };
    match i.op {
        TOp::Aload | TOp::Astore => {
            if !TraceIr::is_ins(i.a) {
                return None;
            }
            let ar = ir.at(i.a);
            if ar.op != TOp::Aref {
                return None;
            }
            let arr = ar.a;
            let (tab, tid) = if TraceIr::is_ins(arr) {
                let f = ir.at(arr);
                if f.op == TOp::Fload && f.b == Field::Array as Ref {
                    (f.a, f.aux)
                } else {
                    (arr, 0)
                }
            } else {
                (arr, 0)
            };
            Some(none(Class::Array, i.op == TOp::Astore, tab, ar.b, tid))
        }
        TOp::Uload | TOp::Ustore => {
            if !TraceIr::is_ins(i.a) || ir.at(i.a).op != TOp::Uref {
                return None;
            }
            Some(none(Class::Upval, i.op == TOp::Ustore, i.a, NOREF, 0))
        }
        TOp::Fload => Some(none(Class::Hdr, false, i.a, i.b, 0)),
        TOp::Hload | TOp::Hstore => {
            if !TraceIr::is_ins(i.a) {
                return None;
            }
            let h = ir.at(i.a);
            let ao = h.op;
            if !(matches!(ao, TOp::Hrefk | TOp::Hrefv) || (newref && ao == TOp::Newref)) {
                return None;
            }
            let tid = if matches!(ao, TOp::Hrefk | TOp::Hrefv) && TraceIr::is_ins(h.a) {
                let f = ir.at(h.a);
                if f.op == TOp::Fload && f.b == Field::Node as Ref {
                    f.aux
                } else {
                    0
                }
            } else {
                0
            };
            Some(none(Class::Hash, i.op == TOp::Hstore, i.a, NOREF, tid))
        }
        _ => None,
    }
}

/// Alias relation of two accesses (TR13).
pub fn alias(ir: &TraceIr, x: &MemOp, y: &MemOp) -> Alias {
    let r = alias_raw(ir, x, y);
    if r == Alias::May && mutants::active("alias_may_as_no") {
        return Alias::No;
    }
    r
}

/// Disjoint Lua hash key domain of a hash-address instruction (`0`: unknown / possibly numeric float that may equal an int).
/// `1`: string (`HREFK`/`NEWREF` raw string constant, `HREF_DYN` short/long string, `HREF_OBJ` string).
/// `2`: integer (`HREF_INT`, or integer constant `HREFK`/`NEWREF`).
/// `3`: table (`HREF_OBJ` + `Ty::Tab`).
/// `4`: function (`HREF_OBJ` + `Ty::Lcf`/`Ty::Ccf`).
/// `5`: boolean (`HREF_OBJ` + `Ty::Bool`).
#[inline]
fn hash_key_domain(ir: &TraceIr, h: &Ins) -> u8 {
    match h.op {
        TOp::Hrefk | TOp::Newref => {
            if TraceIr::is_const(h.b) {
                match ir.kval(h.b) {
                    KVal::Ptr(_, PtrKind::Raw) => 1,
                    KVal::Int(_) => 2,
                    _ => 0,
                }
            } else {
                0
            }
        }
        TOp::Hrefv => {
            let bits = aux_bits(h.aux);
            if bits & HREF_INT != 0 {
                2
            } else if bits & HREF_OBJ != 0 {
                match ir.ty_of(h.b) {
                    Ty::ShrStr | Ty::LngStr => 1,
                    Ty::Tab => 3,
                    Ty::Lfn | Ty::Lcf | Ty::Ccl => 4,
                    Ty::False | Ty::True => 5,
                    Ty::Udata | Ty::LUdata => 6,
                    Ty::Thread => 7,
                    _ => 0,
                }
            } else {
                match ir.ty_of(h.b) {
                    Ty::ShrStr | Ty::LngStr => 1,
                    _ => 0,
                }
            }
        }
        _ => 0,
    }
}

/// Are the Lua hash key domains of `hx` and `hy` provably disjoint?
#[inline]
fn href_key_disjoint(ir: &TraceIr, hx: &Ins, hy: &Ins) -> bool {
    let dx = hash_key_domain(ir, hx);
    if dx == 0 {
        return false;
    }
    let dy = hash_key_domain(ir, hy);
    dy != 0 && dx != dy
}

fn alias_raw(ir: &TraceIr, x: &MemOp, y: &MemOp) -> Alias {
    if x.class != y.class {
        return Alias::No;
    }
    match x.class {
        Class::Array => {
            let (bx, ox) = canon(ir, x.b);
            let (by, oy) = canon(ir, y.b);
            // provably different indices: whatever the tables are
            if bx == by && ox != oy {
                return Alias::No;
            }
            if bx == NOREF && by == NOREF && ox != oy {
                return Alias::No;
            }
            let same_index = bx == by && ox == oy;
            if mutants::active("alias_maytable_as_must") && same_index {
                return Alias::Must; // MUTANT: the same index on possibly different tables
            }
            if same_index && x.a == y.a {
                Alias::Must
            } else if TraceIr::is_ins(x.a)
                && TraceIr::is_ins(y.a)
                && usize::from(x.a - REF_BIAS) < ir.ins.len()
                && usize::from(y.a - REF_BIAS) < ir.ins.len()
                && ir.at(x.a).op == TOp::Kptr
                && ir.at(y.a).op == TOp::Kptr
                && ir.at(x.a).a != ir.at(y.a).a
            {
                Alias::No
            } else {
                Alias::May
            }
        }
        Class::Upval => {
            if mutants::active("alias_upval_by_index") {
                // MUTANT (LuaJIT's rule, unsound since `debug.upvaluejoin`): distinct upvalue indices are disjoint
                let (ux, uy) = (ir.at(x.a), ir.at(y.a));
                if let (Some(i), Some(j)) = (ir.as_int(ux.b), ir.as_int(uy.b)) {
                    if i != j {
                        return Alias::No;
                    }
                }
            }
            if x.a == y.a {
                Alias::Must
            } else {
                Alias::May
            }
        }
        Class::Hdr => {
            if x.b != y.b {
                Alias::No
            } else if x.a == y.a {
                Alias::Must
            } else {
                Alias::May
            }
        }
        Class::Hash => {
            // TR13.4: same table (the `FLOAD node` ref) and same constant key: must; different constant keys: no,
            // whatever the tables (a key lives at one node of one table; constants are interned, so two different
            // refs are two different strings); else may (two table refs can be one table)
            let (hx, hy) = (ir.at(x.a), ir.at(y.a));
            // Section 113C: an access through the node of a `NEWREF` into a table that this trace allocated is no access of a table
            // that is older than the allocation (the recorder's log only: the passes never see a `NEWREF`)
            if (hx.op == TOp::Newref || hy.op == TOp::Newref) && !mutants::active("rfwd_kill_skip")
            {
                let fresh = |h: &Ins| {
                    h.op == TOp::Newref && TraceIr::is_ins(h.a) && ir.at(h.a).op == TOp::Tnew
                };
                if (fresh(hx) && hash_root(ir, hy) < hx.a)
                    || (fresh(hy) && hash_root(ir, hx) < hy.a)
                {
                    return Alias::No;
                }
            }
            // N6: a `HREFV` names its key by an SSA value, which may hold any string: two different refs can be the same
            // string, so only two *constant* keys are provably different; a constant against a variable, or two different
            // variables, may alias (a store through a variable-key `HREFV` therefore kills the forwarding of every hash
            // load of every table, constant keys included). The same variable ref on
            // the same node vector is the same location.
            let dynamic = hx.op == TOp::Hrefv || hy.op == TOp::Hrefv;
            if dynamic && !mutants::active("alias_hrefv_as_no") {
                if !mutants::active("alias_hrefv_key_as_must") && href_key_disjoint(ir, hx, hy) {
                    return Alias::No;
                }
                let same_key = hx.b == hy.b;
                if hx.b != hy.b && TraceIr::is_const(hx.b) && TraceIr::is_const(hy.b) {
                    return Alias::No;
                }
                if mutants::active("alias_hrefv_key_as_must") && (x.a == y.a || hx.a == hy.a) {
                    return Alias::Must; // MUTANT: different key refs of one table as the same location
                }
                return if same_key && hx.op == hy.op && (x.a == y.a || hx.a == hy.a) {
                    Alias::Must
                } else {
                    Alias::May
                };
            }
            if hx.b != hy.b {
                return Alias::No;
            }
            if mutants::active("alias_hashtab_as_must") {
                return Alias::Must; // MUTANT: the same key on possibly different tables
            }
            if x.a == y.a || hx.a == hy.a {
                return Alias::Must;
            }
            // section 111A.4: a cell addressed through a `NEWREF` (logged by the copy with `hdrbar`, and by the recorder: section 117) is `(table, key)`: the same table ref and the same
            // constant key are the same cell whatever node holds it. MUTANT `hdrbar_newref_any_table`: the key alone decides.
            if hx.op == TOp::Newref || hy.op == TOp::Newref {
                let (tx, ty) = (hash_table(ir, hx), hash_table(ir, hy));
                if (tx != NOREF && tx == ty) || mutants::active("hdrbar_newref_any_table") {
                    return Alias::Must;
                }
            }
            Alias::May
        }
    }
}

/// May the instruction of this op leave table headers (array size / base, metatable, flags) and the array parts
/// of the heap as they are, and run no code? Exhaustive on purpose: a new op must be classified here. `false` ops
/// are barriers for every header-derived fact (the `FLOAD` CSE of rule 4, the bounds dedup); the loop optimiser
/// gives up on a trace that has one.
pub fn header_safe(op: TOp) -> bool {
    match op {
        TOp::Kint
        | TOp::Knum
        | TOp::Kpri
        | TOp::Kptr
        | TOp::Sload
        | TOp::Add
        | TOp::Sub
        | TOp::Mul
        | TOp::Neg
        | TOp::Band
        | TOp::Bor
        | TOp::Bxor
        | TOp::Bnot
        | TOp::Shl
        | TOp::Shr
        | TOp::Idiv
        | TOp::Mod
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
        | TOp::F2iExact
        | TOp::Eq
        | TOp::Ne
        | TOp::Lt
        | TOp::Le
        | TOp::Gt
        | TOp::Ge
        | TOp::Ult
        | TOp::Uge
        | TOp::Uvge
        | TOp::Fcmp
        | TOp::Eqref
        | TOp::Fload
        | TOp::Aref
        | TOp::Aload
        | TOp::Astore
        | TOp::Uref
        | TOp::Uload
        | TOp::Ustore
        | TOp::Tbar
        // 5.4 `alimit` touch (F7a, TR30): moves only the array-limit hint in the array's first word, which no header
        // field of `Field` reads (`Asize` is the real size); a future `LEN` / hint load must be killed by it
        | TOp::Atouch
        | TOp::Calln
        | TOp::Loop
        | TOp::Phi
        | TOp::Poll
        | TOp::Budget
        | TOp::Hrefk
        | TOp::Hrefv
        | TOp::Hmiss
        | TOp::Hshape
        | TOp::Hload
        // F1: a store to an EXISTING key whose old value is not nil (the op's own guard): the node vector, the array,
        // the metatable and the flag-cache of every table stay as they are (`invalidate_tm_cache` belongs to
        // insertions, which are `NEWREF`s)
        | TOp::Hstore
        // S0: adds to the collector's byte counters only / stack stores of the writeback
        | TOp::Tvirt
        | TOp::Xload
        | TOp::Sstore
        | TOp::Uvrel
        // N2b: the pop touches the frame registers and `thread.ci` only
        | TOp::Retf
        // section 89.1: a frame-pointer compare only; section 86.1: the frame replacement writes the function slot and the running `CallInfo` only
        | TOp::Lroot
        | TOp::Tailf => true,
        // allocation (may run a GC step and so a finaliser), key insertion (rehash), string building: any of them
        // can change a header or run arbitrary code
        // F3: `Tlen` reads the array part and moves the length hint (5.4 `alimit`), so it is not a header-safe
        // reference point either; the optimiser keeps the recorded rolled trace around it
        // MUTANT `newref_header_safe`: the insertion (rehash: node vector and array move) keeps header facts alive
        TOp::Newref if mutants::active("newref_header_safe") => true,
        TOp::Newref | TOp::Tnew | TOp::Snew | TOp::Concat | TOp::Tlen | TOp::Tset | TOp::Tnext | TOp::Strto | TOp::Lib => false,
    }
}

/// BUNDLE-H: bit of the `level` argument of [`header_safe_ins`] that makes `TNEXT` header-safe (`TrLimits::tnextinl` bit 0).
pub const HDR_TNEXT: u32 = 0x100;

/// BUNDLE-1 (4): [`header_safe`] of one instruction, with the kind of a `LIB` call and the variant of a `TLEN` known. `level`
/// (`TrLimits::hdrlib`): 0 = as [`header_safe`]; 2 = also `LIB sub`, 3 = also `LIB char`, 4 = also `LIB tostring` (HDRSUB); 1 = also the string `TLEN` and the `LIB` kinds that only read (byte, string compares,
/// `type`, string-method lookup, ccalls check, ipairs end, `math.random`: they touch no table header and no array part).
/// Left as barriers: `NEWREF` / `TSET` / `TNEXT` (rehash, key insertion, traversal state), table `TLEN` (length hint), `SETMT` (metatable)
/// and the allocating ops `TNEW`, `SNEW`, `CONCAT`, `STRTO`. The class-A string makers `LIB sub` (level 2), `char` (3) and `tostring` (4)
/// (HDRSUB) are header-safe: their helpers allocate a string without a collector step (when one is due they do nothing and the trace
/// exits), so no finaliser runs inside a trace and no existing table changes. The old B8 miscompile of peeled `string.sub` loops was the
/// `cleanup` third-operand bug (fixed in 4ce16b7a, docs/JIT_PARKED.md B8); `tr_core::hs_sub_ring_matrix` is its regression test.
pub fn header_safe_ins(i: &Ins, level: u32) -> bool {
    if header_safe(i.op) {
        return true;
    }
    // BUNDLE-H (`tnextinl` bit 0, passed as bit 8 of `level`): `TNEXT` only reads the table and moves the heap's traversal hint, so it keeps the header facts
    // of every table alive (the loops of `pairs` / `next` peel)
    let (tnext, level) = (level & HDR_TNEXT != 0, level & 0xFF);
    if tnext && i.op == TOp::Tnext && !mutants::active("tnext_hdr_never") {
        return true;
    }
    if level == 0 || mutants::active("hdrlib_never") {
        return false;
    }
    match i.op {
        // BUNDLE-A (`libnum`): `STRTO` in tonumber mode parses a string and writes the exit area only (no allocation, no table)
        TOp::Strto if i.aux & 2 != 0 => true,
        TOp::Tlen => i.aux == 1 || i.aux == 2 || mutants::active("hdrlib_table_tlen"),
        TOp::Lib => match i.aux & 0xFF {
            lib::SETMT if mutants::active("hdrlib_setmt") => true,
            lib::BYTE
            | lib::STRMETH
            | lib::TYPENAME
            | lib::TYPE
            | lib::CCALLS
            | lib::IPAIRS_END
            | lib::STREQ
            | lib::STRLT
            | lib::STRLE
            | lib::RANDOM
            | lib::FIND
            | lib::FINDS
            | lib::FINDP
            | lib::FINDM
            | lib::MATCHN
            | lib::FINDN
            | lib::MATCHCAP
            | lib::FMTX
            | lib::IOWRITE
            | lib::IOWRITE_BYTE
            | lib::TONUM_BASE => true,
            // HDRSUB: the class-A string makers (no collector step, no table touched: they only intern / allocate a string) from level 2
            lib::SUB | lib::CORO_STATUS if level >= 2 || mutants::active("hdrlib_sub_always") => {
                true
            }
            lib::CHAR if level >= 3 => true,
            lib::CHAR2
            | lib::CHAR3
            | lib::LOWER
            | lib::UPPER
            | lib::REVERSE
            | lib::REP
            | lib::REPS
            | lib::GSUB
                if level >= 2 =>
            {
                true
            }
            // BUNDLE-H: the generator step of `math.random()` touches no table and no array part
            lib::RANDF => true,
            // BUNDLE-C (`tfmt`): a string maker like `SUB`
            k if lib::is_fmt(k) && (level >= 2 || mutants::active("hdrlib_sub_always")) => true,
            lib::TOSTR if level >= 4 => true,
            _ => false,
        },
        TOp::Concat if level >= 2 => true,
        TOp::Newref if mutants::active("hdrlib_newref") => true,
        _ => false,
    }
}

impl MemLog {
    /// Appends an access.
    pub fn push(&mut self, op: MemOp) {
        self.ops.push(op);
    }

    /// Section 112: [`MemLog::push`] of an access of `ir` (its hash key is kept for the lookups).
    pub fn push_at(&mut self, ir: &TraceIr, op: MemOp) {
        if self.hk.len() == self.ops.len() {
            self.hk.push(hash_key(ir, &op));
        }
        self.ops.push(op);
    }

    /// Logs the store `i` (an `Astore` / `Ustore` of `ir` whose value is `val`). A store whose location cannot be
    /// determined may write any location: fail closed, forget everything (later loads are not forwarded from, nor
    /// merged with, anything that precedes it).
    pub fn record_store(&mut self, ir: &TraceIr, i: &Ins, val: Ref) {
        self.record_store_ex(ir, i, val, false);
    }

    /// [`MemLog::record_store`] with [`locate_ex`]'s `newref`.
    pub fn record_store_ex(&mut self, ir: &TraceIr, i: &Ins, val: Ref, newref: bool) {
        match locate_ex(ir, i, newref) {
            Some(mut key) => {
                key.val = val;
                if self.hk.len() == self.ops.len() {
                    self.hk.push(hash_key(ir, &key));
                }
                self.ops.push(key);
            }
            None => {
                self.ops.clear();
                self.hk.clear();
            }
        }
    }

    /// P2 bundle 2 (`uvsep`): [`MemLog::find`] where a may-alias **upvalue** store whose `UREF` was recorded on a different real `UpVal` than the
    /// load's (different non-zero `aux` identities) does not block: the pair of `UREF` refs is appended to `sep`, and the caller must emit the guard
    /// `NE uref_store, uref_load` (on the load's snapshot) if it uses the result. At most [`SEP_MAX`] pairs; more give `None`.
    pub fn find_sep(&self, ir: &TraceIr, key: &MemOp, sep: &mut Vec<(Ref, Ref)>) -> Option<Found> {
        let mut blocked = false;
        for o in self.ops.iter().rev() {
            match alias(ir, o, key) {
                Alias::No => {}
                Alias::Must => {
                    if blocked {
                        return None;
                    }
                    return Some(if o.store {
                        Found::Store(o.val)
                    } else {
                        Found::Load(o.val)
                    });
                }
                Alias::May => {
                    if !o.store {
                        continue;
                    }
                    let sep_pair = if (o.class == Class::Upval
                        && key.class == Class::Upval
                        && uv_distinct(ir, o.a, key.a))
                        || tab_distinct(ir, o, key)
                    {
                        Some(if o.a < key.a {
                            (o.a, key.a)
                        } else {
                            (key.a, o.a)
                        })
                    } else {
                        hash_tab_distinct(ir, o, key)
                    };
                    if let Some(pair) = sep_pair {
                        if !sep.contains(&pair) {
                            if sep.len() >= SEP_MAX {
                                return None;
                            }
                            sep.push(pair);
                        }
                    } else {
                        blocked = true;
                    }
                }
            }
        }
        None
    }

    /// Looks up the value of a load of `key` (a [`locate`] result): the nearest must-alias access with no may-alias
    /// store between it and the end of the log (TR13.7).
    pub fn find(&self, ir: &TraceIr, key: &MemOp) -> Option<Found> {
        self.find_pos(ir, key).map(|x| x.1)
    }

    /// [`MemLog::find`] with the position of the access found (its index in the log, plus one).
    pub fn find_pos(&self, ir: &TraceIr, key: &MemOp) -> Option<(u32, Found)> {
        let mut blocked = false;
        // Section 112 (`FWD2`): the accesses that cannot alias `key` by their class or their constant hash key are passed over without
        // the alias rule (`alias_raw`: another class: no; two `HREFK` accesses with different key refs: no)
        let quick = self.hk.len() == self.ops.len();
        let (kk, kdyn) = if quick {
            hash_key(ir, key)
        } else {
            (NOREF, true)
        };
        for (n, o) in self.ops.iter().enumerate().rev() {
            if quick {
                if o.class != key.class {
                    continue;
                }
                let (ok, odyn) = self.hk[n];
                // (MUTANT `fwd2_same_key_skip`: the accesses of the same key are passed over too)
                if !kdyn && !odyn && (ok != kk || mutants::active("fwd2_same_key_skip")) {
                    continue;
                }
            }
            match alias(ir, o, key) {
                Alias::No => {}
                Alias::Must => {
                    let ignore = if o.store {
                        mutants::active("fwd_across_store")
                    } else {
                        mutants::active("cse_across_store")
                    };
                    if blocked && !ignore {
                        return None;
                    }
                    return Some((
                        n as u32 + 1,
                        if o.store {
                            Found::Store(o.val)
                        } else {
                            Found::Load(o.val)
                        },
                    ));
                }
                Alias::May => {
                    if o.store {
                        blocked = true;
                    }
                }
            }
        }
        None
    }
}

// ---- section 113C: the log with an index per key, and forwarding while recording -----------------------------------------

/// Section 113C (diagnostics of `RUSTYNAIL_JIT_PHASECTR`): recordings that forwarded while recording, then [`RecFwd::stats`] summed.
pub static RFWD_STATS: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// One indexed location: the latest access of it.
#[derive(Clone, Copy, Debug)]
struct IEnt {
    /// The exact part of the key (array: the table ref; hash: the node-vector ref; upvalue: the `UREF`).
    exact: Ref,
    /// Position in the log (index plus one).
    pos: u32,
    store: bool,
    val: Ref,
    /// The next location of the same group (index plus one; 0: none).
    next: u32,
}

/// The latest store of a set of stores and the latest one with another key than it: answers "the latest store whose key is not `k`".
#[derive(Clone, Copy, Debug, Default)]
struct Two {
    p1: u32,
    k1: Ref,
    p2: u32,
}

impl Two {
    #[inline]
    fn note(&mut self, k: Ref, pos: u32) {
        if self.p1 != 0 && self.k1 != k {
            self.p2 = self.p1;
        }
        self.p1 = pos;
        self.k1 = k;
    }

    /// The position of the latest store whose key is not `k` (0: none).
    #[inline]
    fn other(&self, k: Ref) -> u32 {
        if self.p1 != 0 && self.k1 != k {
            self.p1
        } else {
            self.p2
        }
    }
}

/// The locations that can only be the same location or provably different ones among themselves (array: one index normal form; hash: one
/// constant key; upvalues: all of them): the stores of the group by their exact key.
#[derive(Clone, Copy, Debug, Default)]
struct IGrp {
    head: u32,
    stores: Two,
}

/// What the index says about a key.
enum Idx {
    /// No access of this location is logged.
    None,
    /// The nearest access of it has a may-alias store behind it.
    Blocked,
    Hit(u32, Found),
}

/// Section 113C: [`MemLog`] with an index per key. A lookup is one hash probe: the latest access of the exact location (the nearest
/// must-alias access), then "is there a may-alias store behind it", answered from the latest stores per group ([`Two`]): no walk over
/// the log. The log itself is kept (lookups by a dynamic hash key and the guarded upvalue separation walk it; with a mutant active every
/// lookup does). `kill`: the accesses of the tables that may be a table allocated on the trace, forgotten when a key is inserted into
/// it (the recorder's barrier, see [`RecFwd`]).
#[derive(Clone, Debug, Default)]
pub struct MemIdx {
    /// The log (emission order).
    pub log: MemLog,
    groups: GMap,
    /// The group of the key of the last lookup (`class, a, b` of the access; the group, the exact part, the group's index or
    /// `u32::MAX`): the load that follows a missed lookup is logged without a second probe.
    memo: std::cell::Cell<(u8, Ref, Ref, (u8, Ref, i64), Ref, u32)>,
    gs: Vec<IGrp>,
    ents: Vec<IEnt>,
    /// Array stores by the base of their index normal form.
    arr: Two,
    /// The positions of the hash stores through an `HREFV`.
    dyn_stores: Vec<u32>,
    /// Section 126V (V3): per entry of `dyn_stores`, the constant key of the store (the key operand of its `NEWREF`; `NOREF`: a dynamic key, an
    /// `HREFV` store). A store of one constant key never aliases an `HREFK` access of another (constant keys are interned: one ref per key),
    /// so the lookups of `probe` and `newref_must` pass such stores over without the alias rule.
    dyn_keys: Vec<Ref>,
    /// Section 128V (S1): the entries of `dyn_stores` chained by their constant key, newest first (`dyn_head`: key -> index + 1 of the newest,
    /// `dyn_next[j]`: index + 1 of the next older one of the same key, 0: none; the dynamic-key stores (`NOREF`) chain from `dyn_nokey`). A
    /// lookup of an `HREFK` of key `k` walks the chain of `k` and the dynamic-key chain instead of every such store (the others pass by the
    /// rule of `dyn_keys`).
    dyn_head: GMap,
    dyn_next: Vec<u32>,
    dyn_nokey: u32,
    /// True if any entry in `dyn_stores` can alias a string `HREFK` (i.e. a `NEWREF`, constant-keyed entry, or `HREFV` with domain `0`/`1`).
    dyn_hrefk_any: bool,
    /// `(table, log length when a key was inserted into it)`.
    kills: Vec<(Ref, u32, Ref)>,
    /// The index is not used (a mutant is active: the alias rules may be mutated).
    linear: bool,
}

/// The groups of [`MemIdx`] by key: open addressing over a power-of-two table (a recording has a few dozen keys; the general hash map
/// cost more than the lookups it replaced).
#[derive(Clone, Debug, Default)]
struct GMap {
    /// `(class << 16 | ref, offset, group index)`; `u32::MAX`: free.
    tab: Vec<(u32, i64, u32)>,
    n: usize,
}

impl GMap {
    #[inline]
    fn slot(k: u32, o: i64, mask: usize) -> usize {
        ((u64::from(k).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ (o as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F))
            >> 32) as usize
            & mask
    }

    fn clear(&mut self) {
        if self.n != 0 {
            for s in &mut self.tab {
                s.2 = u32::MAX;
            }
            self.n = 0;
        }
    }

    #[inline]
    fn get(&self, g: &(u8, Ref, i64)) -> Option<u32> {
        if self.n == 0 {
            return None;
        }
        let k = u32::from(g.0) << 16 | u32::from(g.1);
        let mask = self.tab.len() - 1;
        let mut i = GMap::slot(k, g.2, mask);
        loop {
            let s = &self.tab[i];
            if s.2 == u32::MAX {
                return None;
            }
            if s.0 == k && s.1 == g.2 {
                return Some(s.2);
            }
            i = (i + 1) & mask;
        }
    }

    /// Sets the value of `g` (inserted or replaced).
    fn set(&mut self, g: (u8, Ref, i64), v: u32) {
        if self.n != 0 {
            let k = u32::from(g.0) << 16 | u32::from(g.1);
            let mask = self.tab.len() - 1;
            let mut i = GMap::slot(k, g.2, mask);
            loop {
                let s = &mut self.tab[i];
                if s.2 == u32::MAX {
                    break;
                }
                if s.0 == k && s.1 == g.2 {
                    s.2 = v;
                    return;
                }
                i = (i + 1) & mask;
            }
        }
        self.insert(g, v);
    }

    fn insert(&mut self, g: (u8, Ref, i64), gi: u32) {
        if (self.n + 1) * 2 > self.tab.len() {
            let cap = (self.tab.len() * 2).max(32);
            let old = std::mem::replace(&mut self.tab, vec![(0, 0, u32::MAX); cap]);
            for s in old {
                if s.2 != u32::MAX {
                    self.put(s);
                }
            }
        }
        self.put((u32::from(g.0) << 16 | u32::from(g.1), g.2, gi));
        self.n += 1;
    }

    fn put(&mut self, s: (u32, i64, u32)) {
        let mask = self.tab.len() - 1;
        let mut i = GMap::slot(s.0, s.1, mask);
        while self.tab[i].2 != u32::MAX {
            i = (i + 1) & mask;
        }
        self.tab[i] = s;
    }
}

/// The group and the exact part of an indexed key (`None`: a hash access through an `HREFV`, a header field).
#[inline]
/// Section 126V (V3): the constant key of a hash store that the index does not key ([`MemIdx::dyn_stores`]): the key operand of the `NEWREF`
/// whose node it writes, when that is a constant; `NOREF` for anything else.
fn dyn_store_key(ir: &TraceIr, op: &MemOp) -> Ref {
    if TraceIr::is_ins(op.a) {
        let h = ir.at(op.a);
        if h.op == TOp::Newref && TraceIr::is_const(h.b) {
            return h.b;
        }
    }
    NOREF
}

/// Section 126V (V3): the constant key of an `HREFK` access (`NOREF`: another access).
#[inline]
fn hrefk_key(ir: &TraceIr, op: &MemOp) -> Ref {
    if op.class == Class::Hash && TraceIr::is_ins(op.a) {
        let h = ir.at(op.a);
        if h.op == TOp::Hrefk && TraceIr::is_const(h.b) {
            return h.b;
        }
    }
    NOREF
}

fn ikey(ir: &TraceIr, op: &MemOp) -> Option<((u8, Ref, i64), Ref)> {
    match op.class {
        Class::Array => {
            let (b, o) = canon(ir, op.b);
            Some(((0, b, o), op.a))
        }
        Class::Upval => Some(((1, NOREF, 0), op.a)),
        Class::Hash => {
            let h = ir.at(op.a);
            (h.op == TOp::Hrefk).then_some(((2, h.b, 0), h.a))
        }
        Class::Hdr => None,
    }
}

/// The table an access goes to, as far as the IR says (the operand of the `FLOAD` under an `HREFK` / `HREFV`; `NOREF` for an upvalue).
#[inline]
fn table_root(ir: &TraceIr, op: &MemOp) -> Ref {
    match op.class {
        Class::Array => op.a,
        Class::Hash => hash_root(ir, ir.at(op.a)),
        _ => NOREF,
    }
}

/// The table of the hash address `h` (an `HREFK` / `HREFV` on the node vector of a table, or a `NEWREF` on the table). (Section 117: unlike
/// the public [`hash_table`] of section 111A.4, a node vector that is no `FLOAD` stands for itself, not `NOREF`.)
#[inline]
fn hash_root(ir: &TraceIr, h: &Ins) -> Ref {
    if h.op == TOp::Newref {
        h.a
    } else {
        fload_root(ir, h.a)
    }
}

/// May the table ref `root` be the table `t` that this trace allocated? It is `t`, or it was created after `esc`, the first instruction
/// that stored `t` somewhere (`NOREF`: none): a ref created before the allocation holds an older table, and one created while `t` was
/// in no memory cannot have been loaded from there.
#[inline]
fn may_be(root: Ref, t: Ref, esc: Ref) -> bool {
    root == t || (root > t && esc != NOREF && root > esc)
}

/// `r`, or the table of the header load `r`.
#[inline]
pub fn fload_root(ir: &TraceIr, r: Ref) -> Ref {
    if TraceIr::is_ins(r) && ir.at(r).op == TOp::Fload {
        ir.at(r).a
    } else {
        r
    }
}

impl MemIdx {
    /// An empty log.
    pub fn new() -> MemIdx {
        MemIdx {
            // (the mutant of the index itself runs on the index)
            linear: mutants::any_active() && !mutants::active("midx_group_store_ignored"),
            ..MemIdx::default()
        }
    }

    /// Section 117: the index is not used (every lookup walks the log, as [`MemLog`] does). The loop optimiser's copy sets it under `hdrbar`
    /// (section 111A.4), whose accesses through a `NEWREF` are `(table, key)` cells that the index does not key.
    pub fn set_linear(&mut self) {
        self.linear = true;
    }

    /// Resets the index for reuse across compiles (clears all entries and refreshes `linear`).
    pub fn reset_for_reuse(&mut self) {
        self.clear();
        self.linear = mutants::any_active() && !mutants::active("midx_group_store_ignored");
    }

    /// Forgets everything (an access that may write anywhere, a header barrier).
    pub fn clear(&mut self) {
        self.log.ops.clear();
        self.log.hk.clear();
        self.groups.clear();
        self.memo.set(Default::default());
        self.gs.clear();
        self.ents.clear();
        self.arr = Two::default();
        self.dyn_stores.clear();
        self.dyn_keys.clear();
        self.dyn_head.clear();
        self.dyn_next.clear();
        self.dyn_nokey = 0;
        self.dyn_hrefk_any = false;
        self.kills.clear();
    }

    /// Section 128V: notes the dynamic store at log position `pos` with constant key `k` (`NOREF`: a dynamic key).
    fn dyn_push(&mut self, pos: u32, k: Ref, blocks_hrefk: bool) {
        self.dyn_stores.push(pos);
        self.dyn_keys.push(k);
        if k == NOREF && !blocks_hrefk {
            // Non-string/non-numeric domain (`HREF_INT`, `HREF_OBJ(Tab/Func/Bool)`): never aliases a string `HREFK` or `NEWREF`.
            self.dyn_next.push(0);
            return;
        }
        self.dyn_hrefk_any = true;
        let j = self.dyn_stores.len() as u32;
        let g = (3u8, k, 0i64);
        let head = if k == NOREF {
            std::mem::replace(&mut self.dyn_nokey, j)
        } else {
            let h = self.dyn_head.get(&g).unwrap_or(0);
            self.dyn_head.set(g, j);
            h
        };
        self.dyn_next.push(head);
    }

    /// Section 128V: is there a dynamic store after log position `after` that may alias `key` (an `HREFK` access of constant key `kk`)? The
    /// chains of `kk` and of the dynamic keys, newest first; the answer of the scan over every dynamic store (the others never alias `key`).
    fn dyn_blocks(&self, ir: &TraceIr, key: &MemOp, kk: Ref, after: u32) -> bool {
        let heads = [
            self.dyn_head.get(&(3u8, kk, 0i64)).unwrap_or(0),
            self.dyn_nokey,
        ];
        for mut j in heads {
            while j != 0 {
                let p = self.dyn_stores[j as usize - 1];
                if p <= after {
                    break;
                }
                if alias(ir, &self.log.ops[p as usize - 1], key) != Alias::No {
                    return true;
                }
                j = self.dyn_next[j as usize - 1];
            }
        }
        false
    }

    /// Appends an access of `ir`.
    pub fn push_at(&mut self, ir: &TraceIr, op: MemOp) {
        if self.linear {
            self.log.push_at(ir, op);
            return;
        }
        // (the walk of the log is the rare path here: it does without the keys of `MemLog::push_at`)
        self.log.ops.push(op);
        let pos = self.log.ops.len() as u32;
        let m = self.memo.get();
        let (g, exact, found) = if m.0 == op.class as u8 + 1 && m.1 == op.a && m.2 == op.b {
            (m.3, m.4, (m.5 != u32::MAX).then_some(m.5))
        } else {
            let Some((g, exact)) = ikey(ir, &op) else {
                if op.store && op.class == Class::Hash {
                    let k = dyn_store_key(ir, &op);
                    let blocks_hrefk = k != NOREF || {
                        let h = ir.at(op.a);
                        h.op != TOp::Hrefv || hash_key_domain(ir, h) < 2
                    };
                    self.dyn_push(pos, k, blocks_hrefk);
                }
                return;
            };
            (g, exact, self.groups.get(&g))
        };
        self.memo.set(Default::default());
        let gi = match found {
            Some(gi) => gi as usize,
            None => {
                self.gs.push(IGrp::default());
                self.groups.insert(g, self.gs.len() as u32 - 1);
                self.gs.len() - 1
            }
        };
        if op.store {
            self.gs[gi].stores.note(exact, pos);
            if op.class == Class::Array {
                self.arr.note(g.1, pos);
            }
        }
        let mut e = self.gs[gi].head;
        while e != 0 {
            let x = &mut self.ents[e as usize - 1];
            if x.exact == exact {
                x.pos = pos;
                x.store = op.store;
                x.val = op.val;
                return;
            }
            e = x.next;
        }
        self.ents.push(IEnt {
            exact,
            pos,
            store: op.store,
            val: op.val,
            next: self.gs[gi].head,
        });
        self.gs[gi].head = self.ents.len() as u32;
    }

    /// [`MemLog::record_store`].
    pub fn record_store(&mut self, ir: &TraceIr, i: &Ins, val: Ref) {
        self.record_store_ex(ir, i, val, false);
    }

    /// Section 117: [`MemLog::record_store_ex`] (section 111A.4's `newref`). The index does not key an access through a `NEWREF`; a log that
    /// takes such accesses runs linear ([`MemIdx::set_linear`]), so that a lookup sees the `(table, key)` rule of `alias_raw`.
    pub fn record_store_ex(&mut self, ir: &TraceIr, i: &Ins, val: Ref, newref: bool) {
        match locate_ex(ir, i, newref) {
            Some(mut key) => {
                key.val = val;
                self.push_at(ir, key);
            }
            None => self.clear(),
        }
    }

    /// A key was inserted into the table `t`, which this trace allocated: every access so far of a table that may be `t` (`t` itself and
    /// every table ref created after `esc`, the first instruction that stored `t` somewhere; `NOREF`: none has) is forgotten as a value
    /// source (its stores still stand between older accesses and later loads).
    pub fn kill(&mut self, t: Ref, esc: Ref) {
        self.kills.push((t, self.log.ops.len() as u32, esc));
    }

    #[inline]
    fn alive(&self, ir: &TraceIr, key: &MemOp, pos: u32) -> bool {
        if self.kills.is_empty() {
            return true;
        }
        let root = table_root(ir, key);
        // (MUTANT `rfwd_kill_skip`: the accesses of a table that got a new key stay value sources)
        root == NOREF
            || self
                .kills
                .iter()
                .all(|&(t, at, esc)| pos > at || !may_be(root, t, esc))
            || mutants::active("rfwd_kill_skip")
    }

    fn probe(&self, ir: &TraceIr, key: &MemOp, g: (u8, Ref, i64), exact: Ref) -> Idx {
        let Some(gi) = self.groups.get(&g) else {
            self.memo
                .set((key.class as u8 + 1, key.a, key.b, g, exact, u32::MAX));
            return Idx::None;
        };
        self.memo
            .set((key.class as u8 + 1, key.a, key.b, g, exact, gi));
        let grp = &self.gs[gi as usize];
        let mut e = grp.head;
        let m = loop {
            if e == 0 {
                return Idx::None;
            }
            let x = &self.ents[e as usize - 1];
            if x.exact == exact {
                break *x;
            }
            e = x.next;
        };
        // a store of the same group to another exact location may alias (MUTANT `midx_group_store_ignored`: it is not looked at)
        if grp.stores.other(exact) > m.pos && !mutants::active("midx_group_store_ignored") {
            return Idx::Blocked;
        }
        match key.class {
            // an array store whose index has another base may alias
            Class::Array if self.arr.other(g.1) > m.pos => return Idx::Blocked,
            Class::Hash => {
                // a store through an `HREFV` or the node of a `NEWREF`: the alias rule (never the same location: another op)
                let kk = hrefk_key(ir, key);
                if kk != NOREF {
                    if self.dyn_blocks(ir, key, kk, m.pos) {
                        return Idx::Blocked;
                    }
                } else {
                    for &p in self.dyn_stores.iter().rev() {
                        if p <= m.pos {
                            break;
                        }
                        if alias(ir, &self.log.ops[p as usize - 1], key) != Alias::No {
                            return Idx::Blocked;
                        }
                    }
                }
            }
            _ => {}
        }
        Idx::Hit(
            m.pos,
            if m.store {
                Found::Store(m.val)
            } else {
                Found::Load(m.val)
            },
        )
    }

    /// Section 117: is a logged store through the node of a `NEWREF` a must-alias of the hash key `key`? (Section 111A.4's rule in `alias_raw`:
    /// a `NEWREF` cell is `(table, key)`.) The index keys no such store, so the lookup walks the log then.
    fn newref_must(&self, ir: &TraceIr, key: &MemOp) -> bool {
        if key.class != Class::Hash {
            return false;
        }
        let kk = hrefk_key(ir, key);
        let must = |p: u32| {
            let o = &self.log.ops[p as usize - 1];
            TraceIr::is_ins(o.a) && ir.at(o.a).op == TOp::Newref && alias(ir, o, key) == Alias::Must
        };
        if kk != NOREF && !mutants::any_active() {
            // (section 128V: the stores of the key's chain and of the dynamic-key chain; every other one has another constant key)
            let heads = [
                self.dyn_head.get(&(3u8, kk, 0i64)).unwrap_or(0),
                self.dyn_nokey,
            ];
            for mut j in heads {
                while j != 0 {
                    if must(self.dyn_stores[j as usize - 1]) {
                        return true;
                    }
                    j = self.dyn_next[j as usize - 1];
                }
            }
            return false;
        }
        key.class == Class::Hash
            && self.dyn_stores.iter().enumerate().any(|(j, &p)| {
                if kk != NOREF && self.dyn_keys[j] != NOREF && self.dyn_keys[j] != kk {
                    return false;
                }
                let o = &self.log.ops[p as usize - 1];
                TraceIr::is_ins(o.a)
                    && ir.at(o.a).op == TOp::Newref
                    && alias(ir, o, key) == Alias::Must
            })
    }

    /// [`MemLog::find`]: the nearest must-alias access with no may-alias store behind it.
    pub fn find(&self, ir: &TraceIr, key: &MemOp) -> Option<Found> {
        let hit = match (!self.linear)
            .then(|| ikey(ir, key))
            .flatten()
            .filter(|_| !self.newref_must(ir, key))
        {
            Some((g, exact)) => {
                let r = match self.probe(ir, key, g, exact) {
                    Idx::Hit(p, f) => Some((p, f)),
                    _ => None,
                };
                debug_assert!(
                    r == self.log.find_pos(ir, key) || mutants::any_active(),
                    "indexed lookup of {key:?}"
                );
                r
            }
            None => self.log.find_pos(ir, key),
        };
        hit.filter(|&(p, _)| self.alive(ir, key, p)).map(|x| x.1)
    }

    /// Section 136G: [`MemIdx::find`] of an access through an `HREFK` of the constant key `k` on the node vector `node`, while the log holds no
    /// store that the index does not key (`NEWREF` nodes, `HREFV`s) and no table was killed: the index probe alone (`newref_must` and `alive`
    /// have nothing to look at). `None`: not that case (the caller takes [`MemIdx::find`]).
    #[inline]
    pub fn find_hrefk(
        &self,
        ir: &TraceIr,
        key: &MemOp,
        k: Ref,
        node: Ref,
    ) -> Option<Option<Found>> {
        // (MUTANT `rfwd_hrefk_fast_dyn`: the fast path also runs on a log without index or with such stores logged; the debug check below
        // catches it)
        let mutant = mutants::active("rfwd_hrefk_fast_dyn");
        if ((self.linear || self.dyn_hrefk_any) && !mutant)
            || !self.kills.is_empty()
            || (!mutant && hash_key_domain(ir, ir.at(key.a)) != 1)
        {
            return None;
        }
        let r = match self.probe_hrefk(key, (2, k, 0), node) {
            Idx::Hit(_, f) => Some(f),
            _ => None,
        };
        debug_assert!(
            r == self.find(ir, key) || (mutants::any_active() && !mutant),
            "HREFK lookup of {key:?}"
        );
        Some(r)
    }

    /// Section 136G: [`MemIdx::probe`] of an `HREFK` access when no store the index does not key was logged (no `dyn_blocks` question).
    #[inline]
    fn probe_hrefk(&self, key: &MemOp, g: (u8, Ref, i64), exact: Ref) -> Idx {
        let Some(gi) = self.groups.get(&g) else {
            self.memo
                .set((key.class as u8 + 1, key.a, key.b, g, exact, u32::MAX));
            return Idx::None;
        };
        self.memo
            .set((key.class as u8 + 1, key.a, key.b, g, exact, gi));
        let grp = &self.gs[gi as usize];
        let mut e = grp.head;
        let m = loop {
            if e == 0 {
                return Idx::None;
            }
            let x = &self.ents[e as usize - 1];
            if x.exact == exact {
                break *x;
            }
            e = x.next;
        };
        if grp.stores.other(exact) > m.pos {
            return Idx::Blocked;
        }
        Idx::Hit(
            m.pos,
            if m.store {
                Found::Store(m.val)
            } else {
                Found::Load(m.val)
            },
        )
    }

    pub fn ops(&self) -> &[MemOp] {
        &self.log.ops
    }

    /// [`MemLog::find_sep`] (an upvalue or array load).
    pub fn find_sep(&self, ir: &TraceIr, key: &MemOp, sep: &mut Vec<(Ref, Ref)>) -> Option<Found> {
        if !self.linear {
            if let Some((g, exact)) = ikey(ir, key) {
                match self.probe(ir, key, g, exact) {
                    // (no may-alias store behind the access: the walk would ask for no guard)
                    Idx::Hit(_, f) => return Some(f),
                    Idx::None => return None,
                    Idx::Blocked => {}
                }
            }
        }
        self.log.find_sep(ir, key, sep)
    }
}

/// Section 113C: forwarding while recording (LuaJIT's `lj_opt_mem` at the emission of an instruction). The recorder's [`Builder`] asks
/// before it appends a load, a store, an `FLOAD`, a bounds guard or a dynamic-mask `HREFV`, with the rules of the loop optimiser's copy
/// (`opt_loop::Em::copy_one`); the side-trace pass that applied them to a finished recording is gone.
///
/// The copy gives up on a trace with an op that is not header-safe ([`header_safe_ins`]). Here such an op is a **barrier**: everything
/// known is forgotten (the log, the header loads, the bounds), and what is recorded behind it starts again. Two refinements, both of them
/// what the pass got from running behind allocation sinking (which removes the ops): `TNEW` is no barrier (the helper allocates without a
/// collector step, and a new table is no table that exists), and a key insertion (`NEWREF` / `TSET`) into a table allocated on this trace
/// forgets only the tables that may be that table: the table itself and every table ref created after it (a ref created before the
/// allocation holds an older table).
#[derive(Clone, Debug)]
pub struct RecFwd {
    /// The log.
    pub log: MemIdx,
    /// The last barrier (`NOREF`: none): nothing at or before it is a value source.
    pub bar: Ref,
    /// `(table, the insertion, the escape of the table)` of [`MemIdx::kill`], by IR ref.
    kills: Vec<(Ref, Ref, Ref)>,
    /// The tables of this trace that got a key: `(table, the last instruction looked at, the first one that stored the table somewhere or
    /// `NOREF`)`.
    fresh: Vec<(Ref, Ref, Ref)>,
    /// The key of the load that [`RecFwd::load`] just missed (`op`, address, location): [`RecFwd::appended`] logs it without locating it
    /// again.
    pend: Option<(TOp, Ref, MemOp)>,
    /// The latest plain header load per `(table, field, type)` since the barrier (the walk along the chain of all `FLOAD`s of a
    /// recording was the larger part of what forwarding cost the recorder).
    hdr: GMap,
    /// `ULT idx, bound` guards emitted since the barrier, as `(canon(idx), bound)`.
    bounds: Vec<((Ref, i64), Ref)>,
    /// `TrLimits::hdrlib` (with [`HDR_TNEXT`]).
    pub hdrlib: u32,
    /// `TrLimits::selfst`.
    pub selfst: bool,
    /// `TrLimits::uvsep`.
    pub uvsep: bool,
    /// Section 151A.1 (`TrLimits::fwdnil`): a `nil` value is forwarded to a must-alias load of type nil ([`forwardable_n`]).
    pub fwdnil: bool,
    /// Loads forwarded from a store / merged with a load / self stores dropped / `HSTORE` checks dropped / header loads merged.
    pub stats: [u32; 5],
    /// Section 114C (`rec2`): bumped whenever a header load may stop being a value source (a barrier, a key insertion into a table of
    /// the trace): a fact the recorder memoised about header loads holds while the epoch is the one it was noted in.
    pub epoch: u32,
    /// Section 136Q (`cspeed` lever `FWDCH`): lookups walk the store and load chains of the IR (LuaJIT's `fwd_ahload`), not the index.
    pub chain: bool,
    /// Section 136Q: the log (the index) is kept: without `chain`, and with it in debug builds, where it is the oracle of every chain lookup.
    keep_log: bool,
    /// Section 136Q: the newest ref at or below which no access is a value source (the barrier, or a store that could not be located: the
    /// log was emptied there).
    lfloor: Ref,
    /// Section 136Q: one bit per key ref (mod 64) of the `NEWREF`s appended since [`RecFwd::lfloor`] (a filter: a clear bit says none).
    nr_keys: u64,
}

impl RecFwd {
    /// The state of a new recording.
    pub fn new(hdrlib: u32, selfst: bool, uvsep: bool) -> RecFwd {
        RecFwd {
            log: MemIdx::new(),
            bar: NOREF,
            kills: Vec::new(),
            fresh: Vec::new(),
            hdr: GMap::default(),
            pend: None,
            bounds: Vec::new(),
            hdrlib,
            selfst,
            uvsep,
            fwdnil: false,
            stats: [0; 5],
            epoch: 0,
            chain: false,
            keep_log: true,
            lfloor: NOREF,
            nr_keys: 0,
        }
    }

    /// Section 136Q: lookups by the IR's chains (`on`; MUTANT `fwdchain_may_ignored` forces them on), the index only as the debug oracle. With
    /// another mutant active the index answers (its own mutants and the alias mutants are measured there).
    pub fn set_chain(&mut self, on: bool) {
        self.chain = (on && !mutants::any_active())
            || mutants::active("fwdchain_may_ignored")
            || mutants::active("recfast_fresh_hload_newref")
            || mutants::active("recfast_fresh_hload_any");
        self.keep_log = !self.chain || cfg!(debug_assertions);
    }

    /// Section 204BM (`recfast` bit 32): is the typed `HLOAD` of the `HREFK` `hr`, which is the newest instruction of `ir`, certain to be appended as it
    /// is, with no forwarding and no CSE hit? The lookup of [`RecFwd::load`] (chains on) walks the stores newer than `hr` and the loads newer than `hr`
    /// (none: `hr` is the newest instruction), and looks below `hr` only for a `NEWREF` of the same table and key (`nr_keys`: a clear bit says none);
    /// the CSE chain of `HLOAD` has no member above its operand `hr`. `lfloor < hr`: `hr` itself is no barrier. (With the log kept, in debug builds, the
    /// append logs the access without the `pend` key: `locate` gives the same key.)
    #[inline]
    pub fn fresh_hload_ok(&self, ir: &TraceIr, hr: Ref, cse: bool) -> bool {
        self.chain
            && cse
            && TraceIr::is_ins(hr)
            && (usize::from(hr - REF_BIAS) + 1 == ir.ins.len()
                || mutants::active("recfast_fresh_hload_any"))
            && self.lfloor < hr
            && {
                let h = ir.at(hr);
                h.op == TOp::Hrefk
                    && TraceIr::is_const(h.b)
                    && (self.nr_keys & (1u64 << (h.b & 63)) == 0
                        || mutants::active("recfast_fresh_hload_newref"))
            }
            && (!mutants::any_active()
                || mutants::active("recfast_fresh_hload_newref")
                || mutants::active("recfast_fresh_hload_any"))
    }

    /// Section 114C: makes `self` the state of a new recording, as [`RecFwd::new`] builds it, in the containers it has (the recorder keeps one
    /// for the next recording).
    pub fn renew(&mut self, hdrlib: u32, selfst: bool, uvsep: bool) {
        self.log.clear();
        self.log.linear = mutants::any_active() && !mutants::active("midx_group_store_ignored");
        self.bar = NOREF;
        self.kills.clear();
        self.fresh.clear();
        self.hdr.clear();
        self.pend = None;
        self.bounds.clear();
        self.hdrlib = hdrlib;
        self.selfst = selfst;
        self.uvsep = uvsep;
        self.fwdnil = false;
        self.stats = [0; 5];
        self.epoch = 0;
        self.lfloor = NOREF;
        self.nr_keys = 0;
    }

    /// The newest ref that is no value source for a fact about the table `root` (a header load, a dynamic-mask `HREFV`): the barrier, or a
    /// later key insertion into a table that may be `root`.
    #[inline]
    pub fn floor(&self, root: Ref) -> Ref {
        let mut f = self.bar;
        for &(t, at, esc) in &self.kills {
            if may_be(root, t, esc) && at > f && !mutants::active("rfwd_kill_skip") {
                f = at;
            }
        }
        f
    }

    /// The header load of `field` of `tab` with type `t` that is still a value source (behind the barrier and the key insertions into
    /// the tables that may be `tab`).
    #[inline]
    pub fn hdr_get(&self, tab: Ref, field: Ref, t: Ty) -> Option<Ref> {
        let r = self.hdr.get(&(t as u8, tab, i64::from(field)))? as Ref;
        (r > self.floor(tab)).then_some(r)
    }

    /// Notes the header load `r`.
    #[inline]
    pub fn hdr_put(&mut self, tab: Ref, field: Ref, t: Ty, r: Ref) {
        self.hdr.set((t as u8, tab, i64::from(field)), u32::from(r));
    }

    /// The first instruction before `upto` that stores the table `t` (allocated on this trace) somewhere: as the value of a store, as a
    /// key or value of a `TSET`, as an operand of a library call other than the table of `SETMT`; any other use that is not a known read
    /// of the table counts too. `NOREF`: none so far (MUTANT `rfwd_escape_never`: never).
    fn escape_of(&mut self, ir: &TraceIr, t: Ref, upto: Ref) -> Ref {
        let k = match self.fresh.iter().position(|f| f.0 == t) {
            Some(k) => k,
            None => {
                self.fresh.push((t, t, NOREF));
                self.fresh.len() - 1
            }
        };
        let (_, done, mut esc) = self.fresh[k];
        if esc == NOREF && !mutants::active("rfwd_escape_never") {
            for x in usize::from(done - REF_BIAS) + 1..usize::from(upto - REF_BIAS) {
                let i = &ir.ins[x];
                let (ra, rb) = i.op.ref_operands();
                let (ua, ub, uc) = (ra && i.a == t, rb && i.b == t, i.third() == Some(t));
                if !(ua || ub || uc) {
                    continue;
                }
                let reads = match i.op {
                    TOp::Fload | TOp::Tlen | TOp::Eq | TOp::Ne | TOp::Eqref | TOp::Newref => true,
                    TOp::Tset | TOp::Tbar => !ub && !uc,
                    TOp::Lib => i.aux & 0xFF == lib::SETMT && !ub && !uc,
                    _ => false,
                };
                if !reads {
                    esc = REF_BIAS + x as Ref;
                    break;
                }
            }
        }
        self.fresh[k] = (t, upto - 1, esc);
        esc
    }

    /// The instruction `ins` was appended as `r`: a barrier forgets, a memory access is logged.
    #[inline(never)]
    pub fn appended(&mut self, ir: &TraceIr, ins: &Ins, r: Ref) {
        self.appended_in(ir, ins, r);
        if ins.op == TOp::Newref {
            self.nr_keys |= 1u64 << (ins.b & 63);
        }
    }

    fn appended_in(&mut self, ir: &TraceIr, ins: &Ins, r: Ref) {
        match ins.op {
            TOp::Aload | TOp::Uload | TOp::Hload => {
                if self.keep_log {
                    let key = match self.pend.take() {
                        Some((op, a, k)) if op == ins.op && a == ins.a => Some(k),
                        _ => locate(ir, ins),
                    };
                    if let Some(mut key) = key {
                        key.val = r;
                        self.log.push_at(ir, key);
                    }
                }
            }
            // a store through the node of a `NEWREF`: the value of that key of that table (a location like one of an `HREFV`: it may be
            // the location of the same key of another table ref, and no other)
            TOp::Hstore if TraceIr::is_ins(ins.a) && ir.at(ins.a).op == TOp::Newref => {
                if self.keep_log {
                    self.log.push_at(
                        ir,
                        MemOp {
                            class: Class::Hash,
                            store: true,
                            a: ins.a,
                            b: NOREF,
                            val: ins.b,
                            tid: 0,
                        },
                    );
                }
            }
            TOp::Astore | TOp::Ustore | TOp::Hstore => {
                if self.keep_log {
                    self.log.record_store(ir, ins, ins.b);
                }
                // (section 136Q: a store that cannot be located empties the log: the chain lookups stop there)
                if self.chain && locate(ir, ins).is_none() {
                    self.lfloor = r;
                    self.nr_keys = 0;
                }
            }
            TOp::Tnew => {}
            _ if header_safe_ins(ins, self.hdrlib) => {}
            // (MUTANT `rfwd_no_barrier`: an op that may change a header or run code forgets nothing; `hdrcse_no_barrier`, the mutant of the
            // recorder's own header-load cache of section 76.11, which this replaces: the same)
            _ if mutants::active("rfwd_no_barrier") || mutants::active("hdrcse_no_barrier") => {}
            // (`SETMT` of the new table changes one header field of it, a table `TLEN` its length hint)
            TOp::Newref | TOp::Tset | TOp::Lib | TOp::Tlen
                if (ins.op != TOp::Lib || ins.aux & 0xFF == lib::SETMT)
                    && TraceIr::is_ins(ins.a)
                    && ir.at(ins.a).op == TOp::Tnew =>
            {
                let esc = self.escape_of(ir, ins.a, r);
                self.epoch = self.epoch.wrapping_add(1);
                self.kills.push((ins.a, r, esc));
                if self.keep_log {
                    self.log.kill(ins.a, esc);
                }
            }
            _ => {
                self.epoch = self.epoch.wrapping_add(1);
                self.bar = r;
                self.lfloor = r;
                self.nr_keys = 0;
                self.log.clear();
                self.kills.clear();
                self.fresh.clear();
                self.hdr.clear();
                self.bounds.clear();
            }
        }
    }

    /// Is the bounds guard `ULT a, b` covered by an earlier one? (Else it is noted: the caller emits it.)
    pub fn bounds_known(&mut self, ir: &TraceIr, a: Ref, b: Ref) -> bool {
        let bd = if mutants::active("bounds_key_no_bound") {
            NOREF
        } else {
            b
        };
        let k = (canon(ir, a), bd);
        if self.bounds.contains(&k) {
            return true;
        }
        self.bounds.push(k);
        false
    }

    /// The value of the load `i` (not appended yet) if an earlier store or load gives it (`Em::copy_one`, the load rules).
    pub fn load(&mut self, ir: &mut TraceIr, i: &Ins, heads: &[Ref], cse: bool) -> Option<Ref> {
        if !self.chain && i.op == TOp::Hload && TraceIr::is_ins(i.a) {
            // (section 136G: a load through an `HREFK`, the field read, by the index probe alone when nothing else can answer; section 139:
            // only on the index path, with 136Q's chain lookups (the shipped default) the walk to the `HREFK` answers and the index may be empty)
            let h = *ir.at(i.a);
            if h.op == TOp::Hrefk {
                let key = MemOp {
                    class: Class::Hash,
                    store: false,
                    a: i.a,
                    b: NOREF,
                    val: NOREF,
                    tid: 0,
                };
                if let Some(found) = self.log.find_hrefk(ir, &key, h.b, h.a) {
                    let r = found.and_then(|f| self.load_found(ir, i, f));
                    if r.is_none() {
                        self.pend = Some((i.op, i.a, key));
                    }
                    return r;
                }
            }
        }
        let key = locate(ir, i)?;
        let r = self.load_at(ir, i, &key, heads, cse);
        if r.is_none() && self.keep_log {
            self.pend = Some((i.op, i.a, key));
        }
        r
    }

    /// Section 136Q: [`MemIdx::find`] by the IR's chains when [`RecFwd::chain`] is on (debug builds compare with the index).
    fn find(&self, ir: &TraceIr, key: &MemOp, heads: &[Ref], cse: bool) -> Option<Found> {
        if !self.chain {
            return self.log.find(ir, key);
        }
        let r = self
            .find_chain(ir, key, heads, cse)
            .filter(|&(p, _)| self.alive_ref(ir, key, p))
            .map(|x| x.1);
        debug_assert!(
            !self.keep_log || mutants::any_active() || r == self.log.find(ir, key),
            "chain lookup of {key:?}: {r:?}, the index: {:?} (floor {})",
            self.log.find(ir, key),
            self.lfloor
        );
        r
    }

    /// Section 136Q: [`MemIdx::find_sep`] by the IR's chains when [`RecFwd::chain`] is on.
    fn find_sep(
        &self,
        ir: &TraceIr,
        key: &MemOp,
        sep: &mut Vec<(Ref, Ref)>,
        heads: &[Ref],
    ) -> Option<Found> {
        if !self.chain {
            return self.log.find_sep(ir, key, sep);
        }
        let r = self.find_sep_chain(ir, key, sep, heads);
        debug_assert!(
            !self.keep_log || mutants::any_active() || {
                let mut s2 = Vec::new();
                let r2 = self.log.find_sep(ir, key, &mut s2);
                // (the index answers `None` without pairs where the walk may collect some: the caller drops a result with pairs)
                (if sep.is_empty() { r } else { None }) == (if s2.is_empty() { r2 } else { None })
            },
            "chain separation lookup of {key:?}"
        );
        r
    }

    /// Section 136Q: the nearest logged access of `key`'s class that must-aliases it with no may-alias store behind it, as `(its ref, what it
    /// gives)` ([`MemLog::find_pos`] with refs for positions). LuaJIT's `fwd_ahload`: the class's stores newest first until the first one that
    /// may alias (`Must`: the candidate; `May`: the limit), then its loads newer than that store; both walks stop at the oldest ref a must-alias
    /// access can have ([`must_floor`]: an access older than it may alias but never must, so it cannot be the answer, and a may-alias store
    /// older than every candidate blocks nothing). An `HREFK` key is walked down to the `HREFK` itself first (with CSE every access of the same
    /// node and key goes through it), and below it only when a `NEWREF` of the same table and key lies there (a constructor's store of the field,
    /// the one must-alias access older than the `HREFK`).
    fn find_chain(
        &self,
        ir: &TraceIr,
        key: &MemOp,
        heads: &[Ref],
        cse: bool,
    ) -> Option<(Ref, Found)> {
        let (sop, lop) = class_ops(key.class)?;
        let low = self.lfloor.max(must_floor(ir, key));
        if cse && key.class == Class::Hash && ir.at(key.a).op == TOp::Hrefk && key.a > low {
            let (r, blocked) = self.walk(ir, key, heads, sop, lop, key.a, key.a);
            if r.is_some() || blocked || !self.newref_below(ir, key, heads, key.a, low) {
                return r;
            }
            // (below the `HREFK` only the stores: no load older than it goes through an address of its node and key)
            return self.walk(ir, key, heads, sop, lop, low, key.a).0;
        }
        self.walk(ir, key, heads, sop, lop, low, low).0
    }

    /// Section 136Q: [`RecFwd::find_chain`]'s walk over the accesses newer than `stop`; `true`: a may-alias store was met (nothing older can be
    /// the answer).
    #[allow(clippy::too_many_arguments)]
    fn walk(
        &self,
        ir: &TraceIr,
        key: &MemOp,
        heads: &[Ref],
        sop: TOp,
        lop: TOp,
        stop: Ref,
        lstop: Ref,
    ) -> (Option<(Ref, Found)>, bool) {
        let mut lim = stop;
        let mut cand = None;
        let mut blocked = false;
        // (an `HREFK` key: the accesses through an `HREFK` or `HREFV` are classified by `alias_raw`'s rules for that pair without the rest of
        // them; through a `NEWREF` of another constant key: no; a `NEWREF` of the same key goes through the rule)
        let kk = hrefk_key(ir, key);
        let node = ir.at(key.a).a;
        let mut s = heads[sop as usize];
        while s > stop {
            let si = ir.at(s);
            let quick = if kk != NOREF && TraceIr::is_ins(si.a) {
                let ai = ir.at(si.a);
                match ai.op {
                    TOp::Hrefk if TraceIr::is_const(ai.b) => Some(if ai.b != kk {
                        Alias::No
                    } else if si.a == key.a || ai.a == node {
                        Alias::Must
                    } else {
                        Alias::May
                    }),
                    TOp::Hrefv | TOp::Newref if TraceIr::is_const(ai.b) && ai.b != kk => {
                        Some(Alias::No)
                    }
                    TOp::Hrefv if href_key_disjoint(ir, ai, ir.at(key.a)) => Some(Alias::No),
                    TOp::Hrefv => Some(Alias::May),
                    _ => None,
                }
            } else {
                None
            };
            let found = match quick {
                Some(a) => Some((a, si.b)),
                None => logged(ir, s).map(|o| (alias(ir, &o, key), o.val)),
            };
            if let Some((a, val)) = found {
                match a {
                    Alias::No => {}
                    Alias::Must => {
                        cand = Some((s, Found::Store(val)));
                        lim = s;
                        break;
                    }
                    Alias::May => {
                        // (MUTANT `fwdchain_may_ignored`: a may-alias store does not stop the walk)
                        if !mutants::active("fwdchain_may_ignored") {
                            lim = s;
                            blocked = true;
                            break;
                        }
                    }
                }
            }
            s = si.prev;
        }
        let mut l = heads[lop as usize];
        let lim = lim.max(lstop);
        while l > lim {
            let li = ir.at(l);
            // (an upvalue load through the same `UREF`: must; through another: may, passed over)
            if key.class == Class::Upval && TraceIr::is_ins(li.a) && ir.at(li.a).op == TOp::Uref {
                if li.a == key.a {
                    return (Some((l, Found::Load(l))), false);
                }
                l = li.prev;
                continue;
            }
            if kk != NOREF {
                // (a load through the very `HREFK`, or through an `HREFK` of the same key on the same node vector: must; any other load never
                // must-aliases an `HREFK` access (another key or node, an `HREFV`, a `NEWREF` (not logged)), so it is passed over)
                if li.a == key.a
                    || (TraceIr::is_ins(li.a) && {
                        let ai = ir.at(li.a);
                        ai.op == TOp::Hrefk && ai.b == kk && ai.a == node
                    })
                {
                    return (Some((l, Found::Load(l))), false);
                }
                l = li.prev;
                continue;
            }
            if let Some(o) = logged(ir, l) {
                if alias(ir, &o, key) == Alias::Must {
                    return (Some((l, Found::Load(l))), false);
                }
            }
            l = ir.at(l).prev;
        }
        (cand, blocked)
    }

    /// Section 136Q: is there a `NEWREF` of the table and constant key of the `HREFK` access `key` between `low` and `upto`?
    fn newref_below(&self, ir: &TraceIr, key: &MemOp, heads: &[Ref], upto: Ref, low: Ref) -> bool {
        let h = ir.at(key.a);
        if self.nr_keys & (1u64 << (h.b & 63)) == 0 {
            return false;
        }
        let t = hash_table(ir, h);
        let mut n = heads[TOp::Newref as usize];
        // (a `NEWREF` at the floor counts: when it is the barrier itself, the store into its node lies above it)
        while n >= low && n != NOREF {
            if n < upto {
                let ni = ir.at(n);
                if ni.b == h.b && (ni.a == t || t == NOREF) {
                    return true;
                }
            }
            n = ir.at(n).prev;
        }
        false
    }

    /// Section 136Q: [`MemLog::find_sep`] over the class's two chains merged newest first.
    fn find_sep_chain(
        &self,
        ir: &TraceIr,
        key: &MemOp,
        sep: &mut Vec<(Ref, Ref)>,
        heads: &[Ref],
    ) -> Option<Found> {
        let (sop, lop) = class_ops(key.class)?;
        let (mut s, mut l) = (heads[sop as usize], heads[lop as usize]);
        let low = self.lfloor.max(must_floor(ir, key));
        let mut blocked = false;
        loop {
            let r = s.max(l);
            if r <= low {
                return None;
            }
            if r == s {
                s = ir.at(s).prev;
            } else {
                l = ir.at(l).prev;
            }
            let Some(o) = logged(ir, r) else {
                continue;
            };
            match alias(ir, &o, key) {
                Alias::No => {}
                Alias::Must => {
                    if blocked {
                        return None;
                    }
                    return Some(if o.store {
                        Found::Store(o.val)
                    } else {
                        Found::Load(o.val)
                    });
                }
                Alias::May => {
                    if !o.store {
                        continue;
                    }
                    if (o.class == Class::Upval
                        && key.class == Class::Upval
                        && uv_distinct(ir, o.a, key.a))
                        || tab_distinct(ir, &o, key)
                    {
                        let pair = if o.a < key.a {
                            (o.a, key.a)
                        } else {
                            (key.a, o.a)
                        };
                        if !sep.contains(&pair) {
                            if sep.len() >= SEP_MAX {
                                return None;
                            }
                            sep.push(pair);
                        }
                    } else {
                        blocked = true;
                    }
                }
            }
        }
    }

    /// Section 136Q: [`MemIdx::alive`] with the ref of the access for its log position (an access is logged when it is appended, so its ref
    /// orders it against the key insertions as its position does).
    #[inline]
    fn alive_ref(&self, ir: &TraceIr, key: &MemOp, pos: Ref) -> bool {
        if self.kills.is_empty() {
            return true;
        }
        let root = table_root(ir, key);
        root == NOREF
            || self
                .kills
                .iter()
                .all(|&(t, at, esc)| pos > at || !may_be(root, t, esc))
            || mutants::active("rfwd_kill_skip")
    }

    fn load_at(
        &mut self,
        ir: &mut TraceIr,
        i: &Ins,
        key: &MemOp,
        heads: &[Ref],
        cse: bool,
    ) -> Option<Ref> {
        let mut sep: Vec<(Ref, Ref)> = Vec::new();
        let found = if self.uvsep && i.op == TOp::Uload && i.flags & F_GUARD != 0 {
            self.find_sep(ir, key, &mut sep, heads)
        } else {
            self.find(ir, key, heads, cse)
        };
        if !sep.is_empty() {
            // (the `NE` guards of a separated forward need the load's snapshot: the load stays)
            return None;
        }
        self.load_found(ir, i, found?)
    }

    /// The load rules of [`RecFwd::load_at`] for what the log found.
    fn load_found(&mut self, ir: &mut TraceIr, i: &Ins, found: Found) -> Option<Ref> {
        let bits = if i.op == TOp::Hload {
            aux_bits(i.aux)
        } else {
            0
        };
        let dynv = |ir: &TraceIr, v: Ref| TraceIr::is_ins(v) && ir.at(v).flags & F_DYN != 0;
        match found {
            Found::Store(v)
                if bits & HLOAD_KIND != 0 || (bits & HLOAD_WIDEN == 0 && dynv(ir, v)) =>
            {
                None
            }
            Found::Store(v)
                if bits & HLOAD_WIDEN != 0 && (dynv(ir, v) || ir.ty_of(v) == Ty::Num) =>
            {
                self.stats[0] += 1;
                Some(v)
            }
            Found::Store(_) if bits & HLOAD_WIDEN != 0 => None,
            Found::Store(v) => {
                if forwardable_n(ir.ty_of(v), i.t, self.fwdnil) {
                    self.stats[0] += 1;
                    if i.flags & F_OBS != 0 && TraceIr::is_ins(v) {
                        ir.ins[usize::from(v - REF_BIAS)].flags |= F_OBS;
                    }
                    Some(v)
                } else {
                    None
                }
            }
            Found::Load(l) => {
                let li = *ir.at(l);
                let typed = li.flags & F_GUARD != 0 && aux_bits(li.aux) & 1 != 0;
                let wk = HLOAD_WIDEN | HLOAD_KIND;
                let lbits = if li.op == TOp::Hload {
                    aux_bits(li.aux) & wk
                } else {
                    0
                };
                let same_w = (lbits ^ (bits & wk)) == 0;
                if bits & HLOAD_KIND != 0 && lbits == HLOAD_KIND {
                    self.stats[1] += 1;
                    Some(l)
                } else if bits & HLOAD_WIDEN != 0 && lbits == HLOAD_KIND {
                    // (the widened load the recorder put right in front of the kind load)
                    let p = l - 1;
                    (l > REF_BIAS
                        && ir.at(p).op == TOp::Hload
                        && ir.at(p).a == li.a
                        && aux_bits(ir.at(p).aux) & HLOAD_WIDEN != 0)
                        .then(|| {
                            self.stats[1] += 1;
                            p
                        })
                } else if bits & HLOAD_KIND != 0 && !same_w {
                    None
                } else if typed && li.t == i.t && same_w {
                    self.stats[1] += 1;
                    ir.ins[usize::from(l - REF_BIAS)].flags |= i.flags & F_OBS;
                    Some(l)
                } else {
                    None
                }
            }
        }
    }

    /// Does the array store `i` (not appended yet) write the value the element holds (`selfst`)?
    pub fn self_store(&mut self, ir: &TraceIr, i: &Ins, heads: &[Ref], cse: bool) -> bool {
        if !self.selfst || i.op != TOp::Astore {
            return false;
        }
        let Some(key) = locate(ir, i) else {
            return false;
        };
        let same = self.find(ir, &key, heads, cse);
        let hit = matches!(same, Some(Found::Load(v) | Found::Store(v)) if v == i.b || mutants::active("selfst_any_value"));
        if hit {
            self.stats[2] += 1;
        }
        hit
    }

    /// Is the old value of the checked `HSTORE` `i` (not appended yet) known to be non-nil?
    pub fn hstore_known(&mut self, ir: &TraceIr, i: &Ins, heads: &[Ref], cse: bool) -> bool {
        let Some(key) = locate(ir, i) else {
            return false;
        };
        let known = match self.find(ir, &key, heads, cse) {
            Some(Found::Store(v)) => {
                ir.ty_of(v) != Ty::Nil || mutants::active("hstore_known_nonnil_wrong")
            }
            Some(Found::Load(l)) => {
                let li = *ir.at(l);
                (li.flags & F_GUARD != 0 && aux_bits(li.aux) & 1 != 0 && li.t != Ty::Nil)
                    || mutants::active("hstore_known_nonnil_wrong")
            }
            None => false,
        } || mutants::active("hstore_oldcheck_dropped");
        if known {
            self.stats[3] += 1;
        }
        known
    }
}

/// Section 136Q: no access older than this ref must-aliases `key` (it may alias, but then it is not the answer of a lookup, and a may-alias
/// store older than every must-alias access blocks nothing): an upvalue access goes through the same `UREF`, an array access through an `AREF`
/// of the same table (or base) ref, a hash access through an address on the same node vector or a `NEWREF` on the same table (`alias_raw`).
#[inline]
fn must_floor(ir: &TraceIr, key: &MemOp) -> Ref {
    if mutants::active("hdrbar_newref_any_table") {
        return NOREF;
    }
    match key.class {
        Class::Upval | Class::Array => key.a,
        Class::Hash => {
            let h = ir.at(key.a);
            if h.op == TOp::Hrefk && hash_table(ir, h) != NOREF {
                hash_table(ir, h)
            } else if h.op == TOp::Hrefv {
                h.a
            } else {
                hash_root(ir, h).min(h.a)
            }
        }
        Class::Hdr => NOREF,
    }
}

/// Section 136Q: the store and load op of a memory class (`None`: the header class, which the chains do not serve).
#[inline]
fn class_ops(c: Class) -> Option<(TOp, TOp)> {
    match c {
        Class::Array => Some((TOp::Astore, TOp::Aload)),
        Class::Upval => Some((TOp::Ustore, TOp::Uload)),
        Class::Hash => Some((TOp::Hstore, TOp::Hload)),
        Class::Hdr => None,
    }
}

/// Section 136Q: the log entry [`RecFwd::appended`] made of the load or store `r` (`None`: it logged none; for a store, one that could not be
/// located emptied the log and lies at or below [`RecFwd::lfloor`]).
#[inline]
fn logged(ir: &TraceIr, r: Ref) -> Option<MemOp> {
    let i = ir.at(r);
    match i.op {
        TOp::Aload | TOp::Uload | TOp::Hload => locate(ir, i).map(|mut k| {
            k.val = r;
            k
        }),
        TOp::Hstore if TraceIr::is_ins(i.a) && ir.at(i.a).op == TOp::Newref => Some(MemOp {
            class: Class::Hash,
            store: true,
            a: i.a,
            b: NOREF,
            val: i.b,
            tid: 0,
        }),
        _ => locate(ir, i).map(|mut k| {
            k.val = i.b;
            k
        }),
    }
}

/// May a value of type `t` be forwarded to a load that speculated `want`? (Same type, not `nil`: TR13.8.)
pub fn forwardable(have: Ty, want: Ty) -> bool {
    forwardable_n(have, want, false)
}

/// Section 151A.1 (`fwdnil`): [`forwardable`], and with `fwdnil` a `nil` value too. The nil load that the forwarded one replaces was recorded
/// behind its own metatable guard (`Rec::meta_guard` / the `ALOAD` metatable guard: separate instructions that stay, are CSE'd and hoisted
/// by the loop optimiser), and its type guard (`nil`) is what the store just established; so the replaced load computes the nil the
/// store wrote. MUTANT `fwdnil_any_type`: a nil store is forwarded to a load of any type (the type guard that would exit is dropped).
pub fn forwardable_n(have: Ty, want: Ty, fwdnil: bool) -> bool {
    if mutants::active("fwdnil_any_type") {
        return have == Ty::Nil;
    }
    have == want && (have != Ty::Nil || fwdnil)
}

/// Section 151A.2 (`dse`): the stores of `ir` that a later store to the same address overwrites before anything can observe them. One forward
/// walk keeps the unguarded `ASTORE` / `HSTORE`s that no instruction since has been able to observe (`pending`). An instruction ends the window
/// of every pending store unless it is *transparent*: it has no `F_GUARD` (so no exit and no snapshot: an exit would show the interpreter the
/// first store), it is not a call / allocation / loop marker (the whitelist of [`dse_transparent`]), and, if it is a load, it provably cannot
/// alias the store (`alias == No`). A later unguarded store with `alias == Must` kills the pending one (its address is written again with a whole
/// value; the assembler derives its known-tag facts from the instructions that remain). MUTANTS: `dse_guard_ignored` (a guard does not end the
/// window), `dse_load_alias_ignored` (a load never ends it), `dse_may_as_must` (a may-alias store kills), `dse_guarded_store_kills` (a guarded
/// Returns dead store/barrier flags only if the trace contains a store and at least one store is dead.
pub fn dse_dead_stores_opt(ir: &TraceIr) -> Option<Vec<bool>> {
    if !ir
        .ins
        .iter()
        .any(|i| matches!(i.op, TOp::Astore | TOp::Hstore | TOp::Ustore))
    {
        return None;
    }
    let dead = dse_dead_stores(ir);
    dead.iter().any(|&d| d).then_some(dead)
}

/// later store kills: its exit shows the first store).
pub fn dse_dead_stores(ir: &TraceIr) -> Vec<bool> {
    let n = ir.ins.len();
    let mut dead = vec![false; n];
    let mut pending: Vec<(usize, MemOp)> = Vec::new();
    for (x, i) in ir.ins.iter().enumerate() {
        let guard = i.flags & F_GUARD != 0 && !mutants::active("dse_guard_ignored");
        match i.op {
            TOp::Astore | TOp::Hstore | TOp::Ustore => {
                let loc = if guard && !mutants::active("dse_guarded_store_kills") {
                    None
                } else {
                    locate(ir, i)
                };
                let Some(loc) = loc else {
                    pending.clear();
                    continue;
                };
                pending.retain(|(px, p)| {
                    let a = alias(ir, p, &loc);
                    if a == Alias::Must || (a == Alias::May && mutants::active("dse_may_as_must")) {
                        dead[*px] = true;
                        // Kill an orphan write barrier immediately following a dead store of the same value.
                        if *px + 1 < n
                            && ir.ins[*px + 1].op == TOp::Tbar
                            && ir.ins[*px + 1].b == ir.ins[*px].b
                        {
                            dead[*px + 1] = true;
                        }
                        false
                    } else {
                        true
                    }
                });
                if i.flags & F_GUARD == 0 {
                    pending.push((x, loc));
                } else {
                    pending.clear();
                }
            }
            TOp::Aload | TOp::Hload | TOp::Uload if !guard => match locate(ir, i) {
                Some(l) => {
                    if !mutants::active("dse_load_alias_ignored") {
                        pending.retain(|(_, p)| alias(ir, p, &l) == Alias::No);
                    }
                }
                None => pending.clear(),
            },
            _ if !guard && dse_transparent(i) => {}
            _ => pending.clear(),
        }
    }
    // Post-DSE peeled-body loop-invariant self-store elimination: if an unguarded `ASTORE`/`HSTORE`
    // in a header-safe peeled body writes a loop-invariant value `v` to a loop-invariant address `loc`,
    // no other surviving body store may alias `loc`, and the pre-roll proves `loc` already holds `v`,
    // both the body store and any immediately following `TBAR` of `v` are redundant.
    if let Some(loop_ref) = ir.loop_at {
        let loop_idx = usize::from(loop_ref - REF_BIAS);
        if loop_idx < n && ir.ins[loop_idx + 1..n].iter().all(|i| header_safe(i.op)) {
            let is_body_ref = |r: Ref| TraceIr::is_ins(r) && r > loop_ref;
            let mut body_stores: Vec<(usize, MemOp)> = Vec::new();
            let mut all_locatable = true;
            for (y, yi) in ir.ins.iter().enumerate().skip(loop_idx + 1) {
                if !dead[y] && matches!(yi.op, TOp::Astore | TOp::Hstore | TOp::Ustore) {
                    match locate(ir, yi) {
                        Some(m) => body_stores.push((y, m)),
                        None => {
                            all_locatable = false;
                            break;
                        }
                    }
                }
            }
            if all_locatable {
                for &(x, ref loc) in &body_stores {
                    let xi = &ir.ins[x];
                    if !matches!(xi.op, TOp::Astore | TOp::Hstore) || xi.flags & F_GUARD != 0 {
                        continue;
                    }
                    let v = xi.b;
                    if is_body_ref(loc.a) || is_body_ref(loc.b) || is_body_ref(v) {
                        continue;
                    }
                    let mut aliased = false;
                    for &(y, ref yloc) in &body_stores {
                        if y != x && alias(ir, loc, yloc) != Alias::No {
                            aliased = true;
                            break;
                        }
                    }
                    if aliased {
                        continue;
                    }
                    let mut same = false;
                    for k in (0..loop_idx).rev() {
                        if dead[k] {
                            continue;
                        }
                        let ki = &ir.ins[k];
                        if !header_safe(ki.op) {
                            break;
                        }
                        if matches!(ki.op, TOp::Astore | TOp::Hstore | TOp::Ustore) {
                            let Some(kloc) = locate(ir, ki) else {
                                break;
                            };
                            match alias(ir, loc, &kloc) {
                                Alias::Must => {
                                    same = ki.b == v;
                                    break;
                                }
                                Alias::May => break,
                                Alias::No => {}
                            }
                        } else if matches!(ki.op, TOp::Aload | TOp::Hload)
                            && ki.flags & F_GUARD != 0
                            && aux_bits(ki.aux) & 1 != 0
                        {
                            if let Some(kloc) = locate(ir, ki) {
                                if alias(ir, loc, &kloc) == Alias::Must && REF_BIAS + k as Ref == v
                                {
                                    same = true;
                                    break;
                                }
                            }
                        }
                    }
                    if same {
                        dead[x] = true;
                        if x + 1 < n && ir.ins[x + 1].op == TOp::Tbar && ir.ins[x + 1].b == v {
                            dead[x + 1] = true;
                        }
                    }
                }
            }
        }
    }
    dead
}

/// Section 151A.2: ops without guard that read no table value, write nothing but the barrier, allocate nothing and run no code.
fn dse_transparent(i: &Ins) -> bool {
    matches!(
        i.op,
        TOp::Kint
            | TOp::Knum
            | TOp::Kpri
            | TOp::Kptr
            | TOp::Sload
            | TOp::Add
            | TOp::Sub
            | TOp::Mul
            | TOp::Neg
            | TOp::Band
            | TOp::Bor
            | TOp::Bxor
            | TOp::Bnot
            | TOp::Shl
            | TOp::Shr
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
            | TOp::Aref
            | TOp::Uref
            | TOp::Hrefk
            | TOp::Hrefv
            | TOp::Tbar
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ir_with_idx() -> (TraceIr, Ref, Ref, Ref) {
        let mut ir = TraceIr::default();
        let x = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Int,
            flags: 0,
            a: 1,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let c1 = ir.kint(-1);
        let c2 = ir.kint(-2);
        let a = ir.emit(Ins {
            op: TOp::Add,
            t: Ty::Int,
            flags: 0,
            a: x,
            b: c1,
            prev: NOREF,
            aux: 0,
        });
        let b = ir.emit(Ins {
            op: TOp::Add,
            t: Ty::Int,
            flags: 0,
            a: x,
            b: c2,
            prev: NOREF,
            aux: 0,
        });
        (ir, x, a, b)
    }

    fn arr(t: Ref, i: Ref, store: bool) -> MemOp {
        MemOp {
            class: Class::Array,
            store,
            a: t,
            b: i,
            val: NOREF,
            tid: 0,
        }
    }

    #[test]
    fn array_alias_rules() {
        let (ir, x, a, b) = ir_with_idx();
        let (t1, t2) = (REF_BIAS + 100, REF_BIAS + 101);
        // same table, same index: must
        assert_eq!(
            alias(&ir, &arr(t1, a, true), &arr(t1, a, false)),
            Alias::Must
        );
        // different indices x-1 / x-2: no, whatever the tables
        assert_eq!(alias(&ir, &arr(t1, a, true), &arr(t1, b, false)), Alias::No);
        assert_eq!(alias(&ir, &arr(t1, a, true), &arr(t2, b, false)), Alias::No);
        // same index on different table refs: may (they can be one table)
        assert_eq!(
            alias(&ir, &arr(t1, a, true), &arr(t2, a, false)),
            Alias::May
        );
        // unrelated index refs: may
        assert_eq!(alias(&ir, &arr(t1, a, true), &arr(t1, x, false)), Alias::No);
        let k1 = 1u16;
        assert_eq!(
            alias(&ir, &arr(t1, k1, true), &arr(t1, x, false)),
            Alias::May
        );
        // different constants
        let mut ir2 = ir.clone();
        let (c5, c6) = (ir2.kint(5), ir2.kint(6));
        assert_eq!(
            alias(&ir2, &arr(t1, c5, true), &arr(t2, c6, false)),
            Alias::No
        );
        assert_eq!(
            alias(&ir2, &arr(t1, c5, true), &arr(t1, c5, false)),
            Alias::Must
        );
    }

    #[test]
    fn upvalue_alias_rules() {
        let mut ir = TraceIr::default();
        let cl = ir.konst(KVal::Ptr(1, PtrKind::LClosure));
        let (j0, j1) = (ir.kint(0), ir.kint(1));
        let mk = |ir: &mut TraceIr, j: Ref| {
            ir.emit(Ins {
                op: TOp::Uref,
                t: Ty::P64,
                flags: 0,
                a: cl,
                b: j,
                prev: NOREF,
                aux: 0,
            })
        };
        let (u0, u1) = (mk(&mut ir, j0), mk(&mut ir, j1));
        let up = |u: Ref, store: bool| MemOp {
            class: Class::Upval,
            store,
            a: u,
            b: NOREF,
            val: NOREF,
            tid: 0,
        };
        assert_eq!(alias(&ir, &up(u0, true), &up(u0, false)), Alias::Must);
        // distinct indices of one closure may be one upvalue (debug.upvaluejoin)
        assert_eq!(alias(&ir, &up(u0, true), &up(u1, false)), Alias::May);
        // classes never alias
        assert_eq!(
            alias(&ir, &up(u0, true), &arr(REF_BIAS + 9, j0, false)),
            Alias::No
        );
    }

    #[test]
    fn unlocatable_store_is_a_full_barrier() {
        let (mut ir, _x, a, _b) = ir_with_idx();
        let t = REF_BIAS + 100;
        let mut log = MemLog::default();
        let mut st = arr(t, a, true);
        st.val = 77;
        log.push(st);
        assert_eq!(log.find(&ir, &arr(t, a, false)), Some(Found::Store(77)));
        // an ASTORE whose address is a constant (not an AREF): no location
        let k = ir.kint(5);
        let bad = Ins {
            op: TOp::Astore,
            t: Ty::Nil,
            flags: 0,
            a: k,
            b: k,
            prev: NOREF,
            aux: 0,
        };
        assert!(locate(&ir, &bad).is_none());
        log.record_store(&ir, &bad, k);
        assert_eq!(log.find(&ir, &arr(t, a, false)), None);
        // same for a USTORE that does not address a UREF
        let mut log = MemLog::default();
        log.push(st);
        let bad_u = Ins {
            op: TOp::Ustore,
            ..bad
        };
        log.record_store(&ir, &bad_u, k);
        assert!(log.ops.is_empty());
    }

    #[test]
    fn every_op_is_classified() {
        for op in [
            TOp::Newref,
            TOp::Tnew,
            TOp::Snew,
            TOp::Concat,
            TOp::Tlen,
            TOp::Tset,
            TOp::Tnext,
            TOp::Strto,
            TOp::Lib,
        ] {
            assert!(!header_safe(op), "{op:?}");
        }
        for op in [
            TOp::Fload,
            TOp::Astore,
            TOp::Ustore,
            TOp::Tbar,
            TOp::Calln,
            TOp::Hload,
            TOp::Hstore,
            TOp::Atouch,
        ] {
            assert!(header_safe(op), "{op:?}");
        }
    }

    #[test]
    fn forwarding_scan() {
        let (ir, _x, a, b) = ir_with_idx();
        let t = REF_BIAS + 100;
        let mut log = MemLog::default();
        let mut st = arr(t, a, true);
        st.val = 77;
        log.push(st);
        // must-alias store forwards
        assert_eq!(log.find(&ir, &arr(t, a, false)), Some(Found::Store(77)));
        // a different index is no alias: the store is skipped, nothing found
        assert_eq!(log.find(&ir, &arr(t, b, false)), None);
        // a may-alias store in between blocks forwarding from an older store
        let mut st2 = arr(REF_BIAS + 101, a, true);
        st2.val = 88;
        log.push(st2);
        assert_eq!(log.find(&ir, &arr(t, a, false)), None);
        // ... and the newer one (a different table ref, same index) is only a may
        assert!(!forwardable(Ty::Nil, Ty::Nil) && forwardable(Ty::Num, Ty::Num));
        assert!(!forwardable(Ty::Int, Ty::Num));
        // section 151A.1: with `fwdnil` a nil is forwarded to a nil load, never to a load of another type
        assert!(forwardable_n(Ty::Nil, Ty::Nil, true) && !forwardable_n(Ty::Nil, Ty::Num, true));
        assert!(!forwardable_n(Ty::Nil, Ty::Nil, false) && forwardable_n(Ty::Num, Ty::Num, false));
    }

    #[test]
    fn ustore_dse() {
        let mut ir = TraceIr::default();
        let cl = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Lcf,
            flags: 0,
            a: 0,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let idx = ir.kint(0);
        let u = ir.emit(Ins {
            op: TOp::Uref,
            t: Ty::P64,
            flags: 0,
            a: cl,
            b: idx,
            prev: NOREF,
            aux: 0,
        });
        let v1 = ir.kint(1);
        let v2 = ir.kint(2);
        let v3 = ir.kint(3);
        let s0 = ir.emit(Ins {
            op: TOp::Ustore,
            t: Ty::I64,
            flags: 0,
            a: u,
            b: v1,
            prev: NOREF,
            aux: 0,
        });
        let s1 = ir.emit(Ins {
            op: TOp::Ustore,
            t: Ty::I64,
            flags: 0,
            a: u,
            b: v2,
            prev: NOREF,
            aux: 0,
        });
        let _ld = ir.emit(Ins {
            op: TOp::Uload,
            t: Ty::Int,
            flags: 0,
            a: u,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let s2 = ir.emit(Ins {
            op: TOp::Ustore,
            t: Ty::I64,
            flags: 0,
            a: u,
            b: v2,
            prev: NOREF,
            aux: 0,
        });
        let _g = ir.emit(Ins {
            op: TOp::Eq,
            t: Ty::I64,
            flags: F_GUARD,
            a: v1,
            b: v1,
            prev: NOREF,
            aux: 0,
        });
        let s3 = ir.emit(Ins {
            op: TOp::Ustore,
            t: Ty::I64,
            flags: 0,
            a: u,
            b: v3,
            prev: NOREF,
            aux: 0,
        });
        let dead = dse_dead_stores(&ir);
        assert!(dead[usize::from(s0 - REF_BIAS)], "s0 overwritten by s1");
        assert!(!dead[usize::from(s1 - REF_BIAS)], "s1 observed by uload");
        assert!(!dead[usize::from(s2 - REF_BIAS)], "s2 observed by guard");
        assert!(!dead[usize::from(s3 - REF_BIAS)], "s3 is final store");
    }

    #[test]
    fn dse_kills_orphan_tbar_and_peeled_invariant_self_store() {
        let mut ir = TraceIr::default();
        let tab = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Tab,
            flags: 0,
            a: 0,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let val = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Tab,
            flags: 0,
            a: 1,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let val2 = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Tab,
            flags: 0,
            a: 2,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let arr_f = ir.emit(Ins {
            op: TOp::Fload,
            t: Ty::P64,
            flags: 0,
            a: tab,
            b: Field::Array as Ref,
            prev: NOREF,
            aux: 0,
        });
        let i0 = ir.kint(0);
        let i1 = ir.kint(1);
        let a0 = ir.emit(Ins {
            op: TOp::Aref,
            t: Ty::P64,
            flags: 0,
            a: arr_f,
            b: i0,
            prev: NOREF,
            aux: 0,
        });
        let a1 = ir.emit(Ins {
            op: TOp::Aref,
            t: Ty::P64,
            flags: 0,
            a: arr_f,
            b: i1,
            prev: NOREF,
            aux: 0,
        });
        // Pre-roll: overwritten store + orphan TBAR, then final store of `val` to a0.
        let s_dead = ir.emit(Ins {
            op: TOp::Astore,
            t: Ty::I64,
            flags: 0,
            a: a0,
            b: val2,
            prev: NOREF,
            aux: 0,
        });
        let tb_dead = ir.emit(Ins {
            op: TOp::Tbar,
            t: Ty::I64,
            flags: 0,
            a: tab,
            b: val2,
            prev: NOREF,
            aux: 0,
        });
        let s_pre = ir.emit(Ins {
            op: TOp::Astore,
            t: Ty::I64,
            flags: 0,
            a: a0,
            b: val,
            prev: NOREF,
            aux: 0,
        });
        let lp = ir.emit(Ins {
            op: TOp::Loop,
            t: Ty::I64,
            flags: 0,
            a: NOREF,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        ir.loop_at = Some(lp);
        // Body: invariant self-store of `val` to a0 + TBAR, plus disjoint store to a1.
        let s_body = ir.emit(Ins {
            op: TOp::Astore,
            t: Ty::I64,
            flags: 0,
            a: a0,
            b: val,
            prev: NOREF,
            aux: 0,
        });
        let tb_body = ir.emit(Ins {
            op: TOp::Tbar,
            t: Ty::I64,
            flags: 0,
            a: tab,
            b: val,
            prev: NOREF,
            aux: 0,
        });
        let s_other = ir.emit(Ins {
            op: TOp::Astore,
            t: Ty::I64,
            flags: 0,
            a: a1,
            b: val2,
            prev: NOREF,
            aux: 0,
        });
        let dead = dse_dead_stores(&ir);
        assert!(dead[usize::from(s_dead - REF_BIAS)], "overwritten store");
        assert!(dead[usize::from(tb_dead - REF_BIAS)], "orphan tbar killed");
        assert!(!dead[usize::from(s_pre - REF_BIAS)], "pre-roll store kept");
        assert!(
            dead[usize::from(s_body - REF_BIAS)],
            "invariant self-store killed"
        );
        assert!(
            dead[usize::from(tb_body - REF_BIAS)],
            "self-store tbar killed"
        );
        assert!(
            !dead[usize::from(s_other - REF_BIAS)],
            "disjoint store kept"
        );
    }

    #[test]
    fn href_key_domains_disjoint() {
        let mut ir = TraceIr::default();
        let tab = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Tab,
            flags: 0,
            a: 0,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let node = ir.emit(Ins {
            op: TOp::Fload,
            t: Ty::P64,
            flags: 0,
            a: tab,
            b: Field::Node as Ref,
            prev: NOREF,
            aux: 0,
        });
        let k_int = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Int,
            flags: 0,
            a: 1,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let k_num = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Num,
            flags: 0,
            a: 2,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let k_tab = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::Tab,
            flags: 0,
            a: 3,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let k_str = ir.emit(Ins {
            op: TOp::Sload,
            t: Ty::ShrStr,
            flags: 0,
            a: 4,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        });
        let ks = ir.konst(KVal::Ptr(0x1000, PtrKind::Raw));
        let h_strk = ir.emit(Ins {
            op: TOp::Hrefk,
            t: Ty::P64,
            flags: 0,
            a: node,
            b: ks,
            prev: NOREF,
            aux: 0,
        });
        let h_int = ir.emit(Ins {
            op: TOp::Hrefv,
            t: Ty::P64,
            flags: 0,
            a: node,
            b: k_int,
            prev: NOREF,
            aux: guard_aux(0, HREF_INT),
        });
        let h_num = ir.emit(Ins {
            op: TOp::Hrefv,
            t: Ty::P64,
            flags: 0,
            a: node,
            b: k_num,
            prev: NOREF,
            aux: 0,
        });
        let h_tab = ir.emit(Ins {
            op: TOp::Hrefv,
            t: Ty::P64,
            flags: 0,
            a: node,
            b: k_tab,
            prev: NOREF,
            aux: guard_aux(0, HREF_OBJ),
        });
        let h_dyn_str = ir.emit(Ins {
            op: TOp::Hrefv,
            t: Ty::P64,
            flags: 0,
            a: tab,
            b: k_str,
            prev: NOREF,
            aux: guard_aux(0, HREF_DYN),
        });
        let hop = |a: Ref, store: bool| MemOp {
            class: Class::Hash,
            store,
            a,
            b: NOREF,
            val: NOREF,
            tid: 0,
        };
        assert_eq!(
            alias(&ir, &hop(h_int, true), &hop(h_strk, false)),
            Alias::No
        );
        assert_eq!(
            alias(&ir, &hop(h_tab, true), &hop(h_strk, false)),
            Alias::No
        );
        assert_eq!(alias(&ir, &hop(h_tab, true), &hop(h_int, false)), Alias::No);
        assert_eq!(
            alias(&ir, &hop(h_dyn_str, true), &hop(h_int, false)),
            Alias::No
        );
        // Numeric float stays unknown (1 == 1.0 in Lua).
        assert_eq!(
            alias(&ir, &hop(h_int, true), &hop(h_num, false)),
            Alias::May
        );
        // Dynamic string still may-aliases constant string key.
        assert_eq!(
            alias(&ir, &hop(h_dyn_str, true), &hop(h_strk, false)),
            Alias::May
        );
        // MemIdx::find_hrefk stays enabled across an HREF_INT store and forwards the HREFK load.
        let mut idx = MemIdx::new();
        let mut ld_k = hop(h_strk, false);
        ld_k.val = REF_BIAS + 50;
        idx.push_at(&ir, ld_k);
        let mut st_i = hop(h_int, true);
        st_i.val = REF_BIAS + 51;
        idx.push_at(&ir, st_i);
        assert_eq!(
            idx.find_hrefk(&ir, &hop(h_strk, false), ks, node),
            Some(Some(Found::Load(REF_BIAS + 50)))
        );
    }
}
