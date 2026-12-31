//! The SSA IR of the trace compiler (docs/JIT_TRACE.md section 5): frozen types shared by the recorder, the
//! optimiser, the register allocator and the assembler. P0 fixes the shapes; the builder, folding, CSE, the
//! reference interpreter and the printer are P2's (they add methods, never fields).
//!
//! Instructions are appended in order (straight line); an operand is a [`Ref`]: `0` is [`NOREF`], `1..REF_BIAS` is the
//! constant `k[r - 1]` (constants are interned, one ref per value), from [`REF_BIAS`] on an instruction
//! (`ins[r - REF_BIAS]`). "Defined before" is therefore an integer compare.

/// An operand: none (`0`), constant (`0 < r < REF_BIAS`, `k[r - 1]`) or instruction (`ins[r - REF_BIAS]`).
pub type Ref = u16;
/// `TOp::Ustore` aux bit: the target upvalue already holds the exact same Lua type tag (redundant tag store skipped).
pub const USTORE_SAME_TAG: u32 = 1;

/// First instruction ref. Refs below it are constants (or `NOREF`).
pub const REF_BIAS: Ref = 0x8000;
/// "No operand".
pub const NOREF: Ref = 0;

/// Most IR instructions of one trace (`TooLong`, 4.6).
pub const MAX_INS: usize = 4000;
/// Most snapshots of one trace (`TooLong`).
pub const MAX_SNAPS: usize = 500;

/// H1: bit of the op bits (`aux_bits`) of a [`TOp::Hrefv`] that selects the integer-key form (`hashint` main position, `LUA_VNUMINT` key
/// tag); the low byte is the node count's log, as for the string form.
pub const HREF_INT: u32 = 0x100;
/// T5: bit of the op bits of a [`TOp::Hrefv`] that selects the object-key form (a table, function, userdata or thread as the key): the main position is
/// `(address as u32) % ((sizenode - 1) | 1)` (`hashmod` of `mainposition`), a node matches when its key tag equals the tag of the type of the key operand and its
/// key word the address. Exclusive with [`HREF_INT`] and [`HREF_DYN`]; the low byte is the node count's log.
pub const HREF_OBJ: u32 = 0x1000;
/// BUNDLE-L D1b: bit of the op bits of a [`TOp::Hrefv`]: the absence proof of a dynamic key (exits when the walk FINDS the key; no result).
pub const HREF_ABS: u32 = 0x200;
/// DYNMASK: bit of the op bits of a [`TOp::Hrefv`] (string key): operand `a` is the TABLE (not its node vector); the node count and the node vector are read
/// from it when the instruction runs (no `lsizenode` guard, no node-vector `FLOAD`). Such an instruction depends on the table's hash layout at its
/// own execution point: the builder never merges two of them (`Builder::cse_dyn_href`, only the loop optimiser, which gives up on every trace that can
/// rehash, sets it).
pub const HREF_DYN: u32 = 0x400;
/// DYNMASK: bit of the op bits of a [`TOp::Hrefv`] with [`HREF_DYN`]: a walk that does not find the key yields the address of [`NIL_NODE`] (a node with a nil
/// value) and the instruction is NOT a guard (no exit). Loads only: a store through the result would write into the static node (the recorder never emits one).
pub const HREF_NIL: u32 = 0x800;
/// DYNMASK: the node a missing key resolves to (all zero: value tag 0 = nil, key tag 0). Never written.
pub static NIL_NODE: [u64; 8] = [0; 8];
/// DYNMASK: `MASKS[l] = (1 << l) - 1` for the node-count logs `l <= 31` (the assembler indexes it by the table's `lsizenode`).
pub static DYN_MASKS: [u32; 32] = {
    let mut m = [0u32; 32];
    let mut i = 0;
    while i < 31 {
        m[i] = (1u32 << i) - 1;
        i += 1;
    }
    m[31] = u32::MAX >> 1;
    m
};
/// DYNMASK: is this the op / aux of a dynamic-mask `HREFV` (never merged by the builder's CSE, see [`HREF_DYN`])?
pub const fn is_dyn_href(op: TOp, aux: u32) -> bool {
    matches!(op, TOp::Hrefv) && aux_bits(aux) & HREF_DYN != 0
}
/// [`Ins::flags`]: the instruction is a guard. Its `aux` is `snapshot index | op bits << 16` ([`guard_aux`]).
pub const F_GUARD: u8 = 1;
/// [`Ins::flags`]: loop-carried value (`PHI`) or an operand of one.
pub const F_PHI: u8 = 2;
/// [`Ins::flags`]: loop invariant (hoisted into the pre-roll by peeling).
pub const F_LOOPINV: u8 = 4;
/// [`Ins::flags`]: scratch mark for passes (always clear between passes).
pub const F_MARK: u8 = 8;
/// [`Ins::flags`] (N5): a string-typed value whose short / long variant is not known statically: a checked load
/// (`Aload`, `Hload`) of this flag guards "some string" (`tag & 0xEF == ctb(LUA_VSHRSTR)`: the variant bit masked) instead of its
/// exact tag, a `Phi` of it joins such loads. Only set by the `relaxstr` pass on values whose every use is a snapshot slot
/// or another flagged `Phi`; a snapshot restore reads the variant from the object header (`exit::TAG_DYN_STR`).
pub const F_ANYSTR: u8 = 16;
/// [`Ins::flags`] (N5): the recorder read this string-typed value as an operand (`rd_slot`): a decision it made may depend on its short /
/// long variant without an IR instruction saying so (`s == t` of different variants is folded to false), so the `relaxstr` pass keeps the
/// exact guard. Merges of loads (`opt_loop`) must OR it.
pub const F_OBS: u8 = 32;
/// [`Ins::flags`] (B1 `pureb`, docs/JIT_TRACE.md section 59): a `LIB BYTE` of a recorded `string.byte` range whose positions an earlier guard proved
/// to lie in the string (`1 <= i`, `j == i + n - 1`, `j <= #s`): it has no `NE 0` guard of its own and is not a DCE root (a dead result is dropped).
pub const F_PUREB: u8 = 128;
/// Section 154G (`ivreduce`): flag of an [`TOp::Aref`] (the bit is [`F_PUREB`]'s, which only a `LIB` carries): the address has a carried negated index
/// ([`TraceIr::third`], `~index == n + d`), every user is a float-array `ALOAD` (`ALOAD_FARR`) that addresses through it, so nothing reads the index
/// operand `b` (the allocator and the assembler take the index from the negated one; after the last cleanup `b` is the array base, only a valid ref).
pub const F_NOIDX: u8 = 128;
/// [`Ins::flags`] (section 108.1, `numwiden`): a *dynamic number*. On a `Num`-typed value (a widened [`TOp::Hload`] or the float arithmetic over
/// dynamic numbers) it means "the Lua value is the integer of this float when its kind is 1": the float is exact then (`|f| < 2^53`, no `-0.0`),
/// and the kind (an `Int` 0 / 1) travels in a [`SNAP_NKIND`] entry behind every snapshot entry of the value. On an [`TOp::Hstore`] (never a guard
/// then) it means "store with the tag of the kind": `aux` is the ref of the kind (a third operand, [`Ins::third`]).
pub const F_DYN: u8 = 64;
/// Section 108.1: [`TOp::Hload`] op bit: a widened load: the value may be an integer or a float (other tags exit); the result is a float (an
/// integer is converted, and exits unless `|i| < 2^53`).
pub const HLOAD_WIDEN: u32 = 8;
/// Section 108.1: [`TOp::Hload`] op bit (never a guard, type `Int`): the kind of the node's value: 1 for an integer tag, 0 for anything else.
pub const HLOAD_KIND: u32 = 16;
/// Wave 19: [`TOp::Hstore`] op bit paired with `HREF_DYN | HREF_NIL` for `t.k = nil`: skips the store when `a == NIL_NODE`.
pub const HSTORE_SKIP_NIL: u32 = 2;

/// Section 111A-L (`farr`, 5.5): [`TOp::Aload`] op bit of a float load from a *float array* (`rn_core::table::BITFARR`: every slot of the array
/// part is a float, or nil / empty with a NaN payload): the value is loaded without its tag byte and only a NaN looks at the tag. A
/// [`TOp::Atouch`] guard of the table (5.5: "the table is a float array") precedes it with no instruction in between that could end the
/// invariant ([`farr_safe`]).
pub const ALOAD_FARR: u32 = 2;

/// Section 111A-L (`farr`): float loads recorded as float-array loads (process-wide, `[trace] farr: ...`).
pub static FARR_LOADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 111A-L (`farr`): float-array guards and clears recorded (`ATOUCH` with and without `F_GUARD` on 5.5).
pub static FARR_CHKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Section 111A-L (`streqx`): long-string compares assembled fused with their outcome guard (process-wide, `[trace] lib111: ...`).
pub static STREQ_FUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Section 184AS (`snaplive`): entries the frame liveness took out of the snapshots that the older rule would have kept: `[numbers of root snapshots,
/// numbers of snapshots with inlined frames, collectables renamed to nil in root snapshots, ... in snapshots with inlined frames, step snapshots that
/// got the `oframe` cut]`.
pub static LIVE_DROPS: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];
/// Section 111A-L (`prunenil`): snapshot entries of dead collectable temporaries renamed to nil.
pub static PRUNE_NILS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Section 111A-L (`farr`): can this instruction leave a table that is a float array as one? False for everything that may store a non-float
/// into an array part: the 5.5 `ATOUCH` without a guard (the clear before an `ASTORE` of a non-float) and every helper call / allocation
/// (`TSET`, `NEWREF`, `LIB`, `CALLN`, ...: unknown stores).
/// Section 116.4: the `aux` of a clear (`ATOUCH` without a guard) that an earlier clear of the same table covers (the `farrdup` pass): no code.
pub const FARR_CLR_DUP: u32 = 0x00FA_D0D0;
/// Wave 31: [`TOp::Tbar`] `aux` bit: table-only backward barrier (skip value colour check; grays `table` whenever black).
pub const TBAR_TAB_ONLY: u32 = 2;
/// Wave 31: [`TOp::Tbar`] `aux` bit: redundant table barrier covered by an earlier barrier of the same table in the same GC-free region (emits nothing).
pub const TBAR_DUP: u32 = 4;

pub fn farr_safe(i: &Ins) -> bool {
    match i.op {
        TOp::Atouch => i.flags & F_GUARD != 0,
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
        | TOp::Loop
        | TOp::Phi
        | TOp::Poll
        | TOp::Budget
        | TOp::Hrefk
        | TOp::Hload
        | TOp::Hstore => true,
        _ => false,
    }
}

/// BUNDLE-L A: the displacement `d` (in elements) of an `Aref` with a complemented-index operand: `~index == n + d`.
pub const fn aref_disp(aux: u32) -> i32 {
    (aux >> 16) as u16 as i16 as i32
}

/// BUNDLE-L A: the `aux` of an `Aref` that carries the complemented index `n` and the displacement `d`.
pub const fn aref_aux(n: Ref, d: i16) -> u32 {
    n as u32 | (d as u16 as u32) << 16
}

/// `aux` of a guard: snapshot index in the low 16 bits, op-specific bits (`Sload`: bit 0 = typecheck; `Fcmp`:
/// condition in bits 0..4 as `0 Eq, 1 Ne, 2 Lt, 3 Le, 4 Gt, 5 Ge` and the expected result in bit 4) above.
#[inline(always)]
pub const fn guard_aux(snap: u32, bits: u32) -> u32 {
    snap | bits << 16
}

/// The op bits of an [`TOp::Hmiss`]: node index (8 bits) and the expected chain offset (signed, 8 bits). `None` when either does
/// not fit.
pub fn hmiss_bits(idx: usize, delta: i32) -> Option<u32> {
    if idx < 256 && (-128..128).contains(&delta) {
        Some(idx as u32 | ((delta as u32) & 0xFF) << 8)
    } else {
        None
    }
}

/// The `(idx, delta)` of [`hmiss_bits`].
pub fn hmiss_unpack(bits: u32) -> (usize, i32) {
    ((bits & 0xFF) as usize, i32::from((bits >> 8) as u8 as i8))
}

/// The snapshot index of a guard's `aux`.
#[inline(always)]
pub const fn aux_snap(aux: u32) -> u32 {
    aux & 0xFFFF
}

/// The op-specific bits of a guard's `aux`.
#[inline(always)]
pub const fn aux_bits(aux: u32) -> u32 {
    aux >> 16
}

/// IR operations (5.3). The classes: N pure, G guard (has a snapshot), L load, S store, C helper call.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TOp {
    // ---- constants (the value is in `TraceIr::k`; these exist for printing and for refs that must be instructions) ----
    /// Integer constant.
    Kint,
    /// Float constant (bits).
    Knum,
    /// `nil` / `false` / `true`.
    Kpri,
    /// Pointer constant (proto, closure, builtin, ...).
    Kptr,
    // ---- stack ----
    /// `a` = root-relative slot (a raw number, not a ref), `t` = the speculated type; `aux` = [`guard_aux`] with bit 0
    /// = typecheck (a checked load is a guard).
    Sload,
    // ---- integer arithmetic (wrapping; Lua shift semantics) ----
    /// `a + b`.
    Add,
    /// `a - b`.
    Sub,
    /// `a * b`.
    Mul,
    /// `-a`.
    Neg,
    /// `a & b`.
    Band,
    /// `a | b`.
    Bor,
    /// `a ^ b`.
    Bxor,
    /// `~a`.
    Bnot,
    /// `a << b` (Lua semantics: counts >= 64 give 0, negative counts shift right).
    Shl,
    /// `a >> b` (logical).
    Shr,
    /// Floor division, guard `b != 0` (`aux` = [`guard_aux`]).
    Idiv,
    /// Floor modulo, guard `b != 0` (`aux` = [`guard_aux`]).
    Mod,
    // ---- float arithmetic (IEEE, operand order preserved, TR11) ----
    /// `a + b`.
    Fadd,
    /// `a - b`.
    Fsub,
    /// `a * b`.
    Fmul,
    /// `a / b`.
    Fdiv,
    /// `-a`.
    Fneg,
    /// `|a|`.
    Fabs,
    /// `sqrt(a)`.
    Fsqrt,
    /// F1: `floor(a)` (`roundsd` mode 9).
    Ffloor,
    /// `math.min` operand order (`minsd` semantics).
    Fmin,
    /// `math.max`.
    Fmax,
    /// int -> float.
    ConvNumInt,
    /// float -> int, exact only; guard (`aux` = [`guard_aux`]).
    F2iExact,
    // ---- comparisons: guards that assert the relation (`aux` = [`guard_aux`]) ----
    /// `a == b` (integers).
    Eq,
    /// `a != b`.
    Ne,
    /// `a < b` (signed).
    Lt,
    /// `a <= b`.
    Le,
    /// `a > b`.
    Gt,
    /// `a >= b`.
    Ge,
    /// `a < b` unsigned (needs the P0b condition codes).
    Ult,
    /// `a >= b` unsigned.
    Uge,
    /// Float compare guard: asserts `(a cc b) == expect` (never a negated `cc`, TR11); `aux` = [`guard_aux`] with
    /// `cc | expect << 4` as the op bits.
    Fcmp,
    /// Identity guard of a pointer / Lua reference (callee proto, builtin); `aux` = [`guard_aux`].
    Eqref,
    // ---- memory ----
    /// Table header field: `a` = table, `b` = [`Field`] number.
    Fload,
    /// Address of array element `b` of array base `a`. BUNDLE-L A (`aidx`): `aux` low half = the ref of an integer `n` with
    /// `~b == n + d` (wrapping), `d` = the signed high half ([`aref_disp`]); `0` = none. The assembler addresses the
    /// payload of the element as `[base + 8 * n + 8 * d]` instead of recomputing `~b` (an `Aload` only; `Astore` ignores it).
    Aref,
    /// Element load + tag check; `a` = aref.
    Aload,
    /// Element store; `a` = aref, `b` = value.
    Astore,
    /// Address of upvalue `b` of closure `a`.
    Uref,
    /// Upvalue load.
    Uload,
    /// Upvalue store.
    Ustore,
    /// Table write barrier (`barrier_back`).
    Tbar,
    /// Call of a pure helper (`pow_lua`, `fmod`, `floor` of floats), class N.
    Calln,
    // ---- control ----
    /// Loop marker: pre-roll below, body above.
    Loop,
    /// Loop-carried value: `a` = pre-roll ref, `b` = body ref.
    Phi,
    /// Trap / interrupt poll (guard; `aux` = [`guard_aux`], snapshot `S_H`).
    Poll,
    /// Instruction budget check and charge of `a` instructions (a raw number, TR5.2): exit when `vb < a`, else
    /// `vb -= a`; `aux` = [`guard_aux`] (the snapshot is taken before the charge).
    Budget,
    // ---- full build only (reserved so the numbering is frozen) ----
    /// Hash node address with constant key.
    Hrefk,
    /// Hash load.
    Hload,
    /// Hash store.
    Hstore,
    /// Insertion of a new short-string key `b` (a constant) into the table `a` (F3, class A): `t` = `P64` node
    /// address (`handle << 32 | index` in the model) of the new node whose value is a placeholder the following
    /// `HSTORE` overwrites, or **0 when the helper did nothing** (key present, memory limit): the next instruction is
    /// then the guard `NE %newref, #0` on the instruction's snapshot. Not a guard itself.
    Newref,
    /// Table allocation (F3, class A): `a` = the `NEWTABLE` hash-size operand `B` (raw), `aux` = the array size `C` (raw);
    /// result a table, or **0 when the helper did nothing** (a GC step would be due after the allocation, or it could
    /// fail): the next instruction is the guard `NE %tnew, #0` on the snapshot of the `NEWTABLE`. Not a guard itself.
    Tnew,
    /// String -> integer coercion of a `for` loop limit (F3b, class A; `a` = a `ShrStr` / `LngStr`, `aux` = the rounding mode
    /// `0` floor / `1` ceil): `rn_core::arith::to_integer`, the interpreter's `forlimit`. Result `P64`: the address of
    /// a **pseudo node** (the helper's argument area, as for [`TOp::Tnext`]) whose value fields hold the integer, or **0
    /// when the helper did nothing** (the string is no numeral or its value is no integer in range: the interpreter
    /// raises or clamps): the next instruction is the guard `NE %strto, #0`, the value is the `HLOAD` that follows. No
    /// allocation, no GC step, nothing changes.
    Strto,
    /// Number -> string conversion (F3b, class A; `a` = an `Int` or `Num` value, `b` unused): the interned short string
    /// `luaO_tostring` makes of it, result `ShrStr`, or **0 when the helper did nothing** (a GC step would be due after the
    /// allocation, it could fail, or creating the string would grow the string table): the next instruction is the guard
    /// `NE %snew, #0` on the snapshot of the instruction. Not a guard itself.
    Snew,
    /// Concatenation of two (`a`, `b`) or three (`a`, `b`, `aux` = the third ref; `aux == 0` for two) **non-empty strings**
    /// (F3b, class A; `ShrStr` / `LngStr` operands): result a string of the type `t` (`ShrStr` iff the total length is at
    /// most 40), or **0 when the helper did nothing** (an operand is empty, the length overflows or has the other kind than
    /// `t`, a GC step would be due, the allocation could fail): the next instruction is the guard `NE %concat, #0`.''
    Concat,
    /// 5.4 only: `alimit_touch` (TR30).
    Atouch,
    // ---- P3c additions (appended: the numbering above is frozen) ----
    /// TR15 range operand: the address of the value of upvalue `uref` (`a` = a [`TOp::Uref`]) **relative to the root
    /// base** (`uv.v - rbx`, a wrapping 64-bit difference; `b` unused), class L. The recorder guards
    /// `UGE uvrel, 16 * nslots` (unsigned: outside the frame, or below its base). `interp` reads it from
    /// `Model::uv_rel`.
    Uvrel,
    // ---- F3 additions (appended) ----
    /// Length (`#`) of a table without `__len` (aux 0, `a` = table) or of a string (aux 1, `a` = string): class A helper
    /// that cannot fail, result `Int`. Not a guard.
    Tlen,
    /// `t[key] = value` for an integer key (`a` = table, `b` = key, **`aux` = the value's ref**, a third operand that no
    /// generic `a` / `b` code sees; see [`Ins::third`]) as a raw set without metamethods (F3, class A, the table's
    /// `set_int`: array growth, rehash, hash insertion); `t` = `I64`, result 1 when done and **0 when the helper did
    /// nothing** (memory limit): the next instruction is the guard `NE %tset, #0` on the instruction's snapshot. The
    /// barrier is a separate `TBAR`.
    Tset,
    // ---- F3b additions (appended) ----
    /// `next(a, b)` (F3b, class A; `a` = table, `b` = the control value, any non-nil type): the table's `luaH_next`
    /// (a read: nothing is allocated, nothing changes). Result `P64`: the address of a **pseudo node** (the four-word
    /// argument area of the helper; `HLOAD` reads its value fields, `HLOAD` with bit 1 its key fields) that holds the
    /// next key and value, or **0 when the helper did nothing** (the control key is not in the table: the interpreter
    /// raises): the next instruction is the guard `NE %tnext, #0` on the instruction's snapshot. At the end of the
    /// traversal the key is `nil`. Not a guard itself; the loads of the pseudo node must directly follow.
    Tnext,
    // ---- S0 additions (appended) ----
    /// Allocation sinking (6.8, S0): a sunk `NEWTABLE` was *virtually* allocated here: `aux` = the bytes the interpreter's
    /// `new_table` would have charged. Adds them to the virtual-byte counter (the
    /// cell of `AsmEnv::vcell`), as `Heap::charge_virtual` does. No operands, no result, not a guard; never moved.
    Tvirt,
    /// TR3b writeback (S0, option `+wb`): stores the value `a` (tag and payload) to the root-relative stack slot `aux`. Emitted
    /// at the end of the pre-roll and of the body for the slots the next iteration does not read; no result.
    Sstore,
    // ---- P-A additions (appended) ----
    /// One step of the absent-key proof of a short-string key `b` (a constant `KPTR`) in the node vector `a` (an `FLOAD node`):
    /// guard (`aux` = [`guard_aux`], op bits `idx | delta << 8`, see [`hmiss_bits`]) that node `idx` does not hold the key (`key tag
    /// != SHRSTR` or another address) and that its chain offset `next` equals `delta`. The recorder emits one per node of the chain
    /// the interpreter's `luaH_getshortstr` walks (main position first, the last has `delta == 0`) after the `lsizenode` guard, so the
    /// conjunction proves that the walk finds nothing. No result.
    Hmiss,
    // ---- P-B additions (appended) ----
    /// Library-call helper (P-B, class A; a generic `Lib` op): `aux & 0xFF` = the [`lib`] kind, `aux >> 8` = the ref of an optional third
    /// operand (0 = none; see [`Ins::third`]), `a` / `b` the first two operands (a constant `0` when the kind has fewer). Result type `t`
    /// (`ShrStr` / `LngStr` / `Lfn`: an object, or **0 when the helper did nothing**; `Int`: the value **plus one** for `Byte`, 0 when
    /// the helper did nothing). The next instruction is the guard `NE %lib, #0` on the snapshot of the library call: the interpreter
    /// re-executes the call (errors, GC step due, memory limit, unusual argument, a user-replaced metatable ...). Not a guard itself.
    Lib,
    // ---- N6 additions (appended) ----
    /// N6: hash node address of a **dynamic** short-string key: `a` = the node vector (`FLOAD t NODE`), `b` = a ref holding the
    /// address of a live short string (never a long string: the recorder guards the type), op bits (`aux` = [`guard_aux`]) = the
    /// `lsizenode` the recorder guarded (`FLOAD lsizenode; EQ #bits` precedes it, as for `HREFK`). A guard: walks the chain
    /// `luaH_getshortstr` walks (main position `hash & (2^bits - 1)` with `hash` the string's header hash, `next` links, key tag
    /// `SHRSTR` and key address equal to `b`) and exits when the key is not found; the result is the node address like `HREFK`'s.
    /// `HLOAD` / `HSTORE` use it as they use `HREFK`. The key's identity is the SSA value `b` (no constant is embedded).
    Hrefv,
    // ---- N2b additions (appended; RETF, docs/JIT_PARKED.md C38) ----
    /// N2b: pop the root frame for real and continue in its Lua caller (the `RETURN` of the root frame in a side recording). A guard
    /// whose snapshot is the state before the `RETURN` (segment k-1): the returning frame's `callstatus & RETF_CS_MASK` equals the low
    /// op bits (`nresults + 1`; the mask excludes `CIST_TAIL`, `CIST_JIT` and the C-call bits), the caller `C = ci.previous` is no C
    /// frame, and `C.savedpc` equals the constant `a` (a `KPTR` raw address: the code address after the caller's `CALL`); with op
    /// bit 8 (`RETF_K`, a `RETURN` with `k`) there is also no registered to-be-closed variable and no open upvalue at or above the
    /// frame base. Effect (after the guards pass): `thread.ci = r13 = C`, `rbx -= 16 * b` (`b` = raw `A + 1`: the returning frame's
    /// function slot is C's register `A`), `r14 = C.kcache`. No result; slots of the following instructions and snapshots are
    /// relative to C's base (`Snap::seg`). Never CSE'd, never moved, a barrier for every pass.
    Retf,
    // ---- S4 additions (appended) ----
    /// S4 shape guard: the 64-bit layout-id slot of the node vector `a` (an `FLOAD node` of a table with `2^lsizenode >= 8` nodes: the slot is the word at
    /// `node - 16`, see `shape.rs`) equals the constant `b` (a `KINT`: an id below `2^31`). A guard (`aux` = [`guard_aux`], op bits = the `lsizenode` the
    /// recorder guarded: the exit handler needs it to fill an id that was not computed yet); no result. It says "the key of node `i` of this vector is the
    /// recorded key bits" for every `i` of the layout, so the `HREFK`s it covers carry [`HREFK_COVERED`] and skip their key compare. A pure guard of its
    /// operands like `HREFK` (CSE'd with an identical one: the same node-vector reference cannot have changed layout between them).
    Hshape,
    // ---- section 52 additions (appended) ----
    /// Section 52 (`resink`): the value of field `a` (a raw index) of the tables a side trace replays from its parent's exit: the parent's exit stub (or the
    /// handler) copied the field values of the exit's sunk tables into the exit area's replay words (`ExitArea::rp`) before it entered the side trace.
    /// Type `t` (the field's Lua type, static in the parent's snapshot). No operands; emitted at the start of a side trace only, before anything can write
    /// the replay words again (they are written only by exits).
    Xload,
    // ---- section 89 additions (appended) ----
    /// Section 89.1 (`lzretf`): the guard "the running frame (`r13`) is not the region root of the lazy family" (`ExitArea::lazy_root`), in front of a
    /// lazy [`TOp::Retf`]. No operands; `aux` = [`guard_aux`]. Its exit (a snapshot of its own) is marked `noretf`: the region root returns through
    /// the side trace of that exit, which does not pop. Never CSE'd (the frame changes at every `RETF`).
    Lroot,
    // ---- section 86 additions (appended) ----
    /// Section 86.1 (TAILF): the native half of `pre_tail_call` for the root frame of a trace after a [`TOp::Retf`] (the root is a real frame):
    /// stores the closure `a` (tag and payload) into the frame's function slot (`rbx - 16`), sets `ci.top = ci.func + 1 + aux` (`aux` = the
    /// callee's `maxstacksize`), `ci.savedpc` / `ci.kcache` to the code and constants of the prototype `b` (a `KPTR` proto constant, a trace
    /// dependency), `CIST_TAIL` in `ci.callstatus`, and `r14 = kcache`. The base and the `CallInfo` stay: the moved arguments are slot-map
    /// entries of the following snapshots. No result, not a guard; never CSE'd, never moved (only traces with segments contain it).
    Tailf,
    // ---- section 120A additions (appended) ----
    /// Section 120A (S2, `uvge`): the TR15 range guard of an upvalue access in one instruction: `UVREL` of `a` (a [`TOp::Uref`]) compared
    /// unsigned with the constant `b` (`16 * nslots`), exit when below. The result is that difference (class L, `I64`; the assembler's temporary),
    /// `aux` = `guard_aux(snapshot, 0)`. Replaces the pair `UVREL` + `UGE` (four IR instructions per upvalue access became three).
    Uvge,
}

/// S4: bit of the op bits of an [`TOp::Hrefk`]: a dominating [`TOp::Hshape`] on the same node vector proves that the node holds the key (no key compare);
/// the low 15 bits are the node index.
pub const HREFK_COVERED: u32 = 0x8000;
/// S4: the node index of the op bits of an [`TOp::Hrefk`].
pub const fn hrefk_idx(bits: u32) -> u32 {
    bits & 0x7FFF
}

/// N2b: bit 8 of the op bits of a [`TOp::Retf`]: the `RETURN` has `k` (closes upvalues / to-be-closed variables): the guards add "no tbc
/// variable registered and no open upvalue at or above the frame base".
pub const RETF_K: u32 = 1 << 8;

/// N2b: the `callstatus` bits [`TOp::Retf`] compares (5.5 layout; everything but `CIST_TAIL`, `CIST_JIT`, the C-call counter and the
/// recover status): `nresults + 1`, `CIST_C`, `CIST_FRESH`, `CIST_CLSRET`, `CIST_TBC`, `CIST_OAH`, `CIST_HOOKED`, `CIST_YPCALL`,
/// `CIST_FIN`, `CIST_MMRET`. The expected value is `nresults + 1` alone (every other masked bit must be clear).
pub const RETF_CS_MASK: u32 = rn_core::state::CIST_NRESULTS
    | rn_core::state::CIST_C
    | rn_core::state::CIST_FRESH
    | rn_core::state::CIST_CLSRET
    | rn_core::state::CIST_TBC
    | rn_core::state::CIST_OAH
    | rn_core::state::CIST_HOOKED
    | rn_core::state::CIST_YPCALL
    | rn_core::state::CIST_FIN
    | rn_core::state::CIST_MMRET;

/// A1: the `aux` of an inline [`TOp::Newref`] (a key inserted into a table allocated by the same trace, whose hash part is in the state
/// the recorder tracked): the bits of a `rn_core::table::InsertPlan`. Bit 31 marks the inline form (a helper `NEWREF` has `aux == 0`).
pub mod nrplan {
    use rn_core::table::InsertPlan;
    /// The marker bit.
    pub const INLINE: u32 = 1 << 31;
    /// `aux` of the plan (nodes below 8, chain links within +-15).
    pub fn encode(p: &InsertPlan) -> Option<u32> {
        let fit = |v: i32| (-16..16).contains(&v);
        if p.node >= 8
            || p.main >= 8
            || !fit(p.main_next)
            || !fit(p.node_next)
            || p.lastfree.is_some_and(|l| l >= 8)
        {
            return None;
        }
        Some(
            INLINE
                | u32::from(p.node)
                | u32::from(p.main) << 3
                | ((p.main_next + 16) as u32) << 6
                | ((p.node_next + 16) as u32) << 11
                | p.lastfree.map_or(0, |l| u32::from(l) + 1) << 16
                | u32::from(p.flags) << 21
                | u32::from(p.layout) << 29,
        )
    }
    /// The plan `aux` encodes.
    pub fn decode(aux: u32) -> InsertPlan {
        InsertPlan {
            node: (aux & 7) as u8,
            main: (aux >> 3 & 7) as u8,
            main_next: (aux >> 6 & 31) as i32 - 16,
            node_next: (aux >> 11 & 31) as i32 - 16,
            lastfree: match aux >> 16 & 31 {
                0 => None,
                l => Some((l - 1) as u8),
            },
            flags: (aux >> 21 & 255) as u8,
            layout: aux >> 29 & 1 != 0,
        }
    }
    /// P1 (`presize`): a helper `NEWREF` (bit 31 clear) whose recorder note is `TraceIr::presize[aux & NOTE_MASK]`. Only the pass
    /// `presize` reads it (and clears it); the helper call is the plain one.
    pub const NOTE: u32 = 1 << 30;
    /// The note index bits of a [`NOTE`].
    pub const NOTE_MASK: u32 = (1 << 20) - 1;
    /// P1: a helper `NEWREF` that first gives the empty table the hash part of `2^(aux & 3)` nodes (`TableRef::newref_presize`): the
    /// first insertion of a group whose other insertions are inline plans.
    pub const PRESIZE: u32 = 1 << 29;
    /// Is `aux` (of a `NEWREF`) the presizing helper form? Its node-count exponent.
    pub fn presize_of(aux: u32) -> Option<u8> {
        (aux & INLINE == 0 && aux & PRESIZE != 0).then_some((aux & 3) as u8)
    }
}

/// P1 (`presize`, docs/JIT_TRACE.md section 32): what the recorder saw of a helper `NEWREF` of a constant key into a table this trace
/// allocated (the instruction carries [`nrplan::NOTE`] with the index of its note).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PresizeNote {
    /// The table had neither an array part nor a hash part before the insertion (the dummy node).
    pub empty_before: bool,
    /// The table's `flags` byte and hash image right after the VM's insertion (read at the next recorder step; `None` if the recording
    /// ended before).
    pub after: Option<(u8, rn_core::table::HashImage)>,
}

/// Kinds of [`TOp::Lib`] (the low byte of its `aux`).
pub mod lib {
    /// `string.sub(s, i, j)` with integer `i`, `j`: operands `s`, `i`, `j`; result a string (type `t`).
    pub const SUB: u32 = 0;
    /// `string.byte(s, i)` (one result): operands `s`, `i`; result `byte + 1` or 0.
    pub const BYTE: u32 = 1;
    /// `string.char(n)` (one argument): operand `n`; result a one-byte string.
    pub const CHAR: u32 = 2;
    /// The method `name` of a string receiver (`s:name(...)`): `a` = the interned name (a `KPTR`), result `Lfn` (the light C function
    /// stored under `name` in the string metatable's `__index` table), 0 if the lookup finds anything else.
    pub const STRMETH: u32 = 3;
    /// `type(v)` / `math.type(v)`: `a` = the type-name index (`TYPENAMES`) as an integer constant; result a short string.
    pub const TYPENAME: u32 = 4;
    /// `tostring(n)` for a number `n` (`a`): the string (as `SNEW`, plus the check that the number metatable has no `__tostring` / `__name`).
    pub const TOSTR: u32 = 5;
    /// `type(v)`: `a` = the callee (the C closure `type`), `b` = the type index (`LuaType`) as an integer constant; the helper checks the
    /// closure's function and returns the matching upvalue string, 0 if the closure is another one.
    pub const TYPE: u32 = 6;
    /// P-O: `ccalls_ok(k)`: `a` = the integer constant `k`, the number of C-stack levels the inlined protected calls on the path need;
    /// result 1 when `ccalls + k + MARGIN < LUAI_MAXCCALLS`, 0 otherwise (the guard then exits and the interpreter runs the real
    /// `pcall`, which raises "C stack overflow" at the right depth).
    pub const CCALLS: u32 = 7;
    /// N7: `ipairs_end(t, k)`: `a` = a table, `b` = an integer key; result 1 when the raw lookup `t[k]` (array part or hash) is nil, 0
    /// otherwise (the guard then exits and the interpreter runs the iteration).
    pub const IPAIRS_END: u32 = 8;
    /// N3b: `setmetatable(t, mt)`: `a` = a table, `b` = a table or the integer 0 (no metatable); the helper does what `base_setmetatable`
    /// does (the old metatable of `t` has no `__metatable`, `mt` has no `__gc`, then the store with the collector barrier) and returns 1,
    /// or does nothing and returns 0 (the guard then exits and the interpreter runs the call, which raises its errors and registers
    /// finalizers).
    pub const SETMT: u32 = 9;
    /// F2: `a == b` of two long strings (content compare): operands the two strings; result 2 when equal, 1 when not (0 never: the guard that
    /// follows the helper is an "alloc" guard, the recorder then guards the result against the recorded outcome).
    pub const STREQ: u32 = 10;
    /// F2: `a < b` of two strings (any lengths; flag bits 0 / 3 = `a` / `b` long): 2 when true, 1 when false (bytewise, as `less_than`).
    pub const STRLT: u32 = 11;
    /// F2: `a <= b` of two strings, as [`STRLT`].
    pub const STRLE: u32 = 12;
    /// F2: `math.random(low, up)` of integers: `a` = the C closure `math.random`, `b` = low, third = up; the result is the drawn integer plus
    /// one (0 = "did nothing": an empty interval, the value -1, another closure; the guard then exits and the interpreter runs the call).
    pub const RANDOM: u32 = 13;
    /// BUNDLE-GM: one step of a `gmatch` iterator (`TFORCALL` of `gmatch_aux`): `a` = the iterator closure (a C closure); the helper does the
    /// match step the C function does for a match yielding exactly one string (whole match or one string capture), advances the closure's
    /// position / `lastmatch` upvalues, and returns the string (flag bit 1: a long one); 1 for the end of the iteration (the position is advanced as the C
    /// function does: the guard that follows exits, the interpreter's call then ends the loop), 0 (and no state change) for several or position captures, a pattern error, another closure, a result of the other length class, a GC step due.
    pub const GMATCH: u32 = 14;
    /// BUNDLE-A (`libfind`): plain `string.find(s, p, init, true)`: operands `s`, `p`, third = `init` (an integer); flag bit 0 / 3 = `s` / `p`
    /// is long. The helper searches like the library (`find_plain_pos`) and answers 1 for "not found", `pos + 2` (`pos` = the 0-based start)
    /// when found (never 0); the recorder guards the outcome it saw. Read-only: header-safe.
    pub const FIND: u32 = 15;
    /// BUNDLE-A: `string.find(s, p, init)` whose `plain` argument was false or absent while the pattern had no specials when recorded: as
    /// [`FIND`], but the helper first checks that `p` has no pattern specials *now* and answers 0 (the guard then exits and the interpreter
    /// runs the call) when it has.
    pub const FINDS: u32 = 16;
    /// BUNDLE-C (`tfmt`): `string.format` of a constant format of `%d %x %X %s %c` items (and `-` / `0` / width digits) and one to five
    /// arguments. The kind byte is `FMT_BASE + id` (`id` < 64 = the format's index in `rn_std::lib_string::jit_fmt_register`) for one to three
    /// arguments (operands = the arguments, a constant `nil` fills the absent ones), `FMT_BASE + 64 + id` for four or five: operands = the first
    /// two arguments and the result of the [`FMTX`] op that stashed the rest. The flags carry the argument types (2 bits each from bit 4: 0 integer,
    /// 1 short string, 2 long string, 3 none) and the result kind (bit 1 = long). The helper runs the reference format engine on the values and
    /// answers 0 for anything but a plain success (the interpreter then runs the call and raises its errors); allocating, header-safe like `SUB`.
    pub const FMT_BASE: u32 = 64;
    /// Is `k` a [`FMT_BASE`] kind (either form)?
    pub const fn is_fmt(k: u32) -> bool {
        k >= FMT_BASE && k < FMT_BASE + 128
    }
    /// Is `k` the form of [`FMT_BASE`] kinds that takes its trailing arguments from the stash of a [`FMTX`] op?
    pub const fn is_fmt_ext(k: u32) -> bool {
        k >= FMT_BASE + 64 && k < FMT_BASE + 128
    }
    /// BUNDLE-C: the stash op of the extended `FMT` form: operands = up to three arguments (a constant nil fills the absent ones; types in the flags as for
    /// `FMT`); the helper keeps their values (and their number) in a thread-local cell for the very next `FMT` op, which takes its third operand from
    /// this op's result (so they stay together through every pass) and clears the cell; result 1. Header-safe (touches nothing in the heap).
    pub const FMTX: u32 = 17;
    /// BUNDLE-H (`libcall`): `string.char(a, b)` of two integers: operands `a`, `b`; result a two-byte string, 0 for a code above 255.
    pub const CHAR2: u32 = 18;
    /// BUNDLE-H: `string.char(a, b, c)` of three integers (operands `a`, `b`, third); a three-byte string, 0 for a code above 255.
    pub const CHAR3: u32 = 19;
    /// BUNDLE-H: `math.random()` (the float form): `a` = the C closure `math.random`; the result is the top 53 bits of the draw plus one (never 0
    /// for a success; 0 = another closure, which the guard exits on). The recorder converts: `(raw - 1) * 2^-53`, exactly `Rand::to_float`.
    pub const RANDF: u32 = 20;
    /// BUNDLE-H: `string.lower(s)`: operand `s` (flag bit 0: long); the result has the length of `s` (flag bit 1: long). Allocating, header-safe.
    pub const LOWER: u32 = 21;
    /// BUNDLE-H: `string.upper(s)`, as [`LOWER`].
    pub const UPPER: u32 = 22;
    /// BUNDLE-H: `string.reverse(s)`, as [`LOWER`].
    pub const REVERSE: u32 = 23;
    /// BUNDLE-H: `string.rep(s, n)`: operands `s`, `n` (an integer); the result (flag bit 1: long) is `n` copies, the empty string for `n <= 0`;
    /// 0 when it would exceed [`REP_MAX`] bytes (the guard exits and the interpreter runs the call, which allocates it or raises).
    pub const REP: u32 = 24;
    /// BUNDLE-H: `string.rep(s, n, sep)`: operands `s`, `n`, third = `sep` (flag bit 4: `sep` is long), as [`REP`].
    pub const REPS: u32 = 25;
    /// BUNDLE-H: the longest result of `REP` / `REPS` the helper builds (bytes).
    pub const REP_MAX: usize = 1 << 22;
    /// T8 (`libcall` bit 10, docs/JIT_TRACE.md section 44.2): `string.find(s, p, init)` with a real pattern that has no captures: operands `s`, `p`, third =
    /// `init` (an integer); flag bit 0 / 3 = `s` / `p` is long. The helper runs the library's matcher (`find_with`): 1 = no match, `end << 32 | (start + 1)`
    /// for a match (`start` the 1-based start, `end` the 1-based end, both below 2^31), 0 = "did nothing" (a capture or a position capture, a pattern error,
    /// a string of 2^31 bytes or more: the guard exits and the interpreter runs the call). Read-only: header-safe, no allocation.
    pub const FINDP: u32 = 26;
    /// T8 (`libcall` bit 11, docs/JIT_TRACE.md section 44.2): `string.match(s, p, init)` whose pattern has no capture or exactly one string capture: as [`FINDP`], but
    /// the span answered is that of the result (the capture, or the whole match when there is none); the recorder follows it with `SUB(s, start, end)`, which makes the
    /// result string. 0 = "did nothing" (several captures, a position capture, a pattern error, a string of 2^31 bytes or more).
    pub const FINDM: u32 = 27;
    /// Section 78.1 (`stitch` bit 2): the end of a `gmatch` iteration (`TFORCALL` of `gmatch_aux` when no match is left): `a` = the iterator
    /// closure. The helper answers 1 and advances the position upvalue as the C function's final step does when no match is left; when a match
    /// is left (or the closure is another one) it answers 0 and changes nothing (the guard exits and the interpreter runs the step).
    pub const GMATCH_END: u32 = 28;
    /// Section 78.1 (`stitch` bit 4): `string.gmatch(s, p)` of two strings: `a` = `s`, `b` = `p` (flag bits 0 / 3: long). The helper allocates the
    /// iterator closure the C function returns (upvalues `s`, `p`, 0, -1) and returns it (a C closure); 0 when the allocation fails.
    pub const GMATCH_NEW: u32 = 29;
    /// Section 84.2 (`mrset`): `luaH_resizearray(t, n)` of `SETLIST` with an open count (`{ f() }`): `a` = a table, `b` = the new array size
    /// (an integer, larger than the current one); result 1, 0 when the allocation fails (nothing changed: the guard exits and the interpreter runs
    /// the `SETLIST`, which raises the memory error). Moves the array part: not header-safe.
    pub const ASIZE: u32 = 30;
    /// Number of kinds (below [`FMT_BASE`]).
    pub const COUNT: u32 = 31;
    /// Section 127B.2 (`closrec`): `CLOSURE` of the child prototype `a` (a raw `KPTR`) whose upvalues are all captured from the stack (at most
    /// two): `b` / third = their values (a constant `0` for an absent one; the types come from the operands' IR types, 4 bits each in the flags
    /// from bit 0: 1 integer, 2 float, 3 short string, 4 long string, 5 table, 6 Lua closure). The helper builds the closure with closed upvalues
    /// holding the values (see `Rec::closure_op` for why that is the interpreter's result) and returns it; 0 when the collector's debt says no.
    pub const CLOSURE: u32 = 32;
    /// Section 129B.1: one more upvalue of a closure `LIB closure` built: `a` = the closure, `b` = the value (type code in the flags: 1-6 as
    /// for `CLOSURE`, 7 = an `UpVal` pointer inherited from the enclosing closure), third = the constant upvalue index; index 255 marks the
    /// closure as made by the main chunk (`set_mainmade`, no value). Returns the closure (never 0 unless the upvalue allocation fails).
    pub const CLUPV: u32 = 33;
    /// `io.write(s)` of one string argument (`wanted == 0`): `a` = string (`fl & 1` = long). Writes to
    /// the default output stream and returns 1 on success, or 0 if closed/error (guard exits to interpreter).
    pub const IOWRITE: u32 = 34;
    /// Fused `io.write(string.char(b))` (`wanted == 0`): `a` = integer byte code. Returns 0 if `a > 255`
    /// or default output is closed/error (guard exits at `string.char`'s snapshot); else writes 1 byte
    /// directly into the buffered output stream and returns 1.
    pub const IOWRITE_BYTE: u32 = 35;
    /// `tonumber(s, base)`: operands `s` (short/long string, flag bit 0 = long), `base` (int); writes parsed int to `exit_area.args[1..3]` and returns its pointer, or 0 on error/nil.
    pub const TONUM_BASE: u32 = 36;
    /// `coroutine.status(co)`: operand `co` (thread); returns interned short string (`"running"`, `"dead"`, `"suspended"`, `"normal"`), or 0 if GC is due.
    pub const CORO_STATUS: u32 = 37;
    /// `table.concat(t [, sep])`: `a` = the table, `b` = the separator string or a constant zero; the result (flag bit 1: long) is the concatenation, 0 for a table
    /// with a metatable, an element that is not a string or a number, a result above [`REP_MAX`] bytes or of the other length class,
    /// or a collector step due. Reads the table: not header-safe.
    pub const CONCAT: u32 = 38;
    /// `string.gsub(s, p, repl)` with a string replacement, first result only: `a` = `s`, `b` = `p` (flag bit 3: long), third = `repl`
    /// (flag bit 4: long). The result (flag bit 1: long) is the new string, or `s` itself when nothing was replaced; 0 for a pattern or
    /// replacement error, a result above [`REP_MAX`] bytes or of the other length class, or a collector step due. Reads strings only.
    pub const GSUB: u32 = 39;
    /// `string.match(s, p, init)` whose pattern has two to [`MATCH_CAPS`] captures: operands as [`FINDM`]. The captures' spans are
    /// left for the [`MATCHCAP`] ops that follow; 1 = no match, else [`matchn_code`] of the number of captures and which of them are
    /// positions, 0 for anything else (a pattern error, another number of captures than two or more, a string of 2^31 bytes or more).
    pub const MATCHN: u32 = 40;
    /// Capture `b` (a constant) of the [`MATCHN`] right before it (`a` = its result): `end << 32 | (start + 1)` of a string capture,
    /// `1 << 63 | position` of a position capture.
    pub const MATCHCAP: u32 = 41;
    /// Most captures [`MATCHN`] takes.
    pub const MATCH_CAPS: usize = 16;
    /// `string.find(s, p, init)` whose pattern has one to [`MATCH_CAPS`] - 1 captures: as [`MATCHN`], with the span of the whole
    /// match as capture 0 and the pattern's captures behind it.
    pub const FINDN: u32 = 42;
    /// The result of [`MATCHN`] for `n` captures, bit `i` of `positions` set when capture `i` is a position.
    pub fn matchn_code(n: usize, positions: u32) -> u64 {
        2 + n as u64 + 64 * u64::from(positions)
    }
    /// The names `TYPENAME` produces, by index.
    pub const TYPENAMES: [&str; 10] = [
        "nil", "boolean", "number", "string", "table", "function", "thread", "userdata", "integer",
        "float",
    ];
}

/// Types of IR values (5.2): one Lua tag each (the mapping to `rn_core::value` tags is generated by the P2 builder,
/// as `t15::TagSet` does), plus raw machine types.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    /// `nil`.
    Nil,
    /// `false`.
    False,
    /// `true`.
    True,
    /// Integer.
    Int,
    /// Float.
    Num,
    /// Short string.
    ShrStr,
    /// Long string.
    LngStr,
    /// Table.
    Tab,
    /// Light C function.
    Lfn,
    /// Lua closure.
    Lcf,
    /// C closure.
    Ccl,
    /// Full userdata.
    Udata,
    /// Light userdata.
    LUdata,
    /// Coroutine.
    Thread,
    /// Raw 64-bit integer (counts, indices).
    I64,
    /// Untagged pointer (array base, node, `UpVal`, `Proto`).
    P64,
    /// Raw 32-bit (array size).
    U32,
}

/// Table header fields of [`TOp::Fload`] (offsets come from `jit_layout::table`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Field {
    /// Array part size.
    Asize,
    /// Array part base.
    Array,
    /// Metatable pointer.
    Metatable,
    /// Metamethod absence flags.
    Flags,
    /// log2 of the node vector size.
    Lsizenode,
    /// Node vector.
    Node,
}

/// What a pointer constant points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PtrKind {
    /// `Proto`.
    Proto,
    /// Lua closure.
    LClosure,
    /// A registered builtin (`math.sqrt` ...), compared by address.
    Builtin,
    /// `UpVal`.
    UpVal,
    /// Other (a table, a stack address ...).
    Raw,
}

/// A constant of the trace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KVal {
    /// Integer.
    Int(i64),
    /// Float, as bits (interning is by bits, so `-0.0` and NaNs stay distinct).
    Num(u64),
    /// `nil` / `false` / `true`: the type says which.
    Pri(Ty),
    /// Pointer with its kind.
    Ptr(u64, PtrKind),
}

/// Identity of a prototype for dependency edges (TR32): its address. P6 adds the generation-checked `TrId` API.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ProtoKey(pub usize);

/// One IR instruction. 16 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ins {
    /// Operation.
    pub op: TOp,
    /// Result type.
    pub t: Ty,
    /// `F_GUARD | F_PHI | F_LOOPINV | F_MARK`.
    pub flags: u8,
    /// First operand.
    pub a: Ref,
    /// Second operand.
    pub b: Ref,
    /// Previous instruction of the same op (CSE chain), `NOREF` at the end.
    pub prev: Ref,
    /// Op-specific word: snapshot index of a guard, slot flags, immediate.
    pub aux: u32,
}

impl Ins {
    /// The `aux` word of this op with its third operand replaced by `r` (renumbering): `Lib` keeps its kind in the low byte.
    #[inline(always)]
    pub const fn aux_with_third(&self, r: Ref) -> u32 {
        match self.op {
            TOp::Lib => (self.aux & 0xFF) | (r as u32) << 8,
            // BUNDLE-L A (`aidx`): the low half is the ref of the complemented index, the high half the displacement (`aidx_disp`)
            TOp::Aref => (self.aux & 0xFFFF_0000) | r as u32,
            _ => r as u32,
        }
    }

    /// The third value operand of the ops that have one (`Tset`: the value, kept in `aux`), `None` for the others. Code
    /// that renumbers or visits refs must handle it besides `a` / `b` (`ref_operands`).
    #[inline(always)]
    pub const fn third(&self) -> Option<Ref> {
        match self.op {
            TOp::Tset => Some(self.aux as Ref),
            TOp::Concat if self.aux != 0 => Some(self.aux as Ref),
            TOp::Lib if self.aux >> 8 != 0 => Some((self.aux >> 8) as Ref),
            TOp::Aref if self.aux & 0xFFFF != 0 => Some((self.aux & 0xFFFF) as Ref),
            // section 108.1: the kind of a dynamic-number store
            TOp::Hstore if self.flags & F_DYN != 0 => Some(self.aux as Ref),
            _ => None,
        }
    }
}

/// Which landing label of tier 1 an exit continues at (TR5.4): the label before a block's count (a head) or after it.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Land {
    /// The pre-count label of a block head: `land = 0`.
    #[default]
    Pre,
    /// A label in the middle of a block: `land = rem[pc]` instructions were prepaid by the head.
    Mid,
}

/// A snapshot: the interpreter state before instruction `pc` (TR3a). The map is a window of
/// [`TraceIr::snapmap`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Snap {
    /// The instruction (of the frame at depth `frame`) the exit re-executes in tier 1.
    pub pc: u32,
    /// Depth of `pc`'s frame (0 = root).
    pub frame: u8,
    /// `(start, len)` into `TraceIr::snapmap`.
    pub map: (u32, u16),
    /// Number of inlined frames to materialise (`0`: the inline stub restores it).
    pub nframes: u8,
    /// TR5.4: an exit stores `vb + refund` to the budget word, where `vb` is the budget register at the guard and
    /// `refund = n_charged - fetches(pc) - land(pc)` (`n_charged` is the charge already taken in this segment).
    pub refund: i32,
    /// Landing label kind of `pc` in tier 1.
    pub land: Land,
    /// Exit-count slot, owned by P6 (7.9); `0` in P0.
    pub count: u32,
    /// F4 (TR22b relaxed): `0` = the exit sets `thread.top = ci.top` of the innermost frame; otherwise `top_slot + 1`
    /// with `top_slot` the root-relative stack slot the interpreter's `thread.top` holds before `pc` (the instruction is
    /// a consumer of a multiple-result sequence: `CALL B=0`, `RETURN B=0`, `TAILCALL B=0`, `SETLIST B=0`).
    pub top: u16,
    /// N2a (RETF): the segment the snapshot's guard executes in: `0` = the entry segment (slots relative to the root frame of
    /// the trace entry), `k >= 1` = after the k-th `RETF` (slots relative to the base of the frame that RETF returned into;
    /// `TraceIr::segs[k]` describes it). Always 0 unless `TrLimits::retf` is set.
    pub seg: u8,
}

/// [`SnapEntry::flags`]: the slot is a function slot of an inlined frame (restored from the closure).
pub const SNAP_FUNC: u16 = 1;

/// [`SnapEntry::flags`] (allocation sinking, S0): the entry describes a *sunk table* held by slot `slot`. `r` is the constant
/// `Int(b | c << 16)` (the `NEWTABLE` operands `B`, `C`); the `SNAP_SFIELD` entries that follow it are its fields in insertion
/// order. The exit restore allocates the table and stores its fields (TR26c).
pub const SNAP_SUNK: u16 = 2;
/// [`SnapEntry::flags`]: first half of a field of the preceding `SNAP_SUNK` entry: `slot` = [`SNAP_PSEUDO`], `r` = the key
/// (a `KVal::Ptr` constant: the interned short string); the next entry is its `SNAP_SFVAL`.
pub const SNAP_SFKEY: u16 = 4;
/// [`SnapEntry::flags`]: second half of a sunk field: `slot` = [`SNAP_PSEUDO`], `r` = the value.
pub const SNAP_SFVAL: u16 = 16;
/// [`SnapEntry::flags`]: slot `slot` holds the *same* sunk table as the slot whose number is the `Int` constant `r` (the
/// restore stores that slot's table here too: identity).
pub const SNAP_SALIAS: u16 = 8;
/// [`SnapEntry::flags`] (BUNDLE-2, `sinkmt`): `slot` = [`SNAP_PSEUDO`], `r` = the metatable of the preceding `SNAP_SUNK` table (set after its fields).
pub const SNAP_SMT: u16 = 32;
/// [`SnapEntry::flags`] (R1, `regcarry`): a *dense* entry: the slot holds the unmodified leading `SLOAD` of a root whose guard-free entry may be taken with the
/// value in a register (the stack slot can be stale there), so every exit of the root restores it, with its tag (never elided).
pub const SNAP_CARRY: u16 = 64;
/// [`TOp::Sload`] op bits (`aux_bits`) of a *carried* load (R1, half A): the slot's value is handed over in a register by the exit of the parent trace
/// (`TraceIr::carry_in`), the stack slot may be stale. The load is an unchecked, position-less definition at the start of the trace: it emits no code
/// where it stands (the entry sequence loads it from the stack, or moves it from the parent's location).
pub const SLOAD_CARRIED: u32 = 2;
/// [`TOp::Sload`] op bits (section 88.3, `eflazy`): a checked load that `entry_checks` left at its first use because its entry check failed persistently at
/// the head. Its guard is a body exit even when its snapshot is the empty map at the head (a first use before any store): an entry check there would fail
/// the entries as before, and the head would be re-recorded until it is blacklisted (serpent_ser's `pairs` loop at line 66 pc 172).
pub const SLOAD_LAZY: u32 = 4;
/// Polymorphic non-`-0.0` numeric guard for no-op `x = x + 0` / `x = x - 0`: accepts `LUA_VNUMINT` or any `LUA_VNUMFLT != -0.0` without pinning the slot to `Int` or `Num`.
pub const SLOAD_ANYNUM: u32 = 8;
/// [`SnapEntry::flags`] (section 108.1, `numwiden`): `slot` = [`SNAP_PSEUDO`], `r` = the kind (an `Int` 0 / 1) of the dynamic number ([`F_DYN`]) of the
/// entry right before it (a stack slot or a sunk field value): the restore writes the integer of the float when the kind is 1, else the float.
pub const SNAP_NKIND: u16 = 128;
/// Any of the sunk-table entry kinds.
pub const SNAP_SUNK_ANY: u16 = SNAP_SUNK | SNAP_SFKEY | SNAP_SFVAL | SNAP_SALIAS | SNAP_SMT;
/// [`SnapEntry::flags`] (section 154G, `ivreduce`): a stack-slot entry whose slot holds the *negation* of the integer `r` (the loop variable `j` of a
/// peeled counted loop is `-ne`, the carried negated index `ne`: the restore writes `0 - r`, the loop carries no register for `j`).
pub const SNAP_NEG: u16 = 256;
/// `slot` values at or above this are not stack slots (the field entries of a sunk table).
pub const SNAP_PSEUDO: u16 = 0x8000;

/// One slot of a snapshot map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapEntry {
    /// Root-relative stack slot.
    pub slot: u16,
    /// The value (a constant or an instruction).
    pub r: Ref,
    /// `SNAP_FUNC` or 0.
    pub flags: u16,
}

/// An inlined frame (5.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameLink {
    /// The callee.
    pub proto: ProtoKey,
    /// Root-relative slot of the callee's function slot.
    pub func_slot: u16,
    /// The caller's `CALL` instruction.
    pub call_pc: u32,
    /// Results wanted by the call.
    pub nresults: i16,
    /// F4: the frame was entered by a `TAILCALL` (`CIST_TAIL` in its `callstatus`).
    pub tail: bool,
    /// P-E: a vararg callee: the number of extra arguments (`CallInfo::nextraargs`, written by the restore);
    /// `func_slot` is the *shifted* function slot (`luaT_adjustvarargs`). `-1`: not a vararg frame.
    pub nextra: i32,
    /// N3: a metamethod frame run in place (`CIST_MMRET`; its `ctx` / the thread's `nCcalls` are rebuilt by the restore).
    pub mm: bool,
}

/// N2a (RETF): one segment of a trace that has executed `RETF`s. `segs[0]` describes the entry root; `segs[k]` (k >= 1) the
/// frame the k-th `RETF` returned into. A slot `s` of segment k is the stack index `base_k + s`, with
/// `base_k = base_0 - shift_k`, so it is the entry-relative slot `s - shift_k` (negative for the caller region).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seg {
    /// The prototype that runs in this segment's root frame (landing labels, frame restore keys).
    pub proto: ProtoKey,
    /// `Proto.code` of `proto` (the root frame's `savedpc` base for exits in this segment).
    pub code: u64,
    /// Cumulative number of slots between this segment's base and the entry base.
    pub shift: u16,
    /// Number of frames popped since the entry (`RETF`s executed).
    pub pops: u8,
    /// The caller's `CALL` pc this segment continues after, and that CALL's `A`.
    pub call_pc: u32,
    /// `A` of the CALL.
    pub a: u16,
    /// The `RETF` instruction that opens the segment.
    pub retf_ins: Ref,
}

/// A recorded trace (5.1).
/// Section 114C: the entry of [`TraceIr::kmemo`] for `v` (a multiplicative hash of the value's words).
#[inline(always)]
fn kmemo_slot(v: KVal) -> usize {
    let (a, b) = match v {
        KVal::Int(i) => (i as u64, 1),
        KVal::Num(n) => (n, 2),
        KVal::Pri(t) => (t as u64, 3),
        KVal::Ptr(a, k) => (a, 4 + k as u64),
    };
    ((a ^ b.wrapping_mul(0x9E37_79B9)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize
}

#[derive(Clone, Debug, Default)]
pub struct TraceIr {
    /// N2a: the segments of a trace with `RETF`s (`segs[0]` = the entry root); empty when the feature is unused.
    pub segs: Vec<Seg>,
    /// Instructions, in order.
    pub ins: Vec<Ins>,
    /// Constants.
    pub k: Vec<KVal>,
    /// BUNDLE-2: index of `k` for [`TraceIr::konst`] (value -> ref); covers the first `kidx_n` constants (rebuilt when `k` changed behind its back).
    #[doc(hidden)]
    pub kidx: crate::fx::HashMap<KVal, Ref>,
    #[doc(hidden)]
    pub kidx_n: usize,
    /// Section 114C (`rec2`): a direct-mapped memo of [`TraceIr::konst`] (64 entries by a hash of the value; empty = off). An entry is only
    /// trusted when the constant it names still holds the value and lies within the constants the index covers (the first occurrence).
    #[doc(hidden)]
    pub kmemo: Vec<Ref>,
    /// Section 128V: the number of constants `kmemo` indexes.
    #[doc(hidden)]
    pub kmemo_n: usize,
    /// Snapshots.
    pub snaps: Vec<Snap>,
    /// Snapshot maps (windows of `Snap::map`).
    pub snapmap: Vec<SnapEntry>,
    /// Inlined frames of the snapshots.
    pub frames: Vec<FrameLink>,
    /// The `LOOP` marker (pre-roll below, body above); `None`: rolled layout (7.8).
    pub loop_at: Option<Ref>,
    /// Prototypes the trace depends on (TR32).
    pub deps: Vec<ProtoKey>,
    /// The loop head: prototype and pc.
    pub head: (ProtoKey, u32),
    /// Stack extent in slots above the root base the trace touches (TR6a).
    pub extent: u16,
    /// Maximum inline depth (TR6b).
    pub depth: u8,
    /// Per segment (pre-roll, body): total instructions fetched in one iteration (TR5.1).
    pub counts: Vec<u32>,
    /// P-E2: a function-entry root: every exit except the final one (before the root frame's `RETURN`, the last guard)
    /// leaves the trace early and counts for the ineffective-trace rule like a pre-roll exit.
    pub fn_root: bool,
    /// Section 111B.6 (`recx` bit 4): a root that starts at a consumer of a multiple-result sequence (the head behind a `CALL` with `C = 0`)
    /// was recorded for one value of the interpreter's `top`: `0` = none, otherwise `top_slot + 1` (root-relative). The entry checks compare
    /// `thread.top` with it (a failure continues in tier 1 at the head, like a failed room check).
    pub entry_top: u16,
    /// P-M3: the trace ends with a native self-call: after the writeback, the frame of the callee (this very prototype) is
    /// pushed as tier 1's flat `CALL` pushes it, and control continues at the loop top of the new frame. The last IR
    /// instruction is the always-failing placeholder guard of a stitching exit (assembled to nothing).
    pub rec_call: Option<RecCall>,
    /// P-M3: the trace ends with a native `RETURN1` of the root frame (see [`RecRet`]); the only writeback entry is the
    /// returned value, stored into the function slot. Like `rec_call`, the last IR instruction is the placeholder guard.
    pub rec_ret: Option<RecRet>,
    /// E2 (`idfold`): a `GETUPVAL` of the family's self upvalue was folded to the running closure: the trace relies on the region invariant
    /// (docs/JIT_TRACE.md section 34.3).
    pub idfold: bool,
    /// Section 63 (`bhmin`): the trip estimate of the loop instance the root recording ran, taken at the last integer `FORLOOP` of the root frame:
    /// iterations left + 1 + for an upward loop `(index - 1) / step` (the iterations done if the loop started at 1); 0 when none / in a side trace.
    pub rec_trip: u64,
    /// Section 98.1: per `RETF` (index `k`: the pop that ends segment `k`), the refund of a path that leaves the trace right behind the
    /// `RETURN` (`n - fetches` through the `RETURN`, no landing label: the continuation charges itself), as the out-of-line native returns of
    /// lazy `RETF`s at another site (`lzretf` bit 2) need it. Empty: no `RETF`.
    pub seg_refund: Vec<i32>,
    /// Section 78.1 (`stitch` bit 2): the end guard behind a `GMATCH` helper (`NE %gm, 1`) is an ordinary site, not an allocation site, so the loop's
    /// end gets a side trace (which records the end with `GMATCH_END`).
    pub gm_end_site: bool,
    /// Section 92.2 (`libsite`): only the guard `NE %lib, 0` behind a `LIB` helper is an allocation site; its outcome guards (`NE %find, 1`) are
    /// ordinary sites (their exits get side traces).
    pub lib_site: bool,
    /// E5 (`midfold`): a method `SELF` of the family's key on register 0 was folded to the running closure: the trace relies on the region
    /// invariant of section 35.4.
    pub midfold: bool,
    /// Section 79.7 (`dynmiss`): the loops of inlined frames this trace unrolled by `dynunroll` (the frame's `Proto.code` address, the `FORPREP`
    /// pc): a hot exit at one of their guards counts against the site.
    pub dyn_sites: Vec<(u64, u32)>,
    /// BUNDLE-L B: the pre-roll holds the hoisted bounds guards of a counted loop (`opt_loop::Em::plan_bhoist`): a persistent failure of them
    /// re-records the head without the hoist (`HeadData::nohoist`).
    pub hoisted: bool,
    /// Section 113C: the recorder forwarded while it recorded (`opt_mem::RecFwd`): nothing is left for the pass to replace.
    pub rfwd: bool,
    /// F4 (`snapprune`): per pc of the root prototype, the registers a snapshot before that pc may leave out when they hold a
    /// number ([`crate::live::prunable`]); `None`: snapshots are complete (TR3). Only snapshots of the root frame without
    /// inlined frames are pruned ([`PruneInfo::applies`]).
    pub prune: Option<std::sync::Arc<PruneInfo>>,
    /// R1 (`regcarry`): the slots (of the leading `SLOAD` run) whose value a register-carrying entry hands over without writing the stack: every snapshot
    /// used after the run restores them (`SNAP_CARRY` entries, `mod::carry_dense`); empty for every other trace.
    pub carry: Vec<u16>,
    /// Section 167Z (`libnopush`): the stack slots a recorded native's pushed result copy was renamed to nil for (stale stack above the call's results: the
    /// exits restore nil there, the VM holds the copy). Only the recorder-replay tests read it (they compare the restored state with the VM's).
    pub nopush: Vec<u16>,
    /// R1 (`regcarry`, half A): a side trace entered with the exit's values in the parent's registers: the stack slots its carried `SLOAD`s stand for and where
    /// the parent's exit map has their values (in the order of the carried loads) and whether the stack holds their tag; empty for every other trace.
    pub carry_in: Vec<(u16, CarrySrc, bool)>,
    /// R1: the slots of the parent's exit map the side trace never reads (its carried loads were dropped by `mod::carry_demote`): the carry entry stores
    /// them to the stack (slot, type, where the parent's exit map has the value, the stack already holds the tag).
    pub carry_store: Vec<(u16, Ty, CarrySrc, bool)>,
    /// Section 50 (`slink`): the carried loads are for a carry link only: the parent's exit stub has no carry path for this side trace (its carry cell is never
    /// set), the link entry stores what the stub would have stored beyond them.
    pub carry_link: bool,
    /// P1 (`presize`): the recorder's notes of the helper `NEWREF`s tagged [`nrplan::NOTE`] (empty when the knob is off).
    pub presize: Vec<PresizeNote>,
    /// Section 52 (`resink`): the replayed allocations of a side trace (the `TNEW` and the slot that holds it) and the instruction range of the replay
    /// (`XLOAD`s, `TNEW`s, their guards, field stores and `setmetatable`s); the sink pass sinks every one again or reverts the whole replay, then clears them.
    pub replay: Vec<(Ref, u16)>,
    /// See `replay`: `[start, end)` instruction indices.
    pub replay_range: (u32, u32),
    /// Section 52: every replayed allocation stayed sunk: the parent's exit enters this side trace without materialising its tables (`cache::set_rcell`).
    pub resink: bool,
}

/// R1: where the exit map of a parent trace holds the value of a slot a side trace takes over in a register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CarrySrc {
    /// General register `V<n>`.
    G(u8),
    /// Double register `X<n>`.
    X(u8),
    /// Spill slot `n`.
    Spill(u16),
}

/// F4: what the snapshot pruning needs ([`TraceIr::prune`]).
#[derive(Clone, Debug, Default)]
pub struct PruneInfo {
    /// `dead[pc]`: the registers of the root frame that are dead temporaries before `pc`.
    pub dead: Vec<crate::live::Set>,
}

impl PruneInfo {
    /// May an entry of slot `slot` holding a value of type `ty` be left out of a snapshot `s` (the state before `s.pc` in the
    /// root frame, no inlined frames, no open top)? Only plain entries holding numbers or `nil` / booleans: never a
    /// collectable, a function slot or a sunk table.
    pub fn drops(&self, s: &Snap, e: &SnapEntry, ty: Ty) -> bool {
        s.nframes == 0
            && s.frame == 0
            && s.top == 0
            && e.flags == 0
            && matches!(ty, Ty::Int | Ty::Num | Ty::Nil | Ty::False | Ty::True)
            && self
                .dead
                .get(s.pc as usize)
                .is_some_and(|d| crate::live::has(d, u32::from(e.slot)))
    }
}

/// P-M3: the native `RETURN1` that ends a continuation or return trace: the frame must have been called for exactly one
/// result and by a frame suspended after one of the continuation heads (otherwise the placeholder guard exits to tier 1
/// before the instruction); the result is stored into the function slot, the frame popped as tier 1's `RETURN1` pops it,
/// and control continues at the dispatch cell of the continuation head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecRet {
    /// Required `callstatus` of the returning frame (`nresults + 1` = 2).
    pub c: u32,
    /// R2: number of results returned (0: `RETURN0`, 1: `RETURN1`); the caller's `top` is `func + n` after the return.
    pub n: u8,
    /// Section 111B.6 (`recx` bit 3): the one result is the `nil` that the interpreter fills in for a `RETURN0` of a frame called for one
    /// result: the native return is valid only into a caller that wants exactly one result (never one that takes all results).
    pub fill: bool,
}

/// P-M3: the native self-call that ends a function-entry trace (see [`TraceIr::rec_call`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecCall {
    /// Register `A` of the `CALL`: the callee's function slot (root-relative).
    pub a: u16,
    /// Number of arguments (`B - 1`).
    pub nargs: u16,
    /// `callstatus` of the new frame (`C`: wanted results + 1).
    pub c: u32,
    /// `maxstacksize` of the callee.
    pub maxstack: u16,
    /// `Proto.code` base address (the new frame's `savedpc`).
    pub code: u64,
    /// Address of the instruction after the `CALL` (the caller's `savedpc`).
    pub after: u64,
    /// E1 (`recunroll`, docs/JIT_TRACE.md section 34.1): the frames of the unroll chain (the self-calls inlined before this one), outermost
    /// first: the callee's function slot relative to its caller's base (the inlined `CALL`'s `A`) and the caller's continuation address
    /// (`savedpc` after that `CALL`). The push turns them into lazy frames before the final one; `a` is then relative to the innermost.
    pub inl: [(u16, u64); MAX_INL],
    /// E1: entries of `inl` in use (0 = no unrolling: the push of before).
    pub ninl: u8,
}

/// E1: the most inlined frames of an unroll chain (`TrLimits::unrollk - 1`).
pub const MAX_INL: usize = 3;

impl TraceIr {
    /// BUNDLE-C: empties the trace but keeps the buffers' capacity (a reusable scratch IR; the result equals `TraceIr::default()`).
    pub fn reset(&mut self) {
        self.ins.clear();
        self.k.clear();
        self.kidx.clear();
        self.kidx_n = 0;
        if !self.kmemo.is_empty() {
            self.kmemo.fill(0);
        }
        self.kmemo_n = 0;
        self.snaps.clear();
        self.snapmap.clear();
        self.frames.clear();
        self.segs.clear();
        self.loop_at = None;
        self.deps.clear();
        self.head = Default::default();
        self.extent = 0;
        self.depth = 0;
        self.counts.clear();
        self.fn_root = false;
        self.entry_top = 0;
        self.prune = None;
        self.rec_call = None;
        self.rec_ret = None;
        self.idfold = false;
        self.midfold = false;
        self.dyn_sites.clear();
        self.rec_trip = 0;
        self.seg_refund.clear();
        self.lib_site = false;
    }

    /// Is `r` an instruction ref?
    #[inline(always)]
    pub fn is_ins(r: Ref) -> bool {
        r >= REF_BIAS
    }

    /// Appends an instruction and returns its ref.
    pub fn emit(&mut self, ins: Ins) -> Ref {
        assert!(self.ins.len() < MAX_INS, "TooLong");
        self.ins.push(ins);
        REF_BIAS + (self.ins.len() - 1) as Ref
    }

    /// The instruction a ref denotes (panics for a constant).
    pub fn at(&self, r: Ref) -> &Ins {
        assert!(Self::is_ins(r), "constant ref {r}");
        &self.ins[(r - REF_BIAS) as usize]
    }

    /// Interns a constant: one ref per value.
    pub fn konst(&mut self, v: KVal) -> Ref {
        if !self.kmemo.is_empty() {
            return self.konst_tab(v);
        }
        self.konst_slow(v)
    }

    /// Section 128V (S1): [`TraceIr::konst`] through the flat intern table `kmemo` (open addressing over a power-of-two table of refs, at most
    /// half full; it indexes the first `kmemo_n` constants, first occurrence first, and catches up with constants appended behind its back). The
    /// direct-mapped memo with the hash-map index behind it that this replaces cost ~100 instructions per constant on a memo miss.
    fn konst_tab(&mut self, v: KVal) -> Ref {
        if self.kmemo_n != self.k.len() {
            self.kmemo_sync();
        }
        let mask = self.kmemo.len() - 1;
        let mut h = kmemo_slot(v) & mask;
        loop {
            let r = self.kmemo[h];
            if r == 0 {
                break;
            }
            // (MUTANT `kmemo_unverified`: an entry is trusted without looking at the constant it names)
            if self.k[usize::from(r) - 1] == v || super::mutants::active("kmemo_unverified") {
                debug_assert!(
                    super::mutants::any_active()
                        || self.k.iter().position(|&x| x == v) == Some(usize::from(r) - 1),
                    "konst table"
                );
                return r;
            }
            h = (h + 1) & mask;
        }
        assert!(
            self.k.len() + 1 < usize::from(REF_BIAS),
            "too many constants"
        );
        self.k.push(v);
        let r = self.k.len() as Ref;
        self.kmemo[h] = r;
        self.kmemo_n = self.k.len();
        if self.kmemo_n * 2 > self.kmemo.len() {
            self.kmemo_rehash(self.kmemo.len() * 2);
        }
        r
    }

    /// Section 128V: indexes the constants appended since the table last saw `k` (all of them again when `k` got shorter).
    #[cold]
    fn kmemo_sync(&mut self) {
        if self.k.len() < self.kmemo_n {
            self.kmemo.fill(0);
            self.kmemo_n = 0;
        }
        let want = (self.k.len() * 2 + 2).next_power_of_two().max(64);
        if want > self.kmemo.len() {
            let n = self.kmemo_n;
            self.kmemo_rehash(want);
            self.kmemo_n = n;
        }
        let mask = self.kmemo.len() - 1;
        for i in self.kmemo_n..self.k.len() {
            let v = self.k[i];
            let mut h = kmemo_slot(v) & mask;
            loop {
                let r = self.kmemo[h];
                if r == 0 {
                    self.kmemo[h] = i as Ref + 1;
                    break;
                }
                if self.k[usize::from(r) - 1] == v {
                    break;
                }
                h = (h + 1) & mask;
            }
        }
        self.kmemo_n = self.k.len();
    }

    /// Section 128V: rebuilds `kmemo` with `cap` entries from the first `kmemo_n` constants.
    fn kmemo_rehash(&mut self, cap: usize) {
        self.kmemo.clear();
        self.kmemo.resize(cap, 0);
        let mask = cap - 1;
        for i in 0..self.kmemo_n {
            let v = self.k[i];
            let mut h = kmemo_slot(v) & mask;
            loop {
                let r = self.kmemo[h];
                if r == 0 {
                    self.kmemo[h] = i as Ref + 1;
                    break;
                }
                if self.k[usize::from(r) - 1] == v {
                    break;
                }
                h = (h + 1) & mask;
            }
        }
    }

    fn konst_slow(&mut self, v: KVal) -> Ref {
        // (section 111B-R, `RFOLD`: the scan was 45 % of this function at 9 to 24 constants)
        if self.k.len() <= 8 {
            if let Some(i) = self.k.iter().position(|&x| x == v) {
                return i as Ref + 1;
            }
        } else {
            // BUNDLE-2: a hash index (the linear search was 0.7-1.6% of the compile-heavy programs); the first occurrence wins, as in the scan
            if self.kidx_n > self.k.len() {
                self.kidx.clear();
                self.kidx_n = 0;
            }
            while self.kidx_n < self.k.len() {
                self.kidx
                    .entry(self.k[self.kidx_n])
                    .or_insert(self.kidx_n as Ref + 1);
                self.kidx_n += 1;
            }
            if let Some(&r) = self.kidx.get(&v) {
                return r;
            }
        }
        assert!(
            self.k.len() + 1 < usize::from(REF_BIAS),
            "too many constants"
        );
        self.k.push(v);
        self.k.len() as Ref
    }

    /// Section 114C: turns the memo of [`TraceIr::konst`] on (`on`) or off, empty either way.
    pub fn kmemo_set(&mut self, on: bool) {
        self.kmemo.clear();
        self.kmemo_n = 0;
        if on {
            self.kmemo.resize(64, 0);
        }
    }

    /// The value of a constant ref (panics for `NOREF` and instructions).
    pub fn kval(&self, r: Ref) -> KVal {
        assert!(r != NOREF && r < REF_BIAS, "not a constant ref {r}");
        self.k[usize::from(r) - 1]
    }

    /// Appends a snapshot with the given map entries and returns its index.
    pub fn snapshot(&mut self, mut s: Snap, entries: &[SnapEntry]) -> u32 {
        assert!(self.snaps.len() < MAX_SNAPS, "TooLong");
        s.map = (self.snapmap.len() as u32, entries.len() as u16);
        self.snapmap.extend_from_slice(entries);
        self.snaps.push(s);
        (self.snaps.len() - 1) as u32
    }

    /// Section 43.2 (T2b): appends a snapshot whose map entries the caller already wrote to the end of `snapmap` (from `start` on): the same
    /// result as [`TraceIr::snapshot`] with those entries.
    pub fn snapshot_built(&mut self, mut s: Snap, start: usize) -> u32 {
        assert!(self.snaps.len() < MAX_SNAPS, "TooLong");
        s.map = (start as u32, (self.snapmap.len() - start) as u16);
        self.snaps.push(s);
        (self.snaps.len() - 1) as u32
    }

    /// The map entries of snapshot `i`.
    pub fn snap_entries(&self, i: u32) -> &[SnapEntry] {
        let (s, n) = self.snaps[i as usize].map;
        &self.snapmap[s as usize..s as usize + usize::from(n)]
    }
}

// ---- P2: classification, builder, constants ---------------------------------------------------------------------

/// Why building / optimising a trace stopped (docs/JIT_TRACE.md 4.6 and 6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrAbort {
    /// More than [`MAX_INS`] instructions.
    TooLong,
    /// A guard folded to constant false (`Compile(const_guard)`: the recorder disagreed with itself).
    ConstGuard,
}

impl TOp {
    /// Number of operations (size of per-op tables).
    pub const COUNT: usize = TOp::Uvge as usize + 1;

    /// Ops that are guards by definition (their `F_GUARD` flag is always set by the builder).
    #[inline(always)]
    pub const fn always_guard(self) -> bool {
        matches!(
            self,
            TOp::Eq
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
                | TOp::Poll
                | TOp::Budget
                | TOp::Retf
                | TOp::Lroot
        )
    }

    /// Integer compare guards (`Eq..Uge`).
    #[inline(always)]
    pub const fn is_icmp(self) -> bool {
        matches!(
            self,
            TOp::Eq | TOp::Ne | TOp::Lt | TOp::Le | TOp::Gt | TOp::Ge | TOp::Ult | TOp::Uge
        )
    }

    /// Ops the CSE pass (6.2) may merge: class N (pure, possibly with a guard that depends only on the operands) and
    /// the pure guards. Loads, stores, calls with effects, `Sload`, `Poll`, `Budget` and control ops never.
    #[inline(always)]
    pub const fn is_cse(self) -> bool {
        matches!(
            self,
            TOp::Kptr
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
                | TOp::Aref
                | TOp::Hrefk
                | TOp::Hrefv
                | TOp::Hmiss
                | TOp::Hshape
                | TOp::Uref
                | TOp::Uvrel
                | TOp::Calln
        )
    }

    /// Integer ops whose operands commute exactly (floats keep their operand order, TR11).
    #[inline(always)]
    pub const fn is_commutative(self) -> bool {
        matches!(
            self,
            TOp::Add | TOp::Mul | TOp::Band | TOp::Bor | TOp::Bxor | TOp::Eq | TOp::Ne
        )
    }

    /// Which of `a`, `b` are refs (the others are raw numbers: `Sload` slot, `Budget` charge, `Fload` field).
    #[inline(always)]
    pub const fn ref_operands(self) -> (bool, bool) {
        match self {
            TOp::Sload | TOp::Budget | TOp::Tvirt | TOp::Xload | TOp::Lroot => (false, false),
            TOp::Retf => (true, false),
            TOp::Fload
            | TOp::Uvrel
            | TOp::Hload
            | TOp::Tlen
            | TOp::Snew
            | TOp::Strto
            | TOp::Sstore => (true, false),
            TOp::Tnew => (false, false),
            _ => (true, true),
        }
    }

    /// Display name.
    pub const fn name(self) -> &'static str {
        match self {
            TOp::Kint => "KINT",
            TOp::Knum => "KNUM",
            TOp::Kpri => "KPRI",
            TOp::Kptr => "KPTR",
            TOp::Sload => "SLOAD",
            TOp::Add => "ADD",
            TOp::Sub => "SUB",
            TOp::Mul => "MUL",
            TOp::Neg => "NEG",
            TOp::Band => "BAND",
            TOp::Bor => "BOR",
            TOp::Bxor => "BXOR",
            TOp::Bnot => "BNOT",
            TOp::Shl => "SHL",
            TOp::Shr => "SHR",
            TOp::Idiv => "IDIV",
            TOp::Mod => "MOD",
            TOp::Fadd => "FADD",
            TOp::Fsub => "FSUB",
            TOp::Fmul => "FMUL",
            TOp::Fdiv => "FDIV",
            TOp::Fneg => "FNEG",
            TOp::Fabs => "FABS",
            TOp::Fsqrt => "FSQRT",
            TOp::Ffloor => "FFLOOR",
            TOp::Fmin => "FMIN",
            TOp::Fmax => "FMAX",
            TOp::ConvNumInt => "CONV",
            TOp::F2iExact => "F2I",
            TOp::Eq => "EQ",
            TOp::Ne => "NE",
            TOp::Lt => "LT",
            TOp::Le => "LE",
            TOp::Gt => "GT",
            TOp::Ge => "GE",
            TOp::Ult => "ULT",
            TOp::Uge => "UGE",
            TOp::Fcmp => "FCMP",
            TOp::Eqref => "EQREF",
            TOp::Fload => "FLOAD",
            TOp::Aref => "AREF",
            TOp::Aload => "ALOAD",
            TOp::Astore => "ASTORE",
            TOp::Uref => "UREF",
            TOp::Uload => "ULOAD",
            TOp::Ustore => "USTORE",
            TOp::Tbar => "TBAR",
            TOp::Calln => "CALLN",
            TOp::Loop => "LOOP",
            TOp::Phi => "PHI",
            TOp::Poll => "POLL",
            TOp::Budget => "BUDGET",
            TOp::Hrefk => "HREFK",
            TOp::Hrefv => "HREFV",
            TOp::Hmiss => "HMISS",
            TOp::Hshape => "HSHAPE",
            TOp::Xload => "XLOAD",
            TOp::Lib => "LIB",
            TOp::Hload => "HLOAD",
            TOp::Hstore => "HSTORE",
            TOp::Newref => "NEWREF",
            TOp::Tnew => "TNEW",
            TOp::Strto => "STRTO",
            TOp::Snew => "SNEW",
            TOp::Concat => "CONCAT",
            TOp::Atouch => "ATOUCH",
            TOp::Uvrel => "UVREL",
            TOp::Uvge => "UVGE",
            TOp::Tlen => "TLEN",
            TOp::Tset => "TSET",
            TOp::Tvirt => "TVIRT",
            TOp::Sstore => "SSTORE",
            TOp::Tnext => "TNEXT",
            TOp::Retf => "RETF",
            TOp::Lroot => "LROOT",
            TOp::Tailf => "TAILF",
        }
    }
}

impl Ty {
    /// Display name.
    pub const fn name(self) -> &'static str {
        match self {
            Ty::Nil => "nil",
            Ty::False => "false",
            Ty::True => "true",
            Ty::Int => "int",
            Ty::Num => "num",
            Ty::ShrStr => "str",
            Ty::LngStr => "lstr",
            Ty::Tab => "tab",
            Ty::Lfn => "lfn",
            Ty::Lcf => "lcf",
            Ty::Ccl => "ccl",
            Ty::Udata => "udata",
            Ty::LUdata => "ludata",
            Ty::Thread => "thread",
            Ty::I64 => "i64",
            Ty::P64 => "p64",
            Ty::U32 => "u32",
        }
    }
}

impl KVal {
    /// The type of a constant.
    pub const fn ty(self) -> Ty {
        match self {
            KVal::Int(_) => Ty::Int,
            KVal::Num(_) => Ty::Num,
            KVal::Pri(t) => t,
            // N7: a registered builtin is a light C function value (it can be stored into a slot: `ipairs(t)`'s iterator)
            KVal::Ptr(_, PtrKind::Builtin) => Ty::Lfn,
            KVal::Ptr(..) => Ty::P64,
        }
    }
}

impl TraceIr {
    /// Is `r` a constant ref (not `NOREF`, not an instruction)?
    #[inline(always)]
    pub fn is_const(r: Ref) -> bool {
        r != NOREF && r < REF_BIAS
    }

    /// The type of the value `r` denotes.
    pub fn ty_of(&self, r: Ref) -> Ty {
        if Self::is_ins(r) {
            self.at(r).t
        } else {
            self.kval(r).ty()
        }
    }

    /// Interns an integer constant.
    pub fn kint(&mut self, i: i64) -> Ref {
        self.konst(KVal::Int(i))
    }

    /// Interns a float constant (by bits).
    pub fn knum(&mut self, f: f64) -> Ref {
        self.konst(KVal::Num(f.to_bits()))
    }

    /// The integer constant `r` denotes, if it is one.
    pub fn as_int(&self, r: Ref) -> Option<i64> {
        match Self::is_const(r).then(|| self.kval(r)) {
            Some(KVal::Int(i)) => Some(i),
            _ => None,
        }
    }

    /// The float constant `r` denotes, if it is one.
    pub fn as_num(&self, r: Ref) -> Option<f64> {
        match Self::is_const(r).then(|| self.kval(r)) {
            Some(KVal::Num(b)) => Some(f64::from_bits(b)),
            _ => None,
        }
    }
}

/// Incremental trace construction with the optimisations of 6.1 / 6.2 applied at emission time (LuaJIT's design: an
/// instruction is folded, then looked up in the per-op chain of [`Ins::prev`], and only then appended). `fold` /
/// `cse` mirror the `-fold` / `-cse` switches of `RUSTYNAIL_JIT_TRACE_OPT`.
#[derive(Clone, Debug)]
pub struct Builder {
    /// The trace under construction.
    pub ir: TraceIr,
    heads: [Ref; TOp::COUNT],
    /// Constant folding on.
    pub fold: bool,
    /// CSE on.
    pub cse: bool,
    /// DYNMASK: may two [`HREF_DYN`] `HREFV`s of the same operands be merged? Only for a builder whose input has no op that can rehash a table
    /// (the loop optimiser's: it gives up on `NEWREF` and friends, `opt_mem::header_safe_ins`).
    pub cse_dyn_href: bool,
    /// Upvalue-load instructions (`UREF` / `UVREL` / `UGE` / `ULOAD`) that CSE merged into an earlier one: the recorder charges them against the deep
    /// recording's IR budget when `cloreuse` is on (they are the instructions the closure substitution saves).
    pub cse_uv_hits: u32,

    /// Section 113C: forwarding while recording (the recorder's builder only): loads, stores, header loads, bounds guards and
    /// dynamic-mask `HREFV`s are looked up in [`super::opt_mem::RecFwd`] before they are appended.
    pub rfwd: Option<Box<super::opt_mem::RecFwd>>,
}

impl Builder {
    /// A builder with the given pass switches.
    pub fn new(fold: bool, cse: bool) -> Builder {
        Builder {
            ir: TraceIr::default(),
            heads: [NOREF; TOp::COUNT],
            fold,
            cse,
            cse_dyn_href: false,
            cse_uv_hits: 0,

            rfwd: None,
        }
    }

    /// Section 43.2 (T2b): the builder of a recording: its vectors start with the capacity of a typical trace (the recorder's `ins`, `snaps` and `snapmap`
    /// grew by doubling through six to eight reallocations, with a copy each, at every recording).
    pub fn for_recording(fold: bool, cse: bool) -> Builder {
        let mut b = Builder::new(fold, cse);
        b.ir.ins.reserve(512);
        b.ir.snaps.reserve(64);
        b.ir.snapmap.reserve(1024);
        b.ir.kidx.reserve(64);
        b
    }

    /// Section 111B-R (`cspeed` lever `RPOOL`): [`Builder::for_recording`] in the (empty) vectors of an earlier recording.
    pub fn for_recording_in(
        fold: bool,
        cse: bool,
        ins: Vec<Ins>,
        snaps: Vec<Snap>,
        snapmap: Vec<SnapEntry>,
    ) -> Builder {
        let mut b = Builder::new(fold, cse);
        b.ir.ins = ins;
        b.ir.snaps = snaps;
        b.ir.snapmap = snapmap;
        b.ir.ins.reserve(512);
        b.ir.snaps.reserve(64);
        b.ir.snapmap.reserve(1024);
        b.ir.kidx.reserve(64);
        b
    }

    /// A builder with the switches of `o`.
    pub fn with_opts(o: &super::TraceOpts) -> Builder {
        Builder::new(o.fold, o.cse)
    }

    /// Emits `op` with the usual flags (`F_GUARD` for the always-guard ops). A guard proven true is removed and
    /// yields [`NOREF`]; a guard proven false is `Err(ConstGuard)`.
    pub fn emit(&mut self, op: TOp, t: Ty, a: Ref, b: Ref, aux: u32) -> Result<Ref, IrAbort> {
        self.emit_flags(op, t, 0, a, b, aux)
    }

    /// Section 113C: the lookups of forwarding while recording for the instruction `ins` (not appended yet): `Some`: its value (or the
    /// result of appending it here); `None`: the caller goes on with `ins` (an `HSTORE` may have lost its check, `dyn_floor` is set for
    /// a dynamic-mask `HREFV`). Out of line: [`Builder::emit_flags`] stays small for every other op.
    #[inline(never)]
    fn rfwd_pre(
        &mut self,
        ins: &mut Ins,
        dyn_floor: &mut Option<Ref>,
    ) -> Option<Result<Ref, IrAbort>> {
        let (op, t, a, b, aux) = (ins.op, ins.t, ins.a, ins.b, ins.aux);
        if matches!(op, TOp::Aload | TOp::Uload | TOp::Hload) {
            // (section 136G: the common case without moving the forwarding state out of the builder and back)
            let f = self.rfwd.as_deref_mut()?;
            return f.load(&mut self.ir, ins, &self.heads, self.cse).map(Ok);
        }
        let mut f = self.rfwd.take().unwrap();
        let r = match op {
            TOp::Fload => {
                // (a plain header load: by its key; `Field::Array` may carry a `tabsep` table id in `aux`)
                let plain = ins.flags == 0 && (ins.aux == 0 || ins.b == Field::Array as Ref);
                let hit = if plain {
                    f.hdr_get(a, b, t)
                } else {
                    self.find_from(ins, f.floor(a))
                };
                Some(match hit {
                    Some(r) => {
                        f.stats[4] += 1;
                        Ok(r)
                    }
                    None => {
                        let r = self.emit_raw(*ins);
                        if let (true, Ok(r)) = (plain, &r) {
                            f.hdr_put(a, b, t, *r);
                        }
                        self.rfwd = Some(f);
                        return Some(r);
                    }
                })
            }
            TOp::Astore if f.self_store(&self.ir, ins, &self.heads, self.cse) => Some(Ok(NOREF)),
            TOp::Hstore => {
                if ins.flags & F_GUARD != 0
                    && aux_bits(aux) & 1 != 0
                    && f.hstore_known(&self.ir, ins, &self.heads, self.cse)
                {
                    ins.flags &= !F_GUARD;
                    ins.aux = 0;
                }
                None
            }
            TOp::Ult
                if ins.flags & F_GUARD != 0
                    && self.cse
                    && !(TraceIr::is_const(a) && TraceIr::is_const(b)) =>
            {
                f.bounds_known(&self.ir, a, b).then_some(Ok(NOREF))
            }
            TOp::Hrefv if is_dyn_href(op, aux) => {
                *dyn_floor = Some(f.floor(super::opt_mem::fload_root(&self.ir, a)));
                None
            }
            _ => None,
        };
        self.rfwd = Some(f);
        r
    }

    /// [`Builder::emit`] with explicit flags (`F_GUARD` for `Idiv`, `Mod`, `F2iExact`, checked `Sload` and `Aload`).
    pub fn emit_flags(
        &mut self,
        op: TOp,
        t: Ty,
        flags: u8,
        a: Ref,
        b: Ref,
        aux: u32,
    ) -> Result<Ref, IrAbort> {
        let mut ins = Ins {
            op,
            t,
            flags: if op.always_guard() {
                flags | F_GUARD
            } else {
                flags
            },
            a,
            b,
            prev: NOREF,
            aux,
        };
        // Section 113C: forwarding while recording
        let mut dyn_floor = None;
        if self.rfwd.is_some()
            && matches!(
                op,
                TOp::Aload
                    | TOp::Uload
                    | TOp::Hload
                    | TOp::Fload
                    | TOp::Astore
                    | TOp::Hstore
                    | TOp::Ult
                    | TOp::Hrefv
            )
        {
            if let Some(r) = self.rfwd_pre(&mut ins, &mut dyn_floor) {
                return r;
            }
        }
        // (section 111B-R, `RFOLD`: [`super::fold::quick`] before [`super::fold::fold`])
        if self.fold && super::fold::quick(&mut ins) != super::fold::Quick::Keep {
            match super::fold::fold(&mut self.ir, ins)? {
                super::fold::Fold::Ref(r) => return Ok(r),
                super::fold::Fold::Drop => return Ok(NOREF),
                super::fold::Fold::Keep(i) => ins = i,
            }
        }
        if self.cse
            && op.is_cse()
            && !(op == TOp::Calln && aux == super::interp::CALLN_CLOCK)
            && (self.cse_dyn_href
                || dyn_floor.is_some()
                || !is_dyn_href(op, aux)
                || super::mutants::active("dynmask_cse_merge"))
        {
            // (MUTANT `dynmask_cse_merge`: a dynamic-mask `HREFV` is merged across the recorder's barriers too)
            let floor = if super::mutants::active("dynmask_cse_merge") {
                NOREF
            } else {
                dyn_floor.unwrap_or(NOREF)
            };
            if let Some(r) = self.find_from(&ins, floor) {
                if matches!(
                    op,
                    TOp::Uref | TOp::Uvrel | TOp::Uge | TOp::Uvge | TOp::Uload
                ) {
                    self.cse_uv_hits += 1;
                }
                return Ok(r);
            }
        }
        self.emit_raw(ins)
    }

    /// Section 204BM (`recfast` bit 32): see [`super::opt_mem::RecFwd::fresh_hload_ok`] (the builder has the CSE switch).
    #[inline]
    pub fn hload_fresh(&self, hr: Ref) -> bool {
        self.rfwd
            .as_deref()
            .is_some_and(|f| f.fresh_hload_ok(&self.ir, hr, self.cse))
    }

    /// N2b: emits a [`TOp::Retf`] (`a` = the site constant, `b` = raw `A + 1`, `aux` = `guard_aux(snapshot, bits)`) and cuts the `UVREL` chain:
    /// `UVREL` is relative to the root base, which `RETF` moves, so nothing before it may be merged with anything after it. The cut makes the
    /// `RETF` itself the head of the `Uvrel` chain (it never equals a `Uvrel`, and its `prev` links older `RETF`s only), so `find` stops there:
    /// no per-instruction test in `emit_raw`. Every pass that rebuilds IR through a `Builder` emits a `RETF` through this function.
    pub fn emit_retf(&mut self, a: Ref, b: Ref, aux: u32) -> Result<Ref, IrAbort> {
        let r = self.emit_raw(Ins {
            op: TOp::Retf,
            t: Ty::Nil,
            flags: F_GUARD,
            a,
            b,
            prev: NOREF,
            aux,
        })?;
        if !super::mutants::active("retf_uvrel_cse") {
            self.heads[TOp::Uvrel as usize] = r;
            self.heads[TOp::Uvge as usize] = r;
        }
        Ok(r)
    }

    /// Section 86.1: emits a [`TOp::Tailf`] (`a` = the callee closure, `b` = its `KPTR` proto constant, `aux` = its `maxstacksize`). The base does not
    /// move, so the `UVREL` chain stays.
    pub fn emit_tailf(&mut self, a: Ref, b: Ref, aux: u32) -> Result<Ref, IrAbort> {
        self.emit_raw(Ins {
            op: TOp::Tailf,
            t: Ty::Nil,
            flags: 0,
            a,
            b,
            prev: NOREF,
            aux,
        })
    }

    /// Section 111B-P (`nofwd`): links instruction `n`, which is in `ir.ins` already, into the CSE chain of its op, as [`Builder::emit_raw`] does
    /// for an appended one (a pass that walks a trace in place: every instruction before `n` that stays was linked, the others were not).
    pub fn relink(&mut self, n: usize) {
        let op = self.ir.ins[n].op as usize;
        self.ir.ins[n].prev = self.heads[op];
        self.heads[op] = REF_BIAS + n as Ref;
    }

    /// Section 111B-P: makes `r` the head of the CSE chain of `op` (the cut of [`Builder::emit_retf`], for a pass that walks in place).
    pub fn set_head(&mut self, op: TOp, r: Ref) {
        self.heads[op as usize] = r;
    }

    /// Section 114C: the latest instruction of `op` appended through this builder (the head of its CSE chain; `NOREF`: none).
    #[inline]
    pub fn latest(&self, op: TOp) -> Ref {
        self.heads[op as usize]
    }

    /// Appends `ins` as is (links the CSE chain).
    pub fn emit_raw(&mut self, mut ins: Ins) -> Result<Ref, IrAbort> {
        if self.ir.ins.len() >= MAX_INS {
            return Err(IrAbort::TooLong);
        }
        ins.prev = self.heads[ins.op as usize];
        let r = self.ir.emit(ins);
        self.heads[ins.op as usize] = r;
        if let Some(f) = self.rfwd.as_deref_mut() {
            // (a memory access is logged, an op that is not header-safe is a barrier; nothing else is looked at)
            if matches!(
                ins.op,
                TOp::Aload | TOp::Uload | TOp::Hload | TOp::Astore | TOp::Ustore | TOp::Hstore
            ) || !super::opt_mem::header_safe(ins.op)
            {
                f.appended(&self.ir, &ins, r);
            }
        }
        Ok(r)
    }

    /// The `LOOP` marker (records `loop_at`).
    pub fn loop_marker(&mut self) -> Result<Ref, IrAbort> {
        let r = self.emit_raw(Ins {
            op: TOp::Loop,
            t: Ty::I64,
            flags: 0,
            a: NOREF,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        })?;
        self.ir.loop_at = Some(r);
        Ok(r)
    }

    /// A `PHI` with pre-roll value `a`; the body value is set later by [`Builder::set_phi`].
    pub fn phi(&mut self, t: Ty, a: Ref) -> Result<Ref, IrAbort> {
        self.emit_raw(Ins {
            op: TOp::Phi,
            t,
            flags: F_PHI,
            a,
            b: NOREF,
            prev: NOREF,
            aux: 0,
        })
    }

    /// Sets the body value of `phi`.
    pub fn set_phi(&mut self, phi: Ref, body: Ref) {
        let i = (phi - REF_BIAS) as usize;
        assert_eq!(self.ir.ins[i].op, TOp::Phi);
        self.ir.ins[i].b = body;
    }

    /// The CSE lookup (6.2): the latest identical instruction of the op chain. The search stops at the larger operand
    /// ref (an identical instruction cannot precede its operands). Guards compare their op bits, not the snapshot
    /// (the earlier guard dominates on a straight line).
    pub fn find(&self, ins: &Ins) -> Option<Ref> {
        self.find_from(ins, NOREF)
    }

    /// [`Builder::find`] among the instructions behind `floor` (section 113C: the recorder's barrier).
    pub fn find_from(&self, ins: &Ins, floor: Ref) -> Option<Ref> {
        let lim = ins.a.max(ins.b);
        let guard = ins.flags & F_GUARD != 0;
        let mut c = self.heads[ins.op as usize];
        while c > floor && c >= lim {
            let o = self.ir.at(c);
            let same_aux = if guard {
                aux_bits(o.aux) == aux_bits(ins.aux)
            } else {
                o.aux == ins.aux
            };
            if o.a == ins.a
                && o.b == ins.b
                && o.t == ins.t
                && same_aux
                && (o.flags & F_GUARD != 0) == guard
            {
                return Some(c);
            }
            c = o.prev;
        }
        None
    }

    /// The finished trace.
    pub fn finish(self) -> TraceIr {
        self.ir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_frozen() {
        assert_eq!(std::mem::size_of::<Ins>(), 16);
        assert_eq!(std::mem::size_of::<TOp>(), 1);
        assert_eq!(std::mem::size_of::<Ty>(), 1);
    }

    /// DYNMASK: two `HREFV` with `HREF_DYN` of the same table and key are never merged by the recorder's builder (a `NEWREF` between them can
    /// rehash the table: the second walk must read the table again); the loop optimiser's builder (`cse_dyn_href`) merges them, and the other
    /// `HREFV` forms still merge. Detector of `dynmask_cse_merge`.
    #[test]
    fn dynamic_mask_hrefv_is_never_merged() {
        let build = |cse_dyn: bool, bits: u32| {
            let mut b = Builder::new(true, true);
            b.cse_dyn_href = cse_dyn;
            let t = b
                .emit_raw(Ins {
                    op: TOp::Sload,
                    t: Ty::Tab,
                    flags: 0,
                    a: 1,
                    b: 0,
                    prev: NOREF,
                    aux: 0,
                })
                .unwrap();
            let k = b
                .emit_raw(Ins {
                    op: TOp::Sload,
                    t: Ty::ShrStr,
                    flags: 0,
                    a: 2,
                    b: 0,
                    prev: NOREF,
                    aux: 0,
                })
                .unwrap();
            let aux = guard_aux(0, bits);
            let h1 = b.emit_flags(TOp::Hrefv, Ty::P64, 0, t, k, aux).unwrap();
            let h2 = b.emit_flags(TOp::Hrefv, Ty::P64, 0, t, k, aux).unwrap();
            (h1, h2)
        };
        let (a, b) = build(false, HREF_DYN | HREF_NIL);
        assert_ne!(a, b, "two dynamic-mask HREFV merged");
        let (a, b) = build(true, HREF_DYN | HREF_NIL);
        assert_eq!(a, b, "the loop optimiser's builder does not merge");
        let (a, b) = build(false, 5);
        assert_eq!(a, b, "the node-count form merges as before");
        assert!(
            is_dyn_href(TOp::Hrefv, guard_aux(3, HREF_DYN))
                && !is_dyn_href(TOp::Hrefv, guard_aux(3, 7))
                && !is_dyn_href(TOp::Aref, guard_aux(3, HREF_DYN))
        );
    }

    #[test]
    fn constants_are_interned_and_refs_ordered() {
        let mut t = TraceIr::default();
        let a = t.konst(KVal::Int(7));
        let b = t.konst(KVal::Num(0.0f64.to_bits()));
        let c = t.konst(KVal::Num((-0.0f64).to_bits()));
        assert_eq!(a, t.konst(KVal::Int(7)));
        assert_ne!(b, c, "-0.0 and 0.0 stay distinct");
        let i = t.emit(Ins {
            op: TOp::Add,
            t: Ty::Int,
            flags: 0,
            a,
            b: a,
            prev: NOREF,
            aux: 0,
        });
        assert!(a != NOREF && a < REF_BIAS && i >= REF_BIAS && TraceIr::is_ins(i));
        assert_eq!(t.kval(a), KVal::Int(7));
        assert_eq!(t.at(i).op, TOp::Add);
    }
}
