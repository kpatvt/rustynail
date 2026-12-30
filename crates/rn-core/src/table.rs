//! Lua tables: port of Lua 5.5 `ltable.c`/`ltable.h`.
//!
//! * array part: values (8-byte payloads) stored *inverted* before a `u32` length hint, followed by one
//!   tag byte per slot (`concretesize`), exactly like the reference — 9 bytes per slot;
//! * hash part: chained scatter table with Brent's variation, 24-byte [`Node`]s, `lastfree` pointer
//!   stored just before the node array for hash parts with at least 8 nodes;
//! * identical sizing (`computesizes`/`rehash`), border search (`getn` with the `lenhint`) and
//!   traversal order (`next`) as the reference, so `#t` and `pairs` order match it exactly for
//!   non-pointer keys.
//!
//! **5.4** (`--cfg rustynail_lua54`): the same layout with the 5.4 `ltable.c` policies as `cfg`
//! arms: `computesizes`/`rehash`, a `lastfree` pointer for every hash part, the array limit
//! `alimit` (kept in the hint slot, `BITRAS`) with `luaH_getn` and `luaH_getint`'s limit update
//! (`alimit_touch`), and the plain `hash_search`. `#t` and `pairs` order match the 5.4 reference.
//!
//! `unsafe` is confined to this file's raw-pointer plumbing.
//!
//! **Invariants:** (T1) `array` is null iff `asize == 0`, else it points into a block of
//! `asize * 9 + 4` bytes obtained from the heap's `Mem` at `array - asize * 8` (values at negative
//! indices, `u32` hint at 0, tags from byte 4); (T2) `node` points to `2^lsizenode` initialised nodes
//! (or to the shared immutable dummy node when `flags & BITDUMMY`); for `lsizenode >= 3` a `lastfree`
//! pointer lives in the 8 bytes before `node` within the same allocation and, in the 8 bytes before that, the S4 layout id
//! (allocated but not counted by `collectgarbage('count')`); (T3) node chains (`next`
//! offsets) stay inside the node array; (T4) table keys that are collectable point to live objects
//! unless the key tag is `LUA_TDEADKEY` (then the pointer is only ever compared, never dereferenced).
// (the float-array bit is 0 without the `farr` feature: the tests on it fold away)
#![allow(clippy::bad_bit_mask)]
use crate::gc::{GcHeader, BLACKBIT, WHITEBITS};
use crate::heap::Heap;
use crate::meta::{Tm, MASKFLAGS};
use crate::number::{float_to_int, F2I};
use crate::status::Status;
use crate::string::{LuaString, StrRef, LAZY_HASH};
use crate::value::*;
use std::cell::UnsafeCell;
use std::ptr::NonNull;

/// Bit in `flags` meaning "the hash part is the shared dummy node".
pub const BITDUMMY: u8 = 1 << 6;
/// Only hash parts with at least `2^LIMFORLAST` nodes carry a `lastfree` pointer (5.4: every
/// non-dummy hash part has one).
const LIMFORLAST: u8 = 3;
/// Does a hash part of `2^lsizenode` nodes carry a `lastfree` pointer?
#[inline(always)]
const fn sized_haslastfree(lsizenode: u8) -> bool {
    cfg!(rustynail_lua54) || lsizenode >= LIMFORLAST
}
/// 5.4 `BITRAS`: the array limit (kept in the `lenhint` slot) is not the real array size.
#[cfg(rustynail_lua54)]
pub const BITRAS: u8 = 1 << 7;
/// Section 111A-L (`farr`, 5.5 only): `flags` bit "float array": every slot of the array part is a float, or it is nil / empty **and its payload
/// is a NaN** ([`FARR_NAN`]). A trace's float `ALOAD` from such a table reads the value without the tag byte (which is on another cache line
/// for all but the first slots) and looks at the tag only when the value is a NaN. Tables are born with the bit when [`farr_on`]; the first
/// store of a value that is neither a float nor nil clears it for good (`arr_set`, every inline array store of compiled code); new array
/// slots of a table that still has it get NaN payloads (`fill_empty`). 0 on 5.4, where bit 7 is `BITRAS`: never set, never tested.
///
/// A build knob (cargo feature `farr`, off by default): every array store of the core tests the bit, and a table creation reads the
/// switch, which costs store-heavy programs 3-12 % of their instructions (docs/JIT_TRACE.md section 111A-L.2); without the feature the
/// constant is 0 and all of it folds away.
#[cfg(all(feature = "farr", not(rustynail_lua54)))]
pub const BITFARR: u8 = 1 << 7;
#[cfg(not(all(feature = "farr", not(rustynail_lua54))))]
pub const BITFARR: u8 = 0;
/// The payload of a nil / empty slot of a float array (all-ones quiet NaN, matching trace `ASTORE nil`).
pub const FARR_NAN: u64 = u64::MAX;

/// `farr` process switch: 0 = not read yet, 1 = off, 2 = on. Read once from `RUSTYNAIL_FARR` (`0` = off, anything else = on; default
/// [`FARR_DEFAULT`]). It decides whether new tables are born with the bit, and whether compiled code maintains it: the stores of the
/// tier-1 / tier-1.5 templates and of traces clear the bit only in code generated while the switch is on (the functions here test the
/// table's own bit), so the switch must not change once a state exists ([`set_farr`] is for the start of a test process).
static FARR: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Sets the process switch of [`farr_on`] (tests, embedders): before the first state of the process is created.
pub fn set_farr(on: bool) {
    FARR.store(1 + u8::from(on), std::sync::atomic::Ordering::Relaxed);
}
/// The default of [`farr_on`].
pub const FARR_DEFAULT: bool = true;

/// Are tables born as float arrays ([`BITFARR`])? Always false on 5.4.
#[inline]
pub fn farr_on() -> bool {
    if BITFARR == 0 {
        return false;
    }
    match FARR.load(std::sync::atomic::Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => farr_init(),
    }
}

#[cold]
fn farr_init() -> bool {
    let on = match crate::env_cache::get("RUSTYNAIL_FARR") {
        Some(v) => v != "0",
        None => FARR_DEFAULT,
    };
    FARR.store(1 + u8::from(on), std::sync::atomic::Ordering::Relaxed);
    on
}

/// Test-only mutants of the float-array invariant (feature `jit_trace_mut`): a bit mask, `1` `farr_fill_skip` (new array slots keep their
/// stale payloads), `2` `farr_core_clear_skip` (`arr_set` of a non-float keeps the bit).
#[cfg(feature = "jit_trace_mut")]
static MUT_FARR: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Select the mutants of [`MUT_FARR`] (feature `jit_trace_mut`).
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_farr(bits: u8) {
    MUT_FARR.store(bits, std::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
fn mut_farr(bit: u8) -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_FARR.load(std::sync::atomic::Ordering::Relaxed) & bit != 0;
    #[cfg(not(feature = "jit_trace_mut"))]
    {
        let _ = bit;
        false
    }
}
const MAXABITS: u32 = 31;
/// Largest array part (2^31).
const MAXASIZE: u64 = 1u64 << MAXABITS;
const MAXHBITS: u32 = MAXABITS - 1;
const MAXHSIZE: usize = 1usize << MAXHBITS;
/// Size in bytes of the layout-id slot (S4), stored right before the `lastfree` slot (`node - 16`).
pub const LAYOUT_BYTES: usize = 8;
/// Does a hash part of `2^lsizenode` nodes carry a layout-id slot? Same rule in 5.5 and 5.4: at least 8 nodes (then the
/// part is `[id][lastfree][nodes]`; 5.4 parts below 8 nodes are `[lastfree][nodes]`).
#[inline(always)]
const fn sized_hasid(lsizenode: u8) -> bool {
    lsizenode >= LIMFORLAST
}
/// Bytes in front of the first node of the hash parts the trace compiler allocates inline (`lsizenode` <= 2): 0 on 5.5, the `lastfree`
/// word on 5.4.
pub const CO_SMALL_PREFIX: usize = prefix_bytes(0);
const _: () = assert!(prefix_bytes(2) == CO_SMALL_PREFIX);
/// Bytes in front of the first node for a hash part of `2^lsizenode` nodes (layout id and/or `lastfree`).
#[inline(always)]
const fn prefix_bytes(lsizenode: u8) -> usize {
    (if sized_haslastfree(lsizenode) {
        LASTFREE_BYTES
    } else {
        0
    }) + (if sized_hasid(lsizenode) {
        LAYOUT_BYTES
    } else {
        0
    })
}
/// Size in bytes of the `lastfree` slot, stored right before the first node (A1: the trace compiler writes it).
pub const LASTFREE_BYTES: usize = 8;

/// Results of `pset` (`HOK`...).
pub const HOK: i32 = 0;
pub const HNOTFOUND: i32 = 1;
pub const HNOTATABLE: i32 = 2;
pub const HFIRSTNODE: i32 = 3;

/// The node found (or not: null) by a short-string key lookup, handed from the interpreter's
/// inline store attempt to [`TableRef::psetshortstr_after`].
#[derive(Clone, Copy)]
pub struct StrSlot(*mut Node);

/// Errors from table operations; the VM converts them to Lua errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableError {
    /// "table index is nil"
    NilIndex,
    /// "table index is NaN"
    NanIndex,
    /// allocation failure
    Mem,
    /// "table overflow"
    Overflow,
    /// "invalid key to 'next'"
    InvalidNextKey,
}

impl From<Status> for TableError {
    fn from(_: Status) -> Self {
        TableError::Mem
    }
}

/// A1: what `insertkey` of a short-string key changes in a small hash part (see [`TableRef::plan_shortstr_insert`]): the key
/// goes to node `node` (the chain link of that node becomes `node_next`); when `node != main` the colliding node `main` (which
/// sits in its own main position) gets the chain link `main_next` and `lastfree` (if the hash part has one) moves to index
/// `lastfree`; the header flags become `flags` (`invalidateTMcache`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InsertPlan {
    /// Node that receives the key.
    pub node: u8,
    /// Main position of the key.
    pub main: u8,
    /// New chain link of `main` (equal to its old one in the direct case).
    pub main_next: i32,
    /// New chain link of `node`.
    pub node_next: i32,
    /// New index of the `lastfree` pointer, when the insertion moved it.
    pub lastfree: Option<u8>,
    /// Header `flags` byte after the insertion.
    pub flags: u8,
    /// The hash part has a layout-id slot (8 nodes): the insertion clears it (S4).
    pub layout: bool,
}

/// The hash part as [`TableRef::hash_image`] reports it: per node `(key tag, key payload, chain link, value is empty)`, and the index
/// `lastfree` points at.
pub type HashImage = (Vec<(u8, u64, i32, bool)>, usize);

impl InsertPlan {
    /// The image `img` becomes when the key at address `key` is inserted as this plan says (the new value is not empty).
    pub fn apply(&self, img: &mut HashImage, key: u64) {
        img.0[self.node as usize] = (ctb(LUA_VSHRSTR), key, self.node_next, false);
        if self.node != self.main {
            img.0[self.main as usize].2 = self.main_next;
        }
        if let Some(l) = self.lastfree {
            img.1 = l as usize;
        }
    }
}

/// Hash node: value (payload + tag), key tag, chain offset, key payload. 24 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Node {
    val: Payload,
    val_tt: u8,
    key_tt: u8,
    next: i32,
    key: Payload,
}

// (aligned to 16 so that its address never looks like a co-allocated node vector, see [`co_inline`])
#[repr(align(16))]
struct SyncNode(UnsafeCell<Node>);
// SAFETY: the dummy node is never written (all writes are guarded by `isdummy` checks) and only read.
unsafe impl Sync for SyncNode {}

static DUMMY_NODE: SyncNode = SyncNode(UnsafeCell::new(Node {
    val: Payload::ZERO,
    val_tt: LUA_VEMPTY,
    key_tt: LUA_TDEADKEY,
    next: 0,
    key: Payload::ZERO,
}));

#[inline]
fn dummynode() -> *mut Node {
    DUMMY_NODE.0.get()
}

/// Address of the Lemire `fastmod` magic multiplier table (`[u64; 32]`), for inline JIT table hashing.
pub fn fastmod_table_addr() -> usize {
    FM.as_ptr() as usize
}

/// Section 111A-T: the address of the shared dummy node (the `node` field of a table without a hash part), for the inline `{}` of a trace.
pub fn dummy_node_addr() -> usize {
    dummynode() as usize
}

/// The GC table object.
#[repr(C)]
pub struct Table {
    // The first six fields have the layout of a `GcHeader` (16 bytes: the spare bytes after
    // `marked` hold `flags`, `lsizenode` and `asize`), so the object is 48 bytes as in the reference.
    pub(crate) next: *mut GcHeader,
    pub(crate) tt: u8,
    pub(crate) marked: u8,
    pub(crate) flags: u8,
    pub(crate) lsizenode: u8,
    pub(crate) asize: u32,
    array: *mut u8,
    node: *mut Node,
    pub(crate) metatable: *mut Table,
    pub(crate) gclist: *mut GcHeader,
}

/// Handle to a table owned by a `Heap` (valid while the heap keeps it alive).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TableRef(NonNull<Table>);

/// Test-only mutant `tbl_move_meta_skip` (N2): `arr_move` ignores the metatable guard.
#[cfg(feature = "jit_trace_mut")]
static MUT_TBL_MOVE_META_SKIP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Select the mutant `tbl_move_meta_skip` (feature `jit_trace_mut`).
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_tbl_move_meta_skip(on: bool) {
    MUT_TBL_MOVE_META_SKIP.store(on, std::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
fn mut_tbl_move_meta_skip() -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_TBL_MOVE_META_SKIP.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "jit_trace_mut"))]
    false
}

/// Test-only mutants of the `table` library fast paths of rn-std (M1 / R1, docs/JIT_TRACE.md section 59; feature `jit_trace_mut`): a bit
/// mask, `1` `tmove_presize_holes` ([`TableRef::move_presize`] ignores holes of the source range), `2` `tpop_meta_skip` (the `table.remove(t)`
/// fast path of rn-std ignores the metatable), `4` `gmplus_set_neg_skip` (S6: `[^%x]+` scanned as `%x+` by the rn-std `gmatch` direct scan).
#[cfg(feature = "jit_trace_mut")]
static MUT_TLIB: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Select the mutants of [`mut_tlib`] (feature `jit_trace_mut`).
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_tlib(bits: u8) {
    MUT_TLIB.store(bits, std::sync::atomic::Ordering::Relaxed);
}

/// Is the `table` library fast-path mutant `bit` active (see `set_mut_tlib`; always false without the feature)?
#[inline(always)]
pub fn mut_tlib(bit: u8) -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_TLIB.load(std::sync::atomic::Ordering::Relaxed) & bit != 0;
    #[cfg(not(feature = "jit_trace_mut"))]
    {
        let _ = bit;
        false
    }
}

/// Test-only mutants of the layout-id clears (S4, feature `jit_trace_mut`): a bit mask, `1` `shape_stamp_not_bumped_on_newkey`
/// (the free-main-position insert keeps the id), `2` `shape_collide_move_no_clear` (the collision insert keeps it), `4`
/// `shape_gc_deadkey_reuse` (the GC dead-key marking keeps it), `8` `shape_weak_clear_skip` (the weak-table clears keep it).
#[cfg(feature = "jit_trace_mut")]
static MUT_SHAPE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Select the layout-id mutants (feature `jit_trace_mut`); see [`MUT_SHAPE`] for the bits.
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_shape(mask: u8) {
    MUT_SHAPE.store(mask, std::sync::atomic::Ordering::Relaxed);
}

/// Test-only (feature `jit_trace_mut`): the value a new node vector stores in its layout-id slot (0 = the real behaviour). A nonzero
/// value lets a test observe that the trace's inline `NEWREF` (which writes keys without going through `insertkey`) clears the id.
#[cfg(feature = "jit_trace_mut")]
static MUT_BORN_MARK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Select the born value of the layout-id slot (feature `jit_trace_mut`).
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_born_mark(v: u64) {
    MUT_BORN_MARK.store(v, std::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
fn born_layout_id() -> u64 {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_BORN_MARK.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "jit_trace_mut"))]
    0
}

#[inline(always)]
fn mut_shape(bit: u8) -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_SHAPE.load(std::sync::atomic::Ordering::Relaxed) & bit != 0;
    #[cfg(not(feature = "jit_trace_mut"))]
    {
        let _ = bit;
        false
    }
}

impl TableRef {
    /// # Safety
    /// `p` must be a non-null pointer to a live table.
    #[inline]
    pub unsafe fn from_raw(p: *mut Table) -> TableRef {
        // SAFETY: caller guarantees non-null.
        TableRef(unsafe { NonNull::new_unchecked(p) })
    }
    #[inline]
    pub fn as_ptr(self) -> *mut Table {
        self.0.as_ptr()
    }
    /// Section 111A-L (`farr`): ends the float-array invariant of the table (always allowed: the bit only promises).
    #[inline]
    pub fn farr_clear(self) {
        // SAFETY: a live table (the handle's invariant).
        unsafe { (*self.as_ptr()).flags &= !BITFARR }
    }
}

// ---------------------------------------------------------------------------------------------
// raw accessors
// ---------------------------------------------------------------------------------------------

#[inline]
unsafe fn sizenode(t: *const Table) -> usize {
    // SAFETY: caller passes a valid table.
    1usize << unsafe { (*t).lsizenode }
}
#[inline]
unsafe fn isdummy(t: *const Table) -> bool {
    // SAFETY: valid table.
    unsafe { (*t).flags & BITDUMMY != 0 }
}
#[inline]
unsafe fn haslastfree(t: *const Table) -> bool {
    // SAFETY: valid table.
    unsafe { sized_haslastfree((*t).lsizenode) }
}
#[inline]
unsafe fn lastfree_slot(t: *const Table) -> *mut *mut Node {
    // SAFETY: T2: with lsizenode >= 3 the slot lives right before `node`.
    unsafe { (*t).node.cast::<u8>().sub(LASTFREE_BYTES).cast() }
}
/// S4: the layout-id slot of a hash part with at least 8 nodes (`node - 16`). Born 0 with the node vector; every change of
/// which key lives in which node of the vector stores 0 (see [`clear_layout_id`]).
#[inline]
unsafe fn layout_slot(t: *const Table) -> *mut u64 {
    // SAFETY: T2: with lsizenode >= 3 the slot lives 16 bytes before `node`.
    unsafe {
        (*t).node
            .cast::<u8>()
            .sub(LASTFREE_BYTES + LAYOUT_BYTES)
            .cast()
    }
}
/// S4: invalidate the layout id of `t` (no-op without a slot: the dummy node has `lsizenode == 0`).
#[inline(always)]
unsafe fn clear_layout_id(t: *mut Table) {
    // SAFETY: valid table; the slot exists iff `sized_hasid(lsizenode)` (the dummy node and small parts have none).
    unsafe {
        if sized_hasid((*t).lsizenode) {
            *layout_slot(t) = 0;
        }
    }
}
/// S4 (trace compiler): [`TableRef::layout_descriptor`] of a bare node vector (the exit handler of a shape guard knows the vector and its
/// size, not the table).
///
/// # Safety
/// `node` is the first node of a live hash part of `2^lsizenode` nodes.
pub unsafe fn layout_descriptor_raw(node: *const Node, lsizenode: u8, out: &mut Vec<u64>) {
    out.push(u64::from(lsizenode));
    for i in 0..1usize << lsizenode {
        // SAFETY: `i` is inside the node vector (contract).
        let n = unsafe { &*node.add(i) };
        if n.key_tt != LUA_TNIL {
            out.push((i as u64) << 8 | u64::from(n.key_tt));
            out.push(n.key.addr() as u64);
        }
    }
}

/// S4 (trace compiler): the layout-id slot of a bare node vector, `None` for a part without one (fewer than 8 nodes).
///
/// # Safety
/// As [`layout_descriptor_raw`].
pub unsafe fn layout_slot_of(node: *mut Node, lsizenode: u8) -> Option<*mut u64> {
    if sized_hasid(lsizenode) {
        // SAFETY: T2: the slot lives 16 bytes before the first node.
        Some(unsafe { node.cast::<u8>().sub(LASTFREE_BYTES + LAYOUT_BYTES).cast() })
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// T1 (docs/JIT_TRACE.md section 111A-T): co-allocated small tables
// ---------------------------------------------------------------------------------------------

/// Offset of the hash part (its prefix, then the nodes) inside a co-allocated table block: the header plus 8 bytes of padding. The
/// padding makes the first node's address `8 (mod 16)`, which no separately allocated node vector has (blocks are 16-aligned and
/// the 5.5 prefix is 0 or 16 bytes), so "the node vector lives in the header block" is an address test and needs no flag bit.
pub const CO_HASH_OFF: usize = std::mem::size_of::<Table>() + 8;

/// T1 knob: the largest `lsizenode` born co-allocated, plus one (0 = off). `0xFF`: not read yet (`RUSTYNAIL_TAB_COALLOC`, default
/// [`COALLOC_DEFAULT`]).
static COALLOC: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0xFF);
/// The default of the T1 knob: tables born with up to `2^(COALLOC_DEFAULT - 1)` nodes are one block.
pub const COALLOC_DEFAULT: u8 = 4;
/// Largest value of the knob: 16 nodes (a 464-byte block, inside the pool's size classes).
pub const COALLOC_MAX: u8 = 5;

/// Sets the T1 knob (tests; `rnlua` reads `RUSTYNAIL_TAB_COALLOC`). Tables that exist keep their form.
pub fn set_coalloc(v: u8) {
    COALLOC.store(v.min(COALLOC_MAX), std::sync::atomic::Ordering::Relaxed);
}

/// 172AG-B knob (`RUSTYNAIL_TAB_ARR`, default on): [`Heap::new_table_arr`].
static TABARR: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0xFF);

/// 172AG-B: is [`Heap::new_table_arr`] enabled?
#[inline]
pub fn tabarr() -> bool {
    let v = TABARR.load(std::sync::atomic::Ordering::Relaxed);
    if v != 0xFF {
        return v != 0;
    }
    tabarr_init()
}

/// Test hook: switch the 172AG-B knob.
#[doc(hidden)]
pub fn set_tabarr(on: bool) {
    TABARR.store(u8::from(on), std::sync::atomic::Ordering::Relaxed);
}

/// 182AQ: level of the knob: 0 off, 1 the 172AG-B path, 2 also the direct pops of the pool's free lists ([`Heap::new_table_arr`]).
#[inline]
pub fn tabarr_level() -> u8 {
    let v = TABARR.load(std::sync::atomic::Ordering::Relaxed);
    if v != 0xFF {
        return v;
    }
    tabarr_init();
    TABARR.load(std::sync::atomic::Ordering::Relaxed)
}

/// Test hook: set the level of the 172AG-B / 182AQ knob.
#[doc(hidden)]
pub fn set_tabarr_level(v: u8) {
    TABARR.store(v.min(2), std::sync::atomic::Ordering::Relaxed);
}

/// Default level of `RUSTYNAIL_TAB_ARR`.
pub const TABARR_DEFAULT: u8 = 2;

#[cold]
fn tabarr_init() -> bool {
    let v = crate::env_cache::get("RUSTYNAIL_TAB_ARR")
        .and_then(|s| s.parse::<u8>().ok())
        .map_or(TABARR_DEFAULT, |v| v.min(2));
    TABARR.store(v, std::sync::atomic::Ordering::Relaxed);
    v != 0
}

/// The T1 knob (see [`set_coalloc`]).
#[inline]
pub fn coalloc() -> u8 {
    let v = COALLOC.load(std::sync::atomic::Ordering::Relaxed);
    if v != 0xFF {
        return v;
    }
    coalloc_init()
}

#[cold]
fn coalloc_init() -> u8 {
    let v = crate::env_cache::get("RUSTYNAIL_TAB_COALLOC")
        .and_then(|s| s.parse::<u8>().ok())
        .unwrap_or(COALLOC_DEFAULT)
        .min(COALLOC_MAX);
    COALLOC.store(v, std::sync::atomic::Ordering::Relaxed);
    v
}

/// T1 mutants (feature `jit_trace_mut`): a bit mask, `1` `coalloc_free_hdr` (a dead co-allocated table gives back only its header's bytes),
/// `2` `coalloc_moveout_count` (the node bytes of an inline part stay accounted when the hash part moves out), `4`
/// `coalloc_lastfree_off` (the `lastfree` pointer of an inline part with one starts one node early), `8` `mattpl_val_order` (a
/// table built from a template gets its values in reverse key order).
#[cfg(feature = "jit_trace_mut")]
static MUT_COALLOC: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Select the T1 mutants (feature `jit_trace_mut`).
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_coalloc(mask: u8) {
    MUT_COALLOC.store(mask, std::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
fn mut_coalloc(bit: u8) -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_COALLOC.load(std::sync::atomic::Ordering::Relaxed) & bit != 0;
    #[cfg(not(feature = "jit_trace_mut"))]
    {
        let _ = bit;
        false
    }
}

/// The middle word of an empty node (`val_tt` = empty, `key_tt` = nil, `next` = 0); the other two words are 0. The inline allocation
/// of the trace compiler writes the same three words per node as [`Heap::new_table_co`].
pub const NODE_EMPTY_W1: u64 = LUA_VEMPTY as u64 | (LUA_TNIL as u64) << 8;

/// T6 (docs/JIT_TRACE.md section 111A-T): the node vector that inserting the short-string keys `k_1 .. k_n` in this order into a fresh
/// hash part of `2^lsize` nodes leaves (the constructor idiom `{ k_1 = .., k_n = .. }`, a sunk table rebuilt at a trace exit), made
/// once by [`table_template`] and stamped out by [`Heap::new_table_tpl`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableTemplate {
    /// log2 of the node count.
    lsize: u8,
    /// The node vector, three words per node, with the keys, their chain links and a placeholder value in the nodes of the keys.
    image: Vec<u64>,
    /// The node index of each key, in insertion order.
    idx: Vec<u8>,
    /// The node index `lastfree` points at after the insertions (parts with a `lastfree` pointer).
    lastfree: u8,
}

impl TableTemplate {
    /// Number of keys.
    pub fn len(&self) -> usize {
        self.idx.len()
    }
    /// No keys?
    pub fn is_empty(&self) -> bool {
        self.idx.is_empty()
    }
}

/// T6: the [`TableTemplate`] of the distinct keys `keys` inserted in order into a fresh hash part of `hsize` nodes (the `NEWTABLE`
/// operand: rounded up to a power of two). `None`: no hash part, more than 16 nodes, more keys than nodes or a repeated key (the
/// insertions would rehash or overwrite), or the 5.4 build.
pub fn table_template(keys: &[StrRef], hsize: u32) -> Option<TableTemplate> {
    if cfg!(rustynail_lua54) || hsize == 0 || hsize > 16 || keys.len() > hsize as usize {
        return None;
    }
    if keys
        .iter()
        .enumerate()
        .any(|(i, k)| keys[..i].iter().any(|j| j.as_ptr() == k.as_ptr()))
    {
        return None;
    }
    let lsize = ceillog2(hsize) as u8;
    let nn = 1usize << lsize;
    let pre = prefix_bytes(lsize);
    let mut buf = vec![0u64; pre / 8 + nn * 3];
    // SAFETY: `buf` holds the prefix words and `nn` nodes (8-aligned, a node is three words); the scratch table points at it for the
    // lifetime of this function only and is never seen by the heap (as in `presize_sim`).
    unsafe {
        let node = buf.as_mut_ptr().cast::<u8>().add(pre).cast::<Node>();
        if sized_haslastfree(lsize) {
            *node.cast::<u8>().sub(LASTFREE_BYTES).cast::<*mut Node>() = node.add(nn);
        }
        for i in 0..nn {
            node.add(i).write(Node {
                val: Payload::ZERO,
                val_tt: LUA_VEMPTY,
                key_tt: LUA_TNIL,
                next: 0,
                key: Payload::ZERO,
            });
        }
        let mut st = blank_table();
        st.node = node;
        st.lsizenode = lsize;
        st.flags = 0;
        let t: *mut Table = &mut st;
        let mut idx = Vec::with_capacity(keys.len());
        for &k in keys {
            if !insertkey(t, &Value::string(k), &Value::TRUE) {
                return None;
            }
        }
        for &k in keys {
            let n = hgetshortstr(t, k.as_ptr());
            if n.is_null() {
                return None;
            }
            idx.push(n.offset_from(node) as u8);
        }
        let lastfree = if sized_haslastfree(lsize) {
            (*node.cast::<u8>().sub(LASTFREE_BYTES).cast::<*mut Node>()).offset_from(node) as u8
        } else {
            0
        };
        Some(TableTemplate {
            lsize,
            image: buf[pre / 8..].to_vec(),
            idx,
            lastfree,
        })
    }
}

/// T1: is a table with a hash part of `hsize` nodes (the `NEWTABLE` operand) born co-allocated under the current knob? (The allocator
/// and the memory limit can still refuse: [`Heap::new_table_co`].)
#[inline]
pub fn co_size_ok(hsize: u32) -> bool {
    hsize != 0 && hsize <= 16 && ceillog2(hsize) < u32::from(coalloc())
}

/// Allocated bytes of the block of a table co-allocated with `2^lsizenode` nodes.
#[inline(always)]
pub const fn co_block_bytes(lsizenode: u8) -> usize {
    (CO_HASH_OFF + sizehash_alloc(lsizenode) + 15) & !15
}

/// T1: is the node vector of `t` inside the table's own block? 5.5 reads the address residue (see [`CO_HASH_OFF`]). The 5.4 prefix of
/// small parts is 8 bytes, so a separate vector has that residue too: 5.4 compares with the one address an inline part of `t` can have
/// (`t + CO_HASH_OFF + prefix`; a separate 16-aligned block would have to start at `t + CO_HASH_OFF`, which is not 16-aligned).
#[inline(always)]
unsafe fn co_inline(t: *const Table) -> bool {
    // SAFETY: valid table.
    unsafe {
        let node = (*t).node as usize;
        if cfg!(rustynail_lua54) {
            node == t as usize + CO_HASH_OFF + prefix_bytes((*t).lsizenode)
        } else {
            node & 8 != 0
        }
    }
}

/// T1: gives up the hash part `(node, lsizenode)` that `t` held before a resize: a separate vector is freed; an inline one (`inline`,
/// read by [`co_inline`] before the resize) is cut off the table's block and handed back to the pool, with the same accounting.
///
/// # Safety
/// `node` is the first node of a live non-dummy hash part of `2^ls` nodes that belonged to `t` and is no longer referenced.
#[inline]
unsafe fn release_hash(heap: &mut Heap, t: *mut Table, node: *mut Node, ls: u8, inline: bool) {
    // SAFETY: the contract above; an inline part is the tail `[t + 48, t + co_block_bytes)` of a pool block.
    unsafe {
        if inline {
            debug_assert_eq!(
                node.cast::<u8>(),
                t.cast::<u8>().add(CO_HASH_OFF + prefix_bytes(ls))
            );
            // (MUTANT `coalloc_moveout_count`: the node bytes stay accounted)
            heap.mem.pool_free_tail(
                t.cast::<u8>().add(std::mem::size_of::<Table>()),
                co_block_bytes(ls) - std::mem::size_of::<Table>(),
                if mut_coalloc(2) {
                    0
                } else {
                    sizehash_bytes(ls)
                },
            );
        } else {
            heap.mem.free_counted(
                node.cast::<u8>().sub(prefix_bytes(ls)),
                sizehash_alloc(ls),
                sizehash_bytes(ls),
            );
        }
    }
}

#[inline]
unsafe fn gnode(t: *const Table, i: usize) -> *mut Node {
    // SAFETY: caller keeps i <= sizenode (T2).
    unsafe { (*t).node.add(i) }
}
#[inline]
unsafe fn nval(n: *const Node) -> Value {
    // SAFETY: T4/V1: stored values are valid; (tag, payload) came from `to_parts`.
    unsafe { Value::from_parts((*n).val_tt, (*n).val) }
}
#[inline]
unsafe fn nval_empty(n: *const Node) -> bool {
    // SAFETY: valid node.
    unsafe { (*n).val_tt & 0x0F == LUA_TNIL }
}
#[inline]
unsafe fn set_nval(n: *mut Node, v: &Value) {
    let (t, p) = v.to_parts();
    // SAFETY: valid node.
    unsafe {
        (*n).val_tt = t;
        (*n).val = p;
    }
}
#[inline]
unsafe fn nkey(n: *const Node) -> Value {
    // SAFETY: T4 — live (or dead, never dereferenced) key.
    unsafe { Value::from_parts((*n).key_tt, (*n).key) }
}
#[inline]
unsafe fn set_nkey(n: *mut Node, k: &Value) {
    let (t, p) = k.to_parts();
    // SAFETY: valid node.
    unsafe {
        (*n).key_tt = t;
        (*n).key = p;
    }
}
#[inline]
unsafe fn key_is_nil(n: *const Node) -> bool {
    // SAFETY: valid node.
    unsafe { (*n).key_tt == LUA_TNIL }
}
#[inline]
unsafe fn key_is_collectable(n: *const Node) -> bool {
    // SAFETY: valid node.
    unsafe { (*n).key_tt & BIT_ISCOLLECTABLE != 0 }
}

#[inline]
unsafe fn arr_tag(t: *const Table, k: usize) -> *mut u8 {
    // SAFETY: T1, k < asize.
    unsafe { (*t).array.add(4 + k) }
}
#[inline]
unsafe fn arr_val(t: *const Table, k: usize) -> *mut Payload {
    // SAFETY: T1, k < asize.
    unsafe { (*t).array.cast::<Payload>().sub(1 + k) }
}
#[inline]
unsafe fn lenhint(t: *const Table) -> *mut u32 {
    // SAFETY: T1, asize > 0.
    unsafe { (*t).array.cast() }
}
#[inline]
unsafe fn arr_get(t: *const Table, k: usize) -> Value {
    // SAFETY: T1/V1.
    unsafe { Value::from_parts(*arr_tag(t, k), *arr_val(t, k)) }
}
#[inline]
unsafe fn arr_set(t: *const Table, k: usize, v: &Value) {
    let (tag, p) = v.to_parts();
    // SAFETY: T1.
    unsafe {
        // both addresses first: the tag store could alias `(*t).array` otherwise
        let (tp, vp) = (arr_tag(t, k), arr_val(t, k));
        *tp = tag;
        *vp = p;
        // section 111A-L (`farr`): a nil keeps the float-array invariant with a NaN payload; any other non-float ends it. Section 116.4:
        // the type first (a float store reads nothing more), the rest out of line, so that the store stays small where it is inlined
        if BITFARR != 0 && tag != LUA_VNUMFLT && (*t).flags & BITFARR != 0 {
            farr_store_cold(t, vp, tag);
        }
    }
}
/// Section 116.4: the maintenance of the float-array invariant by a store of `tag` (not a float) into a table that has [`BITFARR`].
#[cold]
#[inline(never)]
unsafe fn farr_store_cold(t: *const Table, vp: *mut Payload, tag: u8) {
    // SAFETY: caller contract (a live table, `vp` its slot).
    unsafe {
        if tag & 0x0F == LUA_TNIL {
            *vp.cast::<u64>() = FARR_NAN;
        } else if !mut_farr(2) {
            (*t.cast_mut()).flags &= !BITFARR;
        }
    }
}
/// Section 116.4: the array part of `t` grew from `old` to `new` slots. A table is not born a float array: it becomes one here, when its
/// array part grows from at least [`FARR_MIN`] slots that all hold floats (or nothing), so that tables of other values never pay for the
/// invariant (no NaN fill of their new slots, no clearing store; only the type test of a non-float store, [`arr_set`]) and float arrays
/// get the bit once they are big enough for the tag bytes to sit on other cache lines than the values. The empty slots get NaN payloads.
#[inline]
unsafe fn farr_grant(t: *mut Table, old: u32, new: u32) {
    // SAFETY: caller contract (T1, `old <= new == asize`).
    unsafe {
        if BITFARR == 0 || old < 2 || new < FARR_MIN || (*t).flags & BITFARR != 0 {
            return;
        }
        farr_grant_scan(t, old, new);
    }
}
#[inline(never)]
unsafe fn farr_grant_scan(t: *mut Table, old: u32, new: u32) {
    if !farr_on() {
        return;
    }
    // SAFETY: T1.
    unsafe {
        let mut has_flt = false;
        for k in 0..old as usize {
            let tag = *arr_tag(t, k);
            if tag == LUA_VNUMFLT {
                has_flt = true;
            } else if tag & 0x0F != LUA_TNIL && !mut_farr(4) {
                return;
            }
        }
        if !has_flt && old < FARR_MIN && !mut_farr(4) {
            return;
        }
        for k in 0..new as usize {
            if *arr_tag(t, k) & 0x0F == LUA_TNIL {
                *arr_val(t, k).cast::<u64>() = FARR_NAN;
            }
        }
        (*t).flags |= BITFARR;
    }
}
/// Section 116.4: an array part is made a float array (`farr_grant`) when it grows from at least this many slots.
pub const FARR_MIN: u32 = 4;
/// The slots `from..to` of the array part become empty (new slots of a resize). Section 111A-L: with NaN payloads while the table is a
/// float array ([`BITFARR`]).
#[inline]
unsafe fn fill_empty(t: *mut Table, from: u32, to: u32) {
    // SAFETY: T1: `from..to` are slots of the (new) array part.
    unsafe {
        if from < to {
            std::ptr::write_bytes(
                (*t).array.add(4 + from as usize),
                LUA_VEMPTY,
                (to - from) as usize,
            );
            if BITFARR != 0 && (*t).flags & BITFARR != 0 && !mut_farr(1) {
                let mut vp = (*t).array.cast::<u64>().sub(1 + from as usize);
                for _ in from..to {
                    *vp = FARR_NAN;
                    vp = vp.sub(1);
                }
            }
        }
    }
}
/// Section 111A-L: does the array part of `t` satisfy the float-array invariant its `flags` claim (debug checks of the collector and tests)?
///
/// # Safety
/// `t` is a live table.
pub unsafe fn farr_ok(t: *const Table) -> bool {
    // SAFETY: T1.
    unsafe {
        if BITFARR == 0 || (*t).flags & BITFARR == 0 {
            return true;
        }
        (0..(*t).asize as usize).all(|k| {
            let tag = *arr_tag(t, k);
            tag == LUA_VNUMFLT
                || (tag & 0x0F == LUA_TNIL && *arr_val(t, k).cast::<u64>() == FARR_NAN)
        })
    }
}
#[inline]
unsafe fn arr_empty(t: *const Table, k: usize) -> bool {
    // SAFETY: T1.
    unsafe { *arr_tag(t, k) & 0x0F == LUA_TNIL }
}

/// `luaO_ceillog2`.
#[inline]
fn ceillog2(x: u32) -> u32 {
    32 - x.wrapping_sub(1).leading_zeros()
}

fn concretesize(size: u32) -> usize {
    if size == 0 {
        0
    } else {
        size as usize * 9 + 4
    }
}

/// C22-E: physical array capacity (slots) of an array part of `asize` slots: 4 for `asize` 1 and 2, `asize` otherwise (5.4:
/// always `asize`). So growing 1 -> 2 -> 4 slots (the first steps of `t[#t + 1] = x` construction: rehash only produces powers of
/// two) needs no new block, no copy and no free: the array pointer (the end of the value slots) stays, value slot `k` stays at
/// `array - 8 * (k + 1)`, the hint and the tags stay at `array + 0` / `array + 4 + k`. Only the *logical* size
/// `concretesize(asize)` is accounted (`Mem::alloc_counted` / `recount`), so `collectgarbage('count')`, GC debt, `luaH_size`
/// based accounting and the memory limit see exactly what they saw before. The block starts at `array - 8 * arrcap(asize)`; the
/// capacity follows from `asize` alone, so nothing is stored (no header flag: the trace code stores whole `flags` bytes).
/// 3 slots keep exact capacity (constructors like `table.pack(a, b, c)` do not pay for a spare slot that is never used).
#[cfg(not(rustynail_lua54))]
#[inline(always)]
fn arrcap(asize: u32) -> u32 {
    if asize.wrapping_sub(1) < 2 {
        4
    } else {
        asize
    }
}
#[cfg(rustynail_lua54)]
#[inline(always)]
fn arrcap(asize: u32) -> u32 {
    asize
}

/// Bytes that `Heap::new_table` followed by `resize(nasize, nhsize)` allocate (what the `NEWTABLE` instruction
/// counts before its `check_gc`; J5 class-A helpers decide from it whether a GC step would be due). `None` when the
/// sizes are beyond the table limits (the resize would raise an error).
pub fn new_table_bytes(nasize: u32, nhsize: u32) -> Option<usize> {
    if nasize as u64 > MAXASIZE {
        return None;
    }
    let mut n = std::mem::size_of::<Table>() + concretesize(nasize);
    if nhsize > 0 {
        let lsize = ceillog2(nhsize);
        if lsize > MAXHBITS || (1usize << lsize) > MAXHSIZE {
            return None;
        }
        n += sizehash_bytes(lsize as u8);
    }
    Some(n)
}

/// Bytes of a hash part that `collectgarbage("count")`, the GC debt and the memory limit see: the nodes and the `lastfree` slot,
/// as the reference counts them. The layout-id slot (S4) is allocated but not counted (`Mem::alloc_counted`), so every accounting
/// the reference comparison tests (`tests/vm/table_growth_layout.lua`) is unchanged.
const fn sizehash_bytes(lsizenode: u8) -> usize {
    (1usize << lsizenode) * std::mem::size_of::<Node>()
        + if sized_haslastfree(lsizenode) {
            LASTFREE_BYTES
        } else {
            0
        }
}

/// Bytes actually allocated for a hash part: [`sizehash_bytes`] plus the uncounted layout-id slot.
const fn sizehash_alloc(lsizenode: u8) -> usize {
    (1usize << lsizenode) * std::mem::size_of::<Node>() + prefix_bytes(lsizenode)
}

// ---------------------------------------------------------------------------------------------
// hashing
// ---------------------------------------------------------------------------------------------

#[inline]
unsafe fn hashpow2(t: *const Table, n: u32) -> *mut Node {
    // SAFETY: index masked into range.
    unsafe { gnode(t, (n as usize) & (sizenode(t) - 1)) }
}
const fn fm_magic(l: u32) -> u64 {
    let d = ((1u64 << l) - 1) | 1;
    (u64::MAX / d).wrapping_add(1)
}
const FM: [u64; 32] = {
    let mut a = [0u64; 32];
    let mut i = 0;
    while i < 32 {
        a[i] = fm_magic(i as u32);
        i += 1;
    }
    a
};
/// `n % ((2^l - 1) | 1)` (Lemire fastmod, exact for every u32 `n`).
#[inline(always)]
fn fastmod(n: u32, l: u8) -> u32 {
    let d = ((1u64 << l) - 1) | 1;
    let low = FM[(l & 31) as usize].wrapping_mul(n as u64);
    ((low as u128 * d as u128) >> 64) as u32
}
#[inline]
unsafe fn hashmod(t: *const Table, n: u32) -> *mut Node {
    // SAFETY: remainder < sizenode.
    unsafe { gnode(t, fastmod(n, (*t).lsizenode) as usize) }
}

unsafe fn hashint(t: *const Table, i: i64) -> *mut Node {
    let ui = i as u64;
    // SAFETY: indices computed modulo (sizenode-1)|1 < sizenode.
    unsafe {
        if ui <= i32::MAX as u64 {
            gnode(t, fastmod(ui as u32, (*t).lsizenode) as usize)
        } else {
            gnode(t, (ui % (((sizenode(t) - 1) | 1) as u64)) as usize)
        }
    }
}

/// C `frexp` for finite values: returns (mantissa in [0.5,1), exponent).
fn frexp(x: f64) -> (f64, i32) {
    if x == 0.0 || !x.is_finite() {
        return (x, 0);
    }
    let bits = x.to_bits();
    let e = ((bits >> 52) & 0x7FF) as i32;
    if e == 0 {
        // subnormal: scale up by 2^54
        let (m, ex) = frexp(x * f64::from_bits(0x4350_0000_0000_0000));
        return (m, ex - 54);
    }
    let m = f64::from_bits((bits & !(0x7FFu64 << 52)) | (1022u64 << 52));
    (m, e - 1022)
}

/// `l_hashfloat`.
fn hashfloat(n: f64) -> u32 {
    let (m, i) = frexp(n);
    let n = m * 2147483648.0; // -(double)INT_MIN
    match crate::number::float_in_int_range(n) {
        None => 0,
        Some(ni) => {
            let u = (i as u32).wrapping_add(ni as u32);
            if u <= i32::MAX as u32 {
                u
            } else {
                !u
            }
        }
    }
}

/// `mainpositionTV`: the two common key kinds (short string, integer) inline, the rest out of line (P-TINS2:
/// the out-of-line `match` was 15-22 % of a fresh-table insert).
#[inline(always)]
unsafe fn mainposition(t: *const Table, key: &Value) -> *mut Node {
    // SAFETY: strings/objects in keys are live (T4/V1).
    unsafe {
        let tag = key.tag();
        if tag == ctb(LUA_VSHRSTR) {
            if let Some(s) = key.as_string() {
                return hashpow2(t, s.hash());
            }
        } else if tag == LUA_VNUMINT {
            return hashint(t, key.as_int().unwrap_or(0));
        } else if tag == ctb(LUA_VTABLE) {
            return hashmod(t, key.to_parts().1.addr() as u32);
        }
        mainposition_slow(t, key)
    }
}

#[inline(never)]
unsafe fn mainposition_slow(t: *const Table, key: &Value) -> *mut Node {
    // SAFETY: as `mainposition`.
    unsafe {
        match key.tag() {
            LUA_VNUMINT => hashint(t, key.as_int().unwrap_or(0)),
            LUA_VNUMFLT => hashmod(t, hashfloat(key.as_float().unwrap_or(0.0))),
            x if x == ctb(LUA_VSHRSTR) => match key.as_string() {
                Some(s) => hashpow2(t, s.hash()),
                None => gnode(t, 0),
            },
            x if x == ctb(LUA_VLNGSTR) => match key.as_string() {
                Some(s) => hashpow2(t, s.hash()),
                None => gnode(t, 0),
            },
            LUA_VFALSE => hashpow2(t, 0),
            LUA_VTRUE => hashpow2(t, 1),
            _ => {
                let addr = key.to_parts().1.addr();
                hashmod(t, addr as u32)
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// lookup
// ---------------------------------------------------------------------------------------------

unsafe fn equalkey(k1: &Value, n2: *const Node, deadok: bool) -> bool {
    // SAFETY: valid node; strings behind string tags are live (T4).
    unsafe {
        let kt2 = (*n2).key_tt;
        let kt1 = k1.tag();
        if kt1 != kt2 {
            if kt2 == ctb(LUA_VSHRSTR) && kt1 == ctb(LUA_VLNGSTR) {
                let a = k1.as_string().map(crate::string::StrView::as_bytes);
                let kv = nkey(n2);
                let b = kv.as_string().map(crate::string::StrView::as_bytes);
                return a.is_some() && a == b;
            }
            if deadok && kt2 == LUA_TDEADKEY && k1.is_collectable() {
                return k1.to_parts().1.addr() == (*n2).key.addr();
            }
            return false;
        }
        match kt2 {
            LUA_VNIL | LUA_VFALSE | LUA_VTRUE => true,
            LUA_VNUMINT => k1.as_int() == nkey(n2).as_int(),
            LUA_VNUMFLT => k1.as_float() == nkey(n2).as_float(),
            x if x == ctb(LUA_VLNGSTR) => {
                let a = k1.as_string().map(crate::string::StrView::as_bytes);
                let kv = nkey(n2);
                let b = kv.as_string().map(crate::string::StrView::as_bytes);
                a.is_some() && a == b
            }
            _ => k1.to_parts().1.addr() == (*n2).key.addr(),
        }
    }
}

/// `getgeneric`: node holding `key` (possibly with an empty value), or null if absent.
unsafe fn getgeneric(t: *const Table, key: &Value, deadok: bool) -> *mut Node {
    // SAFETY: chains stay inside the node array (T3).
    unsafe {
        let kt = key.tag();
        if kt == ctb(LUA_VTABLE) {
            let kaddr = key.to_parts().1.addr();
            let mut n = hashmod(t, kaddr as u32);
            loop {
                let nkt = (*n).key_tt;
                if (nkt == kt || (deadok && nkt == LUA_TDEADKEY)) && (*n).key.addr() == kaddr {
                    return n;
                }
                let nx = (*n).next;
                if nx == 0 {
                    return std::ptr::null_mut();
                }
                n = n.offset(nx as isize);
            }
        }
        let mut n = mainposition(t, key);
        loop {
            if equalkey(key, n, deadok) {
                return n;
            }
            let nx = (*n).next;
            if nx == 0 {
                return std::ptr::null_mut();
            }
            n = n.offset(nx as isize);
        }
    }
}

#[inline]
fn checkrange(k: i64, limit: u64) -> u32 {
    if (k as u64).wrapping_sub(1) < limit {
        k as u32
    } else {
        0
    }
}
#[inline]
fn arrayindex(k: i64) -> u32 {
    checkrange(k, MAXASIZE)
}
/// 5.4 `luaH_getint` side effect: an integer access to array index `u` (0-based, `< asize`) past
/// the array limit makes `u + 1` the new limit ("probably '#t' is here now"). A no-op in 5.5.
#[inline(always)]
unsafe fn alimit_touch(t: *const Table, u: u64) {
    #[cfg(rustynail_lua54)]
    // SAFETY: T1 — `u < asize`, so the hint slot exists.
    unsafe {
        if (*t).flags & BITRAS != 0 {
            let lim = *lenhint(t) as u64;
            if u >= lim && (u & !lim.wrapping_sub(1)) < lim {
                *lenhint(t) = (u + 1) as u32;
            }
        }
    }
    #[cfg(not(rustynail_lua54))]
    let _ = (t, u);
}
/// 5.4: `alimit_touch(t, first), (t, first + 1), ... (t, first + n - 1)` in this order. The limit never decreases and a touch of an index
/// below it does nothing, so the indices below the current limit are skipped (same final state as the plain loop; a table without
/// `BITRAS` is untouched by every call).
#[cfg(rustynail_lua54)]
#[inline]
unsafe fn alimit_replay_asc(t: *const Table, first: u64, n: u64) {
    // SAFETY: the caller checked every index against `asize` (T1: the hint slot exists).
    unsafe {
        if (*t).flags & BITRAS == 0 {
            return;
        }
        let j0 = (*lenhint(t) as u64).saturating_sub(first).min(n);
        for j in j0..n {
            alimit_touch(t, first + j);
        }
    }
}

/// 5.4: the alternating touches `(s + j, d + j)` of a `table.insert` / `table.remove` / `table.move` element loop within one table, `j` ascending
/// or descending (`backward`); see [`alimit_replay_asc`] for why indices below the limit are skipped.
#[cfg(rustynail_lua54)]
#[inline]
unsafe fn alimit_replay_move(t: *const Table, s: u64, d: u64, n: u64, backward: bool) {
    // SAFETY: as for `alimit_replay_asc`.
    unsafe {
        if (*t).flags & BITRAS == 0 {
            return;
        }
        let hi = s.max(d);
        if backward {
            for j in (0..n).rev() {
                if hi + j < *lenhint(t) as u64 {
                    break; // every lower index is below the (non-decreasing) limit too
                }
                alimit_touch(t, s + j);
                alimit_touch(t, d + j);
            }
        } else {
            let j0 = (*lenhint(t) as u64).saturating_sub(hi).min(n);
            for j in j0..n {
                alimit_touch(t, s + j);
                alimit_touch(t, d + j);
            }
        }
    }
}
#[inline]
unsafe fn ikeyinarray(t: *const Table, k: i64) -> u32 {
    // SAFETY: valid table.
    checkrange(k, unsafe { (*t).asize } as u64)
}
unsafe fn keyinarray(t: *const Table, key: &Value) -> u32 {
    match key.as_int() {
        // SAFETY: valid table.
        Some(i) => unsafe { ikeyinarray(t, i) },
        None => 0,
    }
}

unsafe fn getintfromhash(t: *const Table, key: i64) -> *mut Node {
    // SAFETY: T3.
    unsafe {
        let mut n = hashint(t, key);
        loop {
            if (*n).key_tt == LUA_VNUMINT && (*n).key.int() == key {
                return n;
            }
            let nx = (*n).next;
            if nx == 0 {
                return std::ptr::null_mut();
            }
            n = n.offset(nx as isize);
        }
    }
}

unsafe fn hashkeyisempty(t: *const Table, key: u64) -> bool {
    // SAFETY: valid table.
    unsafe {
        let n = getintfromhash(t, key as i64);
        n.is_null() || nval_empty(n)
    }
}

#[inline(always)]
unsafe fn hgetshortstr(t: *const Table, key: *const LuaString) -> *mut Node {
    // SAFETY: T3; `key` is a live short string.
    unsafe {
        // I-H (lazy hash): a string whose PUC hash was never computed is not a key of any table, so the lookup is a miss without touching the node
        // vector (the walk would start at an arbitrary node: a cache miss the insertion that usually follows could not reuse)
        #[cfg(feature = "str_census")]
        crate::census::key_get(key);
        if LAZY_HASH && (*key).extra_raw() == 0 {
            return std::ptr::null_mut();
        }
        let mut n = hashpow2(t, (*key).short_hash_raw());
        loop {
            if (*n).key_tt == ctb(LUA_VSHRSTR) && (*n).key.addr() == key as usize {
                return n;
            }
            let nx = (*n).next;
            if nx == 0 {
                return std::ptr::null_mut();
            }
            n = n.offset(nx as isize);
        }
    }
}

unsafe fn hgetstr(t: *const Table, key: *const LuaString) -> *mut Node {
    // SAFETY: `key` live.
    unsafe {
        if (*key).is_short() {
            hgetshortstr(t, key)
        } else {
            getgeneric(
                t,
                &Value::string(StrRef(NonNull::new_unchecked(key as *mut LuaString))),
                false,
            )
        }
    }
}

#[inline]
unsafe fn node_value_or_nil(n: *const Node) -> Value {
    // SAFETY: n null or valid.
    unsafe {
        if n.is_null() || nval_empty(n) {
            Value::NIL
        } else {
            nval(n)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// traversal
// ---------------------------------------------------------------------------------------------

unsafe fn findindex(t: *const Table, key: &Value, asize: u32) -> Result<u32, TableError> {
    if key.is_nil() {
        return Ok(0);
    }
    // SAFETY: valid table.
    unsafe {
        let i = keyinarray(t, key);
        if i != 0 {
            return Ok(i);
        }
        let short = key.as_strref().filter(|_| key.tag() == ctb(LUA_VSHRSTR));
        let n = if let Some(s) = short {
            // `getgeneric(.., deadok)` for a short string: the same pointer as a live or dead key
            let p = s.as_ptr().addr();
            if LAZY_HASH && (*s.as_ptr()).extra_raw() == 0 {
                std::ptr::null_mut() // (I-H: not a key anywhere)
            } else {
                let mut n = hashpow2(t, (*s.as_ptr()).short_hash_raw());
                loop {
                    let kt = (*n).key_tt;
                    if (kt == ctb(LUA_VSHRSTR) || kt == LUA_TDEADKEY) && (*n).key.addr() == p {
                        break n;
                    }
                    let nx = (*n).next;
                    if nx == 0 {
                        break std::ptr::null_mut();
                    }
                    n = n.offset(nx as isize);
                }
            }
        } else {
            getgeneric(t, key, true)
        };
        if n.is_null() {
            return Err(TableError::InvalidNextKey);
        }
        let idx = n.offset_from((*t).node) as u32;
        Ok(idx + 1 + asize)
    }
}

// ---------------------------------------------------------------------------------------------
// hash part management
// ---------------------------------------------------------------------------------------------

unsafe fn setnodevector(heap: &mut Heap, t: *mut Table, size: u32) -> Result<(), TableError> {
    // SAFETY: `t` valid (possibly a temporary stack table); fresh allocation initialised below.
    unsafe {
        if size == 0 {
            (*t).node = dummynode();
            (*t).lsizenode = 0;
            (*t).flags |= BITDUMMY;
            return Ok(());
        }
        let lsize = ceillog2(size);
        if lsize > MAXHBITS || (1usize << lsize) > MAXHSIZE {
            return Err(TableError::Overflow);
        }
        let n = 1usize << lsize;
        let block = heap
            .mem
            .alloc_counted(sizehash_alloc(lsize as u8), sizehash_bytes(lsize as u8))?
            .as_ptr();
        let node = block.add(prefix_bytes(lsize as u8)).cast::<Node>();
        if sized_haslastfree(lsize as u8) {
            *node.cast::<u8>().sub(LASTFREE_BYTES).cast::<*mut Node>() = node.add(n);
        }
        if sized_hasid(lsize as u8) {
            *node
                .cast::<u8>()
                .sub(LASTFREE_BYTES + LAYOUT_BYTES)
                .cast::<u64>() = born_layout_id();
        }
        for i in 0..n {
            node.add(i).write(Node {
                val: Payload::ZERO,
                val_tt: LUA_VEMPTY,
                key_tt: LUA_TNIL,
                next: 0,
                key: Payload::ZERO,
            });
        }
        (*t).node = node;
        (*t).lsizenode = lsize as u8;
        (*t).flags &= !BITDUMMY;
        Ok(())
    }
}

unsafe fn freehash(heap: &mut Heap, t: *mut Table) {
    // SAFETY: T2.
    unsafe {
        if !isdummy(t) {
            debug_assert!(!co_inline(t));
            let base = (*t).node.cast::<u8>().sub(prefix_bytes((*t).lsizenode));
            heap.mem.free_counted(
                base,
                sizehash_alloc((*t).lsizenode),
                sizehash_bytes((*t).lsizenode),
            );
        }
    }
}

unsafe fn getfreepos(t: *mut Table) -> *mut Node {
    // SAFETY: T2.
    unsafe {
        #[cfg(rustynail_lua54)]
        if isdummy(t) {
            return std::ptr::null_mut();
        }
        if haslastfree(t) {
            let slot = lastfree_slot(t);
            while *slot > (*t).node {
                *slot = (*slot).sub(1);
                if key_is_nil(*slot) {
                    return *slot;
                }
            }
        } else {
            let mut i = sizenode(t);
            while i > 0 {
                i -= 1;
                let f = gnode(t, i);
                if key_is_nil(f) {
                    return f;
                }
            }
        }
        std::ptr::null_mut()
    }
}

/// `insertkey`: insert a key known to be absent. `false` if there is no free node.
/// The free-main-position case is inline (it is what every reinsertion of `resize` and most inserts hit); a collision
/// goes to the out-of-line [`insertkey_collide`] (P-TINS5).
#[inline(always)]
unsafe fn insertkey_node(t: *mut Table, key: &Value, value: &Value) -> *mut Node {
    // SAFETY: chains and indices stay inside the node array; the dummy node is never written because
    // `isdummy` forces the free-position path, which fails for it.
    unsafe {
        let mp = mainposition(t, key);
        if nval_empty(mp) && !isdummy(t) {
            if !mut_shape(1) {
                clear_layout_id(t);
            }
            set_nkey(mp, key);
            set_nval(mp, value);
            return mp;
        }
        insertkey_collide_node(t, mp, key, value)
    }
}

#[inline(always)]
unsafe fn insertkey(t: *mut Table, key: &Value, value: &Value) -> bool {
    // SAFETY: caller upholds `insertkey_node`'s contract (`t` is a valid non-dummy table).
    unsafe { !insertkey_node(t, key, value).is_null() }
}

/// `insertkey` past the free-main-position test: `mp` is the main position of `key` and is taken (or the table has no hash part).
#[inline(never)]
unsafe fn insertkey_collide_node(
    t: *mut Table,
    mut mp: *mut Node,
    key: &Value,
    value: &Value,
) -> *mut Node {
    // SAFETY: as `insertkey`.
    unsafe {
        {
            let mp_kt = (*mp).key_tt;
            #[cfg(target_arch = "x86_64")]
            if mp_kt == ctb(LUA_VSHRSTR) {
                // Overlap the L3 cache miss on the colliding key's string header with `getfreepos`.
                core::arch::x86_64::_mm_prefetch(
                    (*mp).key.gc() as *const i8,
                    core::arch::x86_64::_MM_HINT_T0,
                );
            }
            let f = getfreepos(t);
            if f.is_null() {
                return std::ptr::null_mut();
            }
            // the key set changes (a live key may move to `f`, `mp` gets a new key)
            if !mut_shape(2) {
                clear_layout_id(t);
            }
            let mut othern = if mp_kt == ctb(LUA_VSHRSTR) {
                let s = (*mp).key.gc() as *const LuaString;
                if (*s).extra_raw() == 0 {
                    LuaString::promote_hash(s);
                }
                hashpow2(t, (*s).hdr.hash.get())
            } else if mp_kt == ctb(LUA_VTABLE) {
                hashmod(t, (*mp).key.addr() as u32)
            } else if mp_kt == LUA_VNUMINT {
                hashint(t, (*mp).key.int())
            } else {
                mainposition(t, &nkey(mp))
            };
            if othern != mp {
                // colliding node is out of its main position: move it to the free slot
                while othern.offset((*othern).next as isize) != mp {
                    othern = othern.offset((*othern).next as isize);
                }
                (*othern).next = f.offset_from(othern) as i32;
                // field-wise, not `*f = *mp` (a 24-byte copy of a node stored by separate narrow stores)
                (*f).val = (*mp).val;
                (*f).val_tt = (*mp).val_tt;
                (*f).key_tt = (*mp).key_tt;
                (*f).next = (*mp).next;
                (*f).key = (*mp).key;
                if (*mp).next != 0 {
                    (*f).next += mp.offset_from(f) as i32;
                    (*mp).next = 0;
                }
                (*mp).val_tt = LUA_VEMPTY;
            } else {
                // colliding node is in its own main position: new node goes to the free slot
                if (*mp).next != 0 {
                    (*f).next = (mp.offset((*mp).next as isize)).offset_from(f) as i32;
                } else {
                    debug_assert_eq!((*f).next, 0);
                }
                (*mp).next = f.offset_from(mp) as i32;
                mp = f;
            }
        }
        set_nkey(mp, key);
        set_nval(mp, value);
        mp
    }
}

/// Insert a key where there is guaranteed space, key valid, value non-nil.
unsafe fn newcheckedkey(t: *mut Table, key: &Value, value: &Value) {
    // SAFETY: valid table.
    unsafe {
        let i = keyinarray(t, key);
        if i > 0 {
            arr_set(t, i as usize - 1, value);
        } else {
            let done = insertkey(t, key, value);
            debug_assert!(done);
            let _ = done;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// rehash
// ---------------------------------------------------------------------------------------------

struct Counters {
    total: u32,
    na: u32,
    deleted: bool,
    nums: [u32; MAXABITS as usize + 1],
}

#[cfg_attr(rustynail_lua54, allow(dead_code))]
#[inline]
fn array_x_hash(na: u64, nh: u64) -> bool {
    na <= nh * 3
}

/// 5.4 `computesizes`: the largest `2^i` such that more than half of `1..2^i` is in use.
#[cfg(rustynail_lua54)]
fn computesizes(ct: &mut Counters) -> u32 {
    let mut a: u32 = 0;
    let mut na: u32 = 0;
    let mut optimal: u32 = 0;
    let mut i = 0;
    let mut twotoi: u32 = 1;
    while twotoi > 0 && ct.na > twotoi / 2 {
        a += ct.nums[i];
        if a > twotoi / 2 {
            optimal = twotoi;
            na = a;
        }
        i += 1;
        twotoi = twotoi.wrapping_mul(2);
    }
    ct.na = na;
    optimal
}

#[cfg(not(rustynail_lua54))]
fn computesizes(ct: &mut Counters) -> u32 {
    let mut a: u32 = 0;
    let mut na: u32 = 0;
    let mut optimal: u32 = 0;
    let mut i = 0;
    let mut twotoi: u32 = 1;
    while twotoi > 0 && array_x_hash(twotoi as u64, ct.na as u64) {
        let nums = ct.nums[i];
        a += nums;
        if nums > 0 && array_x_hash(twotoi as u64, a as u64) {
            optimal = twotoi;
            na = a;
        }
        i += 1;
        twotoi = twotoi.wrapping_mul(2);
    }
    ct.na = na;
    optimal
}

fn countint(key: i64, ct: &mut Counters) {
    let k = arrayindex(key);
    if k != 0 {
        ct.nums[ceillog2(k) as usize] += 1;
        ct.na += 1;
    }
}

unsafe fn numusearray(t: *const Table, ct: &mut Counters) {
    // SAFETY: T1.
    unsafe {
        let mut ause = 0u32;
        let mut i = 1u32;
        let asize = (*t).asize;
        let mut ttlg: u32 = 1;
        for lg in 0..=MAXABITS {
            let mut lc = 0u32;
            let mut lim = ttlg;
            if lim > asize {
                lim = asize;
                if i > lim {
                    break;
                }
            }
            while i <= lim {
                if !arr_empty(t, i as usize - 1) {
                    lc += 1;
                }
                i += 1;
            }
            ct.nums[lg as usize] += lc;
            ause += lc;
            ttlg = ttlg.wrapping_mul(2);
        }
        ct.total += ause;
        ct.na += ause;
    }
}

unsafe fn numusehash(t: *const Table, ct: &mut Counters) {
    // SAFETY: T2.
    unsafe {
        let mut i = sizenode(t);
        let mut total = 0u32;
        while i > 0 {
            i -= 1;
            let n = gnode(t, i);
            if nval_empty(n) {
                ct.deleted = true;
            } else {
                total += 1;
                if (*n).key_tt == LUA_VNUMINT {
                    countint((*n).key.int(), ct);
                }
            }
        }
        ct.total += total;
    }
}

/// Allocate the block of an array part of `asize > 0` slots (capacity [`arrcap`]); returns the array pointer (the end of the
/// value slots). Hint and tags are not initialised. Only the logical size is accounted.
#[inline(always)]
unsafe fn alloc_array(heap: &mut Heap, asize: u32) -> Result<*mut u8, Status> {
    // SAFETY: the pointer arithmetic stays inside the fresh block (`arrcap(asize) * 8` value bytes come first).
    unsafe {
        if arrcap(asize) != asize {
            // spare capacity (asize 1 or 2: a 4-slot block)
            let blk = heap
                .mem
                .alloc_counted(concretesize(arrcap(asize)), concretesize(asize))?;
            Ok(blk.as_ptr().add(arrcap(asize) as usize * 8))
        } else {
            Ok(heap
                .mem
                .alloc(concretesize(asize))?
                .as_ptr()
                .add(asize as usize * 8))
        }
    }
}

/// Free the block of an array part of `asize > 0` slots whose array pointer is `array`.
#[inline(always)]
unsafe fn free_array_block(heap: &mut Heap, array: *mut u8, asize: u32) {
    // SAFETY: T1: `array` is the end of the value slots of a block from `alloc_array` / `resizearray` for `asize` slots.
    unsafe {
        if arrcap(asize) != asize {
            let oc = arrcap(asize);
            heap.mem.free_counted(
                array.sub(oc as usize * 8),
                concretesize(oc),
                concretesize(asize),
            );
        } else {
            heap.mem
                .free(array.sub(asize as usize * 8), concretesize(asize));
        }
    }
}

/// Free the array part (`asize` slots, possibly spare capacity, see [`arrcap`]); `array` is dangling afterwards.
#[inline]
unsafe fn freearray(heap: &mut Heap, t: *mut Table) {
    // SAFETY: T1: `array` is null or the end of the value slots of a block from `resize_empty` / `resizearray`.
    unsafe {
        let asize = (*t).asize;
        if asize != 0 {
            free_array_block(heap, (*t).array, asize);
        }
    }
}

/// `resizearray`: returns the new `array` pointer (null for size 0).
unsafe fn resizearray(
    heap: &mut Heap,
    t: *mut Table,
    oldasize: u32,
    newasize: u32,
) -> Result<*mut u8, TableError> {
    // SAFETY: T1. The block of `oldasize` slots spans `arrcap(oldasize)` slots, starting at `array - 8 * arrcap`.
    unsafe {
        if oldasize == newasize {
            return Ok((*t).array);
        }
        let (oc, nc) = (arrcap(oldasize) as usize, arrcap(newasize) as usize);
        if newasize == 0 {
            freearray(heap, t);
            return Ok(std::ptr::null_mut());
        }
        if oldasize > 0 && nc == oc {
            // C22-E: the block already has room for the new size (growth 1 -> 2 -> 4, or the matching shrink): only the
            // accounted size changes
            heap.mem
                .recount(concretesize(oldasize), concretesize(newasize))?;
            return Ok((*t).array);
        }
        let newb = concretesize(nc as u32);
        if oldasize > 0 && newasize > oldasize && concretesize(oldasize) > 512 {
            // grow in place when the allocator can (large blocks are remapped, not copied):
            // layout is [values: asize*8][hint: 4][tags: asize], the array pointer being the end of
            // the values (capacity equals size for these big arrays)
            let (o, n) = (oldasize as usize, newasize as usize);
            let oldblk = (*t).array.sub(o * 8);
            let blk = match heap.mem.realloc(oldblk, concretesize(oldasize), newb)? {
                Some(b) => b.as_ptr(),
                None => return Err(TableError::Mem),
            };
            // hint + tags first (they move furthest), then the values up against the tags
            std::ptr::copy(blk.add(o * 8), blk.add(n * 8), 4 + o);
            std::ptr::copy(blk, blk.add((n - o) * 8), o * 8);
            return Ok(blk.add(n * 8));
        }
        let np = alloc_array(heap, newasize)?;
        if oldasize > 0 {
            let op = (*t).array;
            let tomove = oldasize.min(newasize) as usize;
            // values: the `tomove` slots just below the array pointer; hint+tags: `tomove + 4` bytes after it.
            std::ptr::copy_nonoverlapping(
                op.sub(tomove * 8),
                np.sub(tomove * 8),
                tomove * 8 + 4 + tomove,
            );
            free_array_block(heap, op, oldasize);
        }
        Ok(np)
    }
}

unsafe fn exchangehashpart(t1: *mut Table, t2: *mut Table) {
    // SAFETY: both valid tables.
    unsafe {
        let lsizenode = (*t1).lsizenode;
        let node = (*t1).node;
        let bd1 = (*t1).flags & BITDUMMY;
        (*t1).lsizenode = (*t2).lsizenode;
        (*t1).node = (*t2).node;
        (*t1).flags = ((*t1).flags & !BITDUMMY) | ((*t2).flags & BITDUMMY);
        (*t2).lsizenode = lsizenode;
        (*t2).node = node;
        (*t2).flags = ((*t2).flags & !BITDUMMY) | bd1;
    }
}

/// Temporary table header used by `resize` to hold a hash part.
fn blank_table() -> Table {
    Table {
        next: std::ptr::null_mut(),
        tt: LUA_VTABLE,
        marked: 0,
        flags: 0,
        lsizenode: 0,
        asize: 0,
        array: std::ptr::null_mut(),
        node: dummynode(),
        metatable: std::ptr::null_mut(),
        gclist: std::ptr::null_mut(),
    }
}

/// P-J: `luaH_resize` of a table with neither an array nor a hash part (a table just made by `new_table`): nothing to move,
/// no temporary table. The same allocations in the same order as the general path (node vector, then array; the node vector
/// is freed again when the array allocation fails), so the byte accounting and the memory-limit behaviour are identical.
#[inline]
unsafe fn resize_empty(
    heap: &mut Heap,
    t: *mut Table,
    newasize: u32,
    nhsize: u32,
) -> Result<(), TableError> {
    // SAFETY: `t` is a valid table with `asize == 0`, a null array and the dummy node (checked by the caller).
    unsafe {
        setnodevector(heap, t, nhsize)?;
        if newasize == 0 {
            return Ok(());
        }
        let np = match alloc_array(heap, newasize) {
            Ok(b) => b,
            Err(e) => {
                freehash(heap, t);
                (*t).node = dummynode();
                (*t).lsizenode = 0;
                (*t).flags |= BITDUMMY;
                return Err(e.into());
            }
        };
        (*t).array = np;
        (*t).asize = newasize;
        *lenhint(t) = if cfg!(rustynail_lua54) {
            newasize
        } else {
            newasize / 2
        };
        #[cfg(rustynail_lua54)]
        {
            (*t).flags &= !BITRAS;
        }
        fill_empty(t, 0, newasize);
        Ok(())
    }
}

/// `set_int` outside the array part, kept out of line so that the array fast path of `set_int` stays small enough to
/// inline into its callers (`jit_setlist`, the library). A table without a hash part has nothing to look up.
#[inline(never)]
unsafe fn set_int_hash(
    heap: &mut Heap,
    t: *mut Table,
    key: i64,
    value: &Value,
) -> Result<(), TableError> {
    // SAFETY: valid table.
    unsafe {
        if isdummy(t) {
            return set_int_dummy(heap, t, key, value);
        }
        let n = getintfromhash(t, key);
        if !n.is_null() {
            set_nval(n, value);
            Ok(())
        } else {
            newkey(heap, t, &Value::int(key), value)
        }
    }
}

/// 215BX: [`set_int_hash`] of a table without a hash part: the append to a full array part ([`grow_append`], inlined here so that the
/// frame of `set_int_hash` stays what it was for the tables that have a hash part), else `newkey` (a dummy node holds no key).
#[inline(never)]
unsafe fn set_int_dummy(
    heap: &mut Heap,
    t: *mut Table,
    key: i64,
    value: &Value,
) -> Result<(), TableError> {
    // SAFETY: valid table with the dummy node.
    unsafe {
        if let Some(r) = grow_append_int(heap, t, key, value) {
            r?;
            if value.is_collectable() {
                heap.barrier_back(t.cast(), value);
            }
            return Ok(());
        }
        newkey(heap, t, &Value::int(key), value)
    }
}

// C22-C: switch for the differential tests (`tests_table.rs`): with it off every growth goes through the generic
// `resize` / counting path, so the specialised paths can be compared with it. Always on outside tests.
#[cfg(test)]
thread_local! {
    pub(crate) static NO_FAST_GROWTH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[inline(always)]
fn fast_growth() -> bool {
    #[cfg(test)]
    {
        !NO_FAST_GROWTH.with(|c| c.get())
    }
    #[cfg(not(test))]
    {
        true
    }
}

/// C22-C: `luaH_resize(t, asize, nhsize)` for the case that the array part keeps its size: the general `resize` without its
/// temporary table header and the array handling. Same observable result as the general path, which for `newasize ==
/// oldasize` does exactly: allocate the new node vector (before touching `t`: an allocation failure leaves `t` intact),
/// reset the length hint of a non-empty array part, reinsert the live nodes of the old hash part in node order, free the old
/// node vector. `newcheckedkey`'s array test is vacuous for those keys: an integer key in `1..=asize` is never in the hash
/// part (growing the array part moves such keys, every insert of one goes to the array), and the keys of dead nodes are
/// skipped. `nhsize` is at least the number of live nodes (the callers count them), so every reinsertion finds room.
#[cfg(not(rustynail_lua54))]
#[inline]
unsafe fn resize_hash(heap: &mut Heap, t: *mut Table, nhsize: u32) -> Result<(), TableError> {
    // SAFETY: valid table; `setnodevector` writes `node` / `lsizenode` / the dummy flag only after its allocation succeeded;
    // the old node vector is read and freed after, with the (`node`, `lsizenode`) pair saved before.
    unsafe {
        if !fast_growth() {
            return resize(heap, t, (*t).asize, nhsize);
        }
        let oldnode = (*t).node;
        let oldl = (*t).lsizenode;
        let olddummy = isdummy(t);
        let oldinline = co_inline(t);
        setnodevector(heap, t, nhsize)?;
        if (*t).asize > 0 {
            *lenhint(t) = (*t).asize / 2;
        }
        if !olddummy {
            for j in 0..(1usize << oldl) {
                let old = oldnode.add(j);
                if !nval_empty(old) {
                    let done = insertkey(t, &nkey(old), &nval(old));
                    debug_assert!(done);
                    let _ = done;
                }
            }
            release_hash(heap, t, oldnode, oldl, oldinline);
        }
        Ok(())
    }
}

/// `luaH_resize`.
unsafe fn resize(
    heap: &mut Heap,
    t: *mut Table,
    newasize: u32,
    nhsize: u32,
) -> Result<(), TableError> {
    // SAFETY: T1/T2; follows the reference's order of operations so failures leave `t` intact.
    unsafe {
        let oldasize = (*t).asize;
        if newasize as u64 > MAXASIZE {
            return Err(TableError::Overflow);
        }
        if oldasize == 0 && isdummy(t) {
            return resize_empty(heap, t, newasize, nhsize);
        }
        if !cfg!(rustynail_lua54) && nhsize == 0 && isdummy(t) && newasize > oldasize {
            // bf: array growth of a table without a hash part: no temporary hash part, nothing to reinsert
            let newarray = resizearray(heap, t, oldasize, newasize)?;
            (*t).array = newarray;
            (*t).asize = newasize;
            *lenhint(t) = newasize / 2;
            fill_empty(t, oldasize, newasize);
            farr_grant(t, oldasize, newasize);
            return Ok(());
        }
        let oldinline = co_inline(t);
        let mut newt = blank_table();
        let pnewt: *mut Table = &mut newt;
        setnodevector(heap, pnewt, nhsize)?;
        if newasize < oldasize {
            exchangehashpart(t, pnewt);
            for i in newasize..oldasize {
                if !arr_empty(t, i as usize) {
                    let key = Value::int(i as i64 + 1);
                    let aux = arr_get(t, i as usize);
                    insertkey(t, &key, &aux);
                }
            }
            exchangehashpart(t, pnewt);
        }
        let newarray = match resizearray(heap, t, oldasize, newasize) {
            Ok(a) => a,
            Err(e) => {
                freehash(heap, pnewt);
                return Err(e);
            }
        };
        exchangehashpart(t, pnewt);
        (*t).array = newarray;
        (*t).asize = newasize;
        if !newarray.is_null() {
            // (5.4: `alimit = newasize`, the real size)
            *lenhint(t) = if cfg!(rustynail_lua54) {
                newasize
            } else {
                newasize / 2
            };
        }
        #[cfg(rustynail_lua54)]
        {
            (*t).flags &= !BITRAS;
        }
        fill_empty(t, oldasize, newasize);
        if newasize > oldasize {
            farr_grant(t, oldasize, newasize);
        }
        // reinsert elements from the old hash part (now in `newt`)
        let size = sizenode(pnewt);
        for j in 0..size {
            let old = gnode(pnewt, j);
            if !nval_empty(old) {
                let k = nkey(old);
                let v = nval(old);
                newcheckedkey(t, &k, &v);
            }
        }
        if oldinline {
            // (T1: the old part, now in `newt`, is the tail of `t`'s own block)
            release_hash(heap, t, (*pnewt).node, (*pnewt).lsizenode, true);
        } else {
            freehash(heap, pnewt);
        }
        Ok(())
    }
}

/// 5.4 `rehash`: always counts the array part, no extra room for deleted entries.
#[cfg(rustynail_lua54)]
unsafe fn rehash(heap: &mut Heap, t: *mut Table, ek: &Value) -> Result<(), TableError> {
    // SAFETY: valid table.
    unsafe {
        if let Some(i) = ek.as_int() {
            let k = arrayindex(i);
            if k != 0 && k == (*t).asize.wrapping_add(1) && fast_growth() {
                if let Some(r) = rehash_append(heap, t, k) {
                    return r;
                }
            }
        }
        let mut ct = Counters {
            total: 0,
            na: 0,
            deleted: false,
            nums: [0; MAXABITS as usize + 1],
        };
        setlimittosize(t);
        numusearray(t, &mut ct); // count keys in array part
        numusehash(t, &mut ct); // count keys in hash part
        if let Some(i) = ek.as_int() {
            countint(i, &mut ct); // count extra key
        }
        ct.total += 1;
        let asize = computesizes(&mut ct);
        resize(heap, t, asize, ct.total - ct.na)
    }
}

/// bf: `rehash` of a table without a hash part for an integer key in the array range: the same counts as the general
/// path (the dummy node counts as a deleted entry there too), filled by plain stores.
#[cfg(not(rustynail_lua54))]
#[inline(always)]
unsafe fn rehash_dummy_int(heap: &mut Heap, t: *mut Table, k: u32) -> Result<(), TableError> {
    // SAFETY: valid table with the dummy node.
    unsafe {
        let mut ct = Counters {
            total: 1,
            na: 0,
            deleted: true,
            nums: [0; MAXABITS as usize + 1],
        };
        let asize = (*t).asize;
        let mut ause = 0u32;
        let mut i = 1u32;
        let mut ttlg: u32 = 1;
        let mut lg = 0usize;
        while i <= asize {
            let lim = ttlg.min(asize);
            let mut lc = 0u32;
            while i <= lim {
                lc += (!arr_empty(t, i as usize - 1)) as u32;
                i += 1;
            }
            ct.nums[lg] = lc;
            ause += lc;
            ttlg = ttlg.wrapping_mul(2);
            lg += 1;
        }
        ct.nums[ceillog2(k) as usize] += 1;
        ct.total += ause;
        ct.na = ause + 1;
        let nasize = computesizes(&mut ct);
        let mut nsize = ct.total - ct.na;
        nsize += nsize >> 2;
        resize(heap, t, nasize, nsize)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn array_dense_avx2(tags: *const u8, n: usize) -> bool {
    use core::arch::x86_64::*;
    let mask = _mm256_set1_epi8(0x0F);
    let zero = _mm256_setzero_si256();
    let mut i = 0usize;
    // SAFETY: caller guarantees `tags` is valid for reads of `n` bytes and AVX2 is supported.
    unsafe {
        while i + 64 <= n {
            let v0 = _mm256_loadu_si256(tags.add(i).cast());
            let v1 = _mm256_loadu_si256(tags.add(i + 32).cast());
            let eq0 = _mm256_cmpeq_epi8(_mm256_and_si256(v0, mask), zero);
            let eq1 = _mm256_cmpeq_epi8(_mm256_and_si256(v1, mask), zero);
            if _mm256_movemask_epi8(_mm256_or_si256(eq0, eq1)) != 0 {
                return false;
            }
            i += 64;
        }
        while i + 32 <= n {
            let v = _mm256_loadu_si256(tags.add(i).cast());
            let eq = _mm256_cmpeq_epi8(_mm256_and_si256(v, mask), zero);
            if _mm256_movemask_epi8(eq) != 0 {
                return false;
            }
            i += 32;
        }
        while i + 8 <= n {
            let v = tags.add(i).cast::<u64>().read_unaligned() & 0x0F0F_0F0F_0F0F_0F0F;
            if v.wrapping_sub(0x0101_0101_0101_0101) & !v & 0x8080_8080_8080_8080 != 0 {
                return false;
            }
            i += 8;
        }
        while i < n {
            if *tags.add(i) & 0x0F == LUA_TNIL {
                return false;
            }
            i += 1;
        }
    }
    true
}

/// Is every slot of the array part non-nil (`asize` tag bytes at `array + 4`, AVX2 or 8 at a time)?
#[inline]
unsafe fn array_dense(t: *const Table) -> bool {
    // SAFETY: T1: the `asize` tag bytes follow the hint.
    unsafe {
        let n = (*t).asize as usize;
        if n == 0 {
            return true; // (the array pointer is null: no offset)
        }
        let tags = (*t).array.add(4);
        #[cfg(target_arch = "x86_64")]
        if n >= 64 {
            static AVX2: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
            let a = match AVX2.load(std::sync::atomic::Ordering::Relaxed) {
                2 => {
                    let on = u8::from(std::is_x86_feature_detected!("avx2"));
                    AVX2.store(on, std::sync::atomic::Ordering::Relaxed);
                    on
                }
                v => v,
            };
            if a != 0 {
                return array_dense_avx2(tags, n);
            }
        }
        let mut i = 0usize;
        while i + 8 <= n {
            let v = tags.add(i).cast::<u64>().read_unaligned() & 0x0F0F_0F0F_0F0F_0F0F;
            // some byte is zero (a nil tag: `tag & 0x0F == LUA_TNIL`)
            if v.wrapping_sub(0x0101_0101_0101_0101) & !v & 0x8080_8080_8080_8080 != 0 {
                return false;
            }
            i += 8;
        }
        while i < n {
            if *tags.add(i) & 0x0F == LUA_TNIL {
                return false;
            }
            i += 1;
        }
        true
    }
}

/// C22-E2: `rehash` for the append `t[asize + 1] = v` (`k == asize + 1`, `1 <= k <= 2^31`) of a table whose array part is full
/// (no nil slot) and whose hash part holds no integer key. The generic count then is: `k` plus the `asize` array entries all
/// below `k`, no integer in the hash part, so `na = k` and `nums[i]` is the number of those in `(2^(i-1), 2^i]`;
/// `computesizes` walks `twotoi = 1, 2, ...` while `twotoi <= 3 * na` (always true up to `P = 2^ceillog2(k) < 2k <= 3k`) and
/// moves `optimal` to every `twotoi` whose class `nums[i]` is non-zero and with `twotoi <= 3 * a` (`a` = entries `<= twotoi`):
/// it is true at `P` (class of `k`, non-empty; `a = k`) and nothing lies above `P`, so the new array size is `P` and `na`
/// stays `k` (`computesizes` sets it to the `a` at the optimum). The hash part then gets `total - na = live nodes` entries
/// (`total = 1 + asize + live`), plus a quarter when a node with an empty value was seen (the dummy node counts as one). No
/// `Counters`, no `nums`: the same `resize(P, nsize)`. `None`: the preconditions do not hold, use the generic count.
///
/// 5.4: the same `P` (`computesizes` keeps the largest `2^i` with more than half of `1..2^i` in use: `k > P / 2`, and `2P` has
/// `k <= P`), the hash part holds exactly the live nodes (5.4 counts no deleted entry), and `rehash` runs `setlimittosize` first.
#[inline]
unsafe fn rehash_append(heap: &mut Heap, t: *mut Table, k: u32) -> Option<Result<(), TableError>> {
    // SAFETY: valid table.
    unsafe {
        let mut live = 0u32;
        let mut deleted = false;
        let mut i = sizenode(t);
        while i > 0 {
            i -= 1;
            let n = gnode(t, i);
            if nval_empty(n) {
                deleted = true;
            } else {
                // 215BX: an integer key that `countint` ignores (`arrayindex == 0`: zero, negative, beyond 2^31) changes no count
                if (*n).key_tt == LUA_VNUMINT && arrayindex((*n).key.int()) != 0 && !mut_grow(8) {
                    return None;
                }
                live += 1;
            }
        }
        if !array_dense(t) {
            return None;
        }
        let mut nsize = live;
        if deleted && !cfg!(rustynail_lua54) {
            nsize += nsize >> 2;
        }
        let p = 1u32 << ceillog2(k);
        #[cfg(feature = "grow_check")]
        grow_check_decision(t, k as i64, p, nsize);
        #[cfg(rustynail_lua54)]
        setlimittosize(t);
        if !cfg!(rustynail_lua54)
            && live == 1
            && (*t).lsizenode == 0
            && !isdummy(t)
            && p as u64 <= MAXASIZE
        {
            // 215BX: a one-node hash part with a live node: `resize` would rebuild it as the same one node (a part below 8 nodes has no
            // `lastfree` and no layout id, one node has no collision, no dead entry is dropped): only the array part changes
            return Some(grow_array_part(heap, t, (*t).asize, p));
        }
        Some(resize(heap, t, p, nsize))
    }
}

#[cfg(not(rustynail_lua54))]
unsafe fn rehash(heap: &mut Heap, t: *mut Table, ek: &Value) -> Result<(), TableError> {
    // SAFETY: valid table.
    unsafe {
        if let Some(i) = ek.as_int() {
            let k = arrayindex(i);
            if k != 0 {
                if k == (*t).asize.wrapping_add(1) && fast_growth() {
                    if let Some(r) = rehash_append(heap, t, k) {
                        return r;
                    }
                }
                if isdummy(t) {
                    return rehash_dummy_int(heap, t, k);
                }
            }
        }
        if ek.as_int().is_none() {
            // P-TINS4: no integer key in the hash part and none being inserted: `na` stays 0, the array part keeps
            // its size and only the live/deleted count of the nodes matters (no `Counters`, no zeroed `nums`)
            let mut total = 1u32;
            let mut deleted = false;
            let mut any_int = false;
            let mut i = sizenode(t);
            while i > 0 {
                i -= 1;
                let n = gnode(t, i);
                if nval_empty(n) {
                    deleted = true;
                } else {
                    total += 1;
                    any_int |= (*n).key_tt == LUA_VNUMINT;
                }
            }
            if !any_int {
                let mut nsize = total;
                if deleted {
                    nsize += nsize >> 2;
                }
                return resize_hash(heap, t, nsize);
            }
        }
        let mut ct = Counters {
            total: 1,
            na: 0,
            deleted: false,
            nums: [0; MAXABITS as usize + 1],
        };
        if let Some(i) = ek.as_int() {
            countint(i, &mut ct);
        }
        numusehash(t, &mut ct);
        if ct.na == 0 {
            // the array part keeps its size
            let mut nsize = ct.total;
            if ct.deleted {
                nsize += nsize >> 2;
            }
            return resize_hash(heap, t, nsize);
        }
        numusearray(t, &mut ct);
        let asize = computesizes(&mut ct);
        let mut nsize = ct.total - ct.na;
        if ct.deleted {
            nsize += nsize >> 2;
        }
        resize(heap, t, asize, nsize)
    }
}

unsafe fn newkey(
    heap: &mut Heap,
    t: *mut Table,
    key: &Value,
    value: &Value,
) -> Result<(), TableError> {
    if !value.is_nil() {
        // Promote short strings with the known heap seed before probing/inserting (avoids cold out-of-line `fast_hash` recompute).
        if key.tag() == ctb(LUA_VSHRSTR) {
            if let Some(k) = key.as_strref() {
                let p = k.as_ptr();
                // SAFETY: `k` is a live short string owned by this heap.
                if unsafe { (*p).extra_raw() == 0 } {
                    // SAFETY: `p` is a live short string with `extra == 0` linked into this heap's string table.
                    unsafe { LuaString::promote_short_with_seed(p, heap.seed()) };
                }
                // L2: the first two keys of a fresh object table
                // SAFETY: valid table (a cheap shape pre-test before the out-of-line helper).
                if unsafe { (*t).lsizenode == 0 && (*t).asize == 0 } {
                    // SAFETY: caller contract of `newkey` (valid table, `key` absent, `value` not nil).
                    if let Some(r) = unsafe { insert_small(heap, t, k, value) } {
                        return r;
                    }
                }
            }
        }
        // SAFETY: valid table.
        unsafe {
            if isdummy(t) || !insertkey(t, key, value) {
                rehash(heap, t, key)?;
                newcheckedkey(t, key, value);
            }
        }
        heap.barrier_back(t.cast(), key);
        heap.barrier_back(t.cast(), value);
    }
    Ok(())
}

/// Section 215BX: the growth step of `t[asize + 1] = value` for a table without a hash part (the dummy node) whose array part is full.
/// This is `newkey` -> `rehash` -> `rehash_append` -> `resize(P, 0)` -> `newcheckedkey` for exactly the case where
/// [`rehash_append`] applies and the hash part is the dummy node, with the generic chain collapsed (no node scan, no `resize` dispatch,
/// no `newcheckedkey` key lookup). Closed form (see `rehash_append`): the count is `na = k` (the `asize = k - 1` entries and the new
/// key, no integer in the hash part), `computesizes` yields `P = 2^ceillog2(k)`; the dummy node counts as one deleted entry, so
/// `total - na = 0` and `0 + 0 >> 2 = 0`: the new hash size is 0 and the hash part (the dummy) is unchanged. The key then lies in
/// `1..=P`, so `newcheckedkey` stores it in the array part. `None`: preconditions not met (other key, non-dummy hash part, a nil slot
/// in the array part, size beyond the limit): the generic path runs. `Some(Err)`: allocation failed, the table is intact.
///
/// 5.4: `luaH_newkey` finds no free position in the dummy node and calls `rehash`: `setlimittosize`, the same count and the same
/// `P` (see [`rehash_append`]), hash size 0, `luaH_resize` sets `alimit = P` (the real size), then the key is stored in the array.
#[inline(always)]
unsafe fn grow_append_int(
    heap: &mut Heap,
    t: *mut Table,
    i: i64,
    value: &Value,
) -> Option<Result<(), TableError>> {
    // SAFETY: valid table with the dummy node (checked by the caller); T1.
    unsafe {
        if !cfg!(feature = "grow_fast") || !fast_growth() {
            return None;
        }
        // (a nil value inserts nothing: `newkey` does not rehash for it)
        if value.is_nil() && !mut_grow(16) {
            return None;
        }
        let k = arrayindex(i);
        let asize = (*t).asize;
        if k == 0 || (k != asize.wrapping_add(1) && !mut_grow(1)) {
            return None;
        }
        // Wave 35: fast-path empty-table first append (`asize == 0 && k == 1`) to skip
        // `ceillog2` and `array_dense` while keeping exact Lua 5.5 growth size (`p = 1`).
        let p = if asize == 0 && k == 1 {
            1u32
        } else {
            let p = 1u32 << ceillog2(k);
            if p as u64 > MAXASIZE || (!mut_grow(2) && !array_dense(t)) {
                return None;
            }
            p
        };
        let p = if mut_grow(4) { p + 1 } else { p };
        #[cfg(feature = "grow_check")]
        grow_check_decision(t, i, p, 0);
        let fill_from = if k == asize.wrapping_add(1) { k } else { asize };
        // (5.4: `rehash` has already set the limit to the size when the allocation fails)
        #[cfg(rustynail_lua54)]
        setlimittosize(t);
        let newarray = match resizearray(heap, t, asize, p) {
            Ok(a) => a,
            Err(e) => return Some(Err(e)),
        };
        (*t).array = newarray;
        (*t).asize = p;
        *lenhint(t) = grown_hint(p);
        fill_empty(t, fill_from, p);
        arr_set(t, k as usize - 1, value);
        if fill_from == asize || value.tag() == LUA_VNUMFLT {
            farr_grant(t, asize, p);
        }
        #[cfg(feature = "grow_check")]
        grow_check_after(t, k, p);
        Some(Ok(()))
    }
}

#[inline(always)]
unsafe fn grow_append(
    heap: &mut Heap,
    t: *mut Table,
    key: &Value,
    value: &Value,
) -> Option<Result<(), TableError>> {
    // SAFETY: as `grow_append_int`.
    unsafe { grow_append_int(heap, t, key.as_int()?, value) }
}

/// [`grow_append`] out of line, for [`newkey`] (which stays as small as it was for the other key types).
#[inline(never)]
unsafe fn grow_append_nk(
    heap: &mut Heap,
    t: *mut Table,
    key: &Value,
    value: &Value,
) -> Option<Result<(), TableError>> {
    // SAFETY: as `grow_append`.
    unsafe { grow_append(heap, t, key, value) }
}
/// The length hint of an array part that `luaH_resize` just grew to `p` slots (5.4: `alimit`, the real size).
#[inline(always)]
const fn grown_hint(p: u32) -> u32 {
    if cfg!(rustynail_lua54) {
        p
    } else {
        p / 2
    }
}

/// Section 215BX: the array part of `t` (`asize` slots, the hash part untouched) grows to `p > asize` slots with empty new slots: the
/// array half of `luaH_resize` (the `bf` path of [`resize`]); the allocation order and the failure behaviour (`t` intact) are those of
/// `resizearray`.
#[cfg_attr(rustynail_lua54, allow(dead_code))]
#[inline(always)]
unsafe fn grow_array_part(
    heap: &mut Heap,
    t: *mut Table,
    asize: u32,
    p: u32,
) -> Result<(), TableError> {
    // SAFETY: T1; `p > asize`, `p <= MAXASIZE` (checked by the callers).
    unsafe {
        let newarray = resizearray(heap, t, asize, p)?;
        (*t).array = newarray;
        (*t).asize = p;
        *lenhint(t) = grown_hint(p);
        fill_empty(t, asize, p);
        farr_grant(t, asize, p);
        Ok(())
    }
}

/// `grow_check`: the reference decision (`rehash` of the generic path) of the state before the step is `(P, 0)`.
#[cfg(feature = "grow_check")]
#[inline(never)]
unsafe fn grow_check_decision(t: *const Table, key: i64, p: u32, hsize: u32) {
    // SAFETY: T1/T2.
    unsafe {
        let mut ct = Counters {
            total: 1,
            na: 0,
            deleted: false,
            nums: [0; MAXABITS as usize + 1],
        };
        countint(key, &mut ct);
        numusehash(t, &mut ct);
        numusearray(t, &mut ct);
        let asize = computesizes(&mut ct);
        let mut nsize = ct.total - ct.na;
        if ct.deleted && !cfg!(rustynail_lua54) {
            nsize += nsize >> 2;
        }
        assert_eq!(
            (asize, nsize),
            (p, hsize),
            "grow_append: reference decision differs"
        );
    }
}

/// `grow_check`: the layout after the step.
#[cfg(feature = "grow_check")]
unsafe fn grow_check_after(t: *const Table, k: u32, p: u32) {
    // SAFETY: T1.
    unsafe {
        assert!(isdummy(t) && (*t).asize == p && *lenhint(t) == grown_hint(p));
        #[cfg(rustynail_lua54)]
        assert!((*t).flags & BITRAS == 0);
        for j in 0..p as usize {
            assert_eq!(arr_empty(t, j), j >= k as usize, "grow_append: layout");
        }
    }
}

/// Test-only mutants of [`grow_append`] / [`rehash_append`] (feature `jit_trace_mut`, a bit mask): `1` `growfast_key_any` (skips the key
/// test `k == asize + 1`: any miss is treated as an append), `2` `growfast_dense_skip` (skips the array-full check), `4`
/// `growfast_size_plus1` (grows to `P + 1` instead of `P`), `8` `growfast_hashint_any` (lets a countable integer key of the hash part
/// through in `rehash_append`), `16` `growfast_nil_skip` (drops the nil-value test: a nil store to `asize + 1` grows the array part).
#[cfg(feature = "jit_trace_mut")]
static MUT_GROW: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Select the [`grow_append`] mutants (feature `jit_trace_mut`); see [`MUT_GROW`] for the bits.
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_grow(mask: u8) {
    MUT_GROW.store(mask, std::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
#[allow(dead_code)]
fn mut_grow(bit: u8) -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_GROW.load(std::sync::atomic::Ordering::Relaxed) & bit != 0;
    #[cfg(not(feature = "jit_trace_mut"))]
    {
        let _ = bit;
        false
    }
}

/// L2: the two growth steps of a fresh object table (`setmetatable({}, C)` followed by `self.x = ..`, `self.y = ..`) without the
/// general `newkey` -> `rehash` -> `resize_hash` -> `newcheckedkey` chain: a table without an array part whose hash part is the
/// dummy node (the first key: one node) or one node holding a live non-integer key other than `key` (the second key: two nodes).
/// The result is exactly the general path's: the same node vector size (`rehash` counts the dummy as one deleted entry: `1 + 1 >> 2
/// = 1`; two live entries: 2), the old key reinserted first, the new key inserted after it by the same `insertkey`, the old vector
/// freed, the same accounting, then the two write barriers. `None`: not one of these shapes (the caller takes the general path);
/// `Some(Err)`: the allocation failed (the table is intact, as `luaH_resize` guarantees).
///
/// # Safety
/// `t` is a live table of `heap`; `key` a live interned short string absent from `t` (or present in node 0: then `None`); `value`
/// is not nil.
#[inline(never)]
unsafe fn insert_small(
    heap: &mut Heap,
    t: *mut Table,
    key: StrRef,
    value: &Value,
) -> Option<Result<(), TableError>> {
    // SAFETY: caller contract; `setnodevector` writes `node` / `lsizenode` only after its allocation succeeded; the old one-node
    // vector is read before and freed after.
    unsafe {
        if !fast_growth() || (*t).asize != 0 || insert_small_off() {
            return None;
        }
        let kv = Value::string(key);
        if isdummy(t) {
            if let Err(e) = setnodevector(heap, t, 1) {
                return Some(Err(e));
            }
            // (through `insertkey`: its `mainposition` computes the string's hash on first use, I-H: a key whose hash was never computed
            // is a miss for every lookup)
            let done = insertkey(t, &kv, value);
            debug_assert!(done);
        } else if (*t).lsizenode == 0 {
            let n0 = gnode(t, 0);
            // a deleted entry (empty value) is reused in place by `insertkey`, an integer key sends `rehash` to the counting path, the
            // key itself is no insertion
            if nval_empty(n0)
                || (*n0).key_tt == LUA_VNUMINT
                || ((*n0).key_tt == ctb(LUA_VSHRSTR) && (*n0).key.addr() == key.as_ptr() as usize)
            {
                return None;
            }
            let (k1, v1) = (nkey(n0), nval(n0));
            let oldnode = (*t).node;
            let oldinline = co_inline(t);
            if let Err(e) = setnodevector(heap, t, 2) {
                return Some(Err(e));
            }
            // `resize_hash` reinserts the old entry, then `newcheckedkey` inserts the new one (the order decides who gets the free node on a collision)
            let (a, b) = if mut_smallins(1) {
                ((&kv, value), (&k1, &v1))
            } else {
                ((&k1, &v1), (&kv, value))
            };
            let done = insertkey(t, a.0, a.1);
            debug_assert!(done);
            release_hash(heap, t, oldnode, 0, oldinline);
            let done = insertkey(t, b.0, b.1);
            debug_assert!(done);
            let _ = done;
        } else {
            return None;
        }
        heap.barrier_back(t.cast(), &kv);
        heap.barrier_back(t.cast(), value);
        Some(Ok(()))
    }
}

/// Test-only mutants of [`insert_small`] (L2, feature `jit_trace_mut`): a bit mask, `1` `smallins_order_swap` (the second step inserts the
/// new key before the old one). (An integer key let through in the one-node part is caught by the unit test `smallins_matches_generic`
/// only: no Lua program puts the key 1 into a one-node hash part of a table without an array part, and for every other integer key the
/// general path sizes the same two-node part, so it is not a registry mutant.)
#[cfg(feature = "jit_trace_mut")]
static MUT_SMALLINS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Select the [`insert_small`] mutants (feature `jit_trace_mut`); see [`MUT_SMALLINS`] for the bits.
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_smallins(mask: u8) {
    MUT_SMALLINS.store(mask, std::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
fn mut_smallins(bit: u8) -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_SMALLINS.load(std::sync::atomic::Ordering::Relaxed) & bit != 0;
    #[cfg(not(feature = "jit_trace_mut"))]
    {
        let _ = bit;
        false
    }
}

/// Test-only mutants of [`TableRef::newref_presize`] (P1, feature `jit_trace_mut`): a bit mask, `1` `presize_no_free` (the intermediate
/// vector of the last replayed growth step is not freed: the accounted bytes drift from the interpreter's).
#[cfg(feature = "jit_trace_mut")]
static MUT_PRESIZE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Select the [`TableRef::newref_presize`] mutants (feature `jit_trace_mut`); see [`MUT_PRESIZE`] for the bits.
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_presize(mask: u8) {
    MUT_PRESIZE.store(mask, std::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
fn mut_presize(bit: u8) -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_PRESIZE.load(std::sync::atomic::Ordering::Relaxed) & bit != 0;
    #[cfg(not(feature = "jit_trace_mut"))]
    {
        let _ = bit;
        false
    }
}

/// P1 (docs/JIT_TRACE.md section 32): the layout of a hash part of `2^ceillog2(n)` nodes into which the `n` short-string keys `keys`
/// (live interned strings, distinct) are inserted in order, starting from an empty part: what [`TableRef::newref_presize`] leaves
/// after the first key and what the trace's inline `NEWREF`s (A1 plans) do for the others. Simulated with the table's own
/// `insertkey` on a scratch node vector outside the heap (nothing is allocated through the heap, nothing is accounted). `flags`
/// is the table's header byte after the first insertion (the interpreter's, read by the recorder). Returns `(lsize, plans of
/// keys[1..], final image)`, or `None` when `n` is not 2..=8 or an insertion is not one of the A1 shapes. The caller compares
/// the image with the one the interpreter's own growth produced (the recorder reads it from the VM): only an equal image makes
/// the presized group exact (for three or more keys the reinsertion order of a growth step can place colliding keys
/// differently).
pub fn presize_sim(keys: &[StrRef], flags: u8) -> Option<(u8, Vec<InsertPlan>, HashImage)> {
    let n = keys.len();
    if !(2..=8).contains(&n) {
        return None;
    }
    let lsize = ceillog2(n as u32) as u8;
    let nn = 1usize << lsize;
    let pre = prefix_bytes(lsize);
    let mut buf = vec![0u64; pre / 8 + nn * (std::mem::size_of::<Node>() / 8)];
    // SAFETY: `buf` holds the prefix words and `nn` nodes (8-aligned, `Node` is three words); the scratch table points at it for
    // the lifetime of this function only and is never seen by the heap (no GC header is linked, nothing is freed through it).
    unsafe {
        let node = buf.as_mut_ptr().cast::<u8>().add(pre).cast::<Node>();
        if sized_haslastfree(lsize) {
            *node.cast::<u8>().sub(LASTFREE_BYTES).cast::<*mut Node>() = node.add(nn);
        }
        if sized_hasid(lsize) {
            *node
                .cast::<u8>()
                .sub(LASTFREE_BYTES + LAYOUT_BYTES)
                .cast::<u64>() = born_layout_id();
        }
        for i in 0..nn {
            node.add(i).write(Node {
                val: Payload::ZERO,
                val_tt: LUA_VEMPTY,
                key_tt: LUA_TNIL,
                next: 0,
                key: Payload::ZERO,
            });
        }
        let mut st = blank_table();
        st.node = node;
        st.lsizenode = lsize;
        st.flags = flags & !BITDUMMY & !MASKFLAGS;
        let t: *mut Table = &mut st;
        let tr = TableRef::from_raw(t);
        if !insertkey(t, &Value::string(keys[0]), &Value::TRUE) {
            return None;
        }
        let mut plans = Vec::with_capacity(n - 1);
        for &k in &keys[1..] {
            let plan = tr.plan_shortstr_insert(k)?;
            let mut img = tr.hash_image();
            plan.apply(&mut img, k.as_ptr() as usize as u64);
            if !insertkey(t, &Value::string(k), &Value::TRUE) || tr.hash_image() != img {
                return None;
            }
            plans.push(plan);
        }
        Some((lsize, plans, tr.hash_image()))
    }
}

// Test-only switch (unit tests of this module): the general path for every insertion, to compare layouts with [`insert_small`].
#[cfg(test)]
thread_local! {
    pub(crate) static NO_INSERT_SMALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[inline(always)]
fn insert_small_off() -> bool {
    #[cfg(test)]
    {
        NO_INSERT_SMALL.with(|c| c.get())
    }
    #[cfg(not(test))]
    {
        false
    }
}

// ---------------------------------------------------------------------------------------------
// public API
// ---------------------------------------------------------------------------------------------

/// 182AQ: per `lsizenode` 0..=4 (the hash parts a pool block can hold): the bytes in front of the first node, the pool class of the
/// separate node vector, its accounted bytes, and the class of the co-allocated block ([`Heap::free_table_pool`]).
const POOL_HASH: [(usize, usize, usize, usize); 5] = {
    let mut a = [(0, 0, 0, 0); 5];
    let mut i = 0;
    while i < 5 {
        a[i] = (
            prefix_bytes(i as u8),
            sizehash_alloc(i as u8).div_ceil(16),
            sizehash_bytes(i as u8),
            co_block_bytes(i as u8) / 16,
        );
        i += 1;
    }
    a
};

impl Heap {
    /// `luaH_new`.
    pub fn new_table(&mut self) -> Result<TableRef, Status> {
        let raw = self.mem.alloc(std::mem::size_of::<Table>())?;
        let p = raw.as_ptr().cast::<Table>();
        // SAFETY: fresh block big enough for a `Table`, 16-aligned; fully initialised before linking.
        unsafe {
            p.write(Table {
                next: self.allgc,
                tt: LUA_VTABLE,
                marked: self.current_white,
                // (section 116.4: no table is born a float array, `farr_grant`)
                flags: MASKFLAGS | BITDUMMY,
                lsizenode: 0,
                asize: 0,
                array: std::ptr::null_mut(),
                node: dummynode(),
                metatable: std::ptr::null_mut(),
                gclist: std::ptr::null_mut(),
            });
            self.allgc = p.cast();
            Ok(TableRef::from_raw(p))
        }
    }

    /// 172AG-B: `luaH_new` + `luaH_resize(t, c, 0)` (a constructor with an array size and no hash size, `{l, r}`) without the
    /// `setnodevector` / `resize` layers: the header block, then the array block (`alloc_array`: the same two allocations in the same
    /// order, the same accounted bytes, the same initial length hint and empty slots as `resize_empty`). `None` (nothing done): the
    /// knob is off, `c` is 0 or beyond the array limit, or the two blocks do not fit the memory limit: the caller takes the long path,
    /// whose failure behaviour (emergency collection, the empty table left behind as garbage) is the reference's.
    #[inline]
    pub fn new_table_arr(&mut self, c: u32) -> Option<TableRef> {
        let level = tabarr_level();
        if c == 0 || c as u64 > MAXASIZE || level == 0 {
            return None;
        }
        let counted = std::mem::size_of::<Table>() + concretesize(c);
        if !self.mem.would_fit(counted) {
            return None;
        }
        if level >= 2 {
            // 182AQ: both blocks popped off the pool's free lists (an empty list or another allocator: the general path below)
            let cap = arrcap(c) as usize;
            let (hdr, blk) = self.mem.pool_pop2(
                std::mem::size_of::<Table>(),
                concretesize(cap as u32),
                counted,
            );
            if !hdr.is_null() {
                let p = hdr.cast::<Table>();
                // SAFETY: two fresh pool blocks (`size_of::<Table>()` and `concretesize(cap)` bytes, 16-aligned); the array pointer is the
                // end of the `cap` value slots as `alloc_array` makes it; everything is initialised before the table is linked.
                unsafe {
                    let np = blk.add(cap * 8);
                    p.write(Table {
                        next: self.allgc,
                        tt: LUA_VTABLE,
                        marked: self.current_white,
                        flags: MASKFLAGS | BITDUMMY,
                        lsizenode: 0,
                        asize: c,
                        array: np,
                        node: dummynode(),
                        metatable: std::ptr::null_mut(),
                        gclist: std::ptr::null_mut(),
                    });
                    *lenhint(p) = if cfg!(rustynail_lua54) { c } else { c / 2 };
                    #[cfg(rustynail_lua54)]
                    {
                        (*p).flags &= !BITRAS;
                    }
                    fill_empty(p, 0, c);
                    self.allgc = p.cast();
                    return Some(TableRef::from_raw(p));
                }
            }
        }
        let raw = self.mem.alloc(std::mem::size_of::<Table>()).ok()?;
        let p = raw.as_ptr().cast::<Table>();
        // SAFETY: fresh block big enough for a `Table`, 16-aligned; the array block comes from `alloc_array` for `c` slots;
        // everything is initialised before the table is linked.
        unsafe {
            let np = match alloc_array(self, c) {
                Ok(b) => b,
                Err(_) => {
                    // (only a failing system allocator gets here: give the header back, the long path fails the same way)
                    self.mem.free(raw.as_ptr(), std::mem::size_of::<Table>());
                    return None;
                }
            };
            p.write(Table {
                next: self.allgc,
                tt: LUA_VTABLE,
                marked: self.current_white,
                flags: MASKFLAGS | BITDUMMY,
                lsizenode: 0,
                asize: c,
                array: np,
                node: dummynode(),
                metatable: std::ptr::null_mut(),
                gclist: std::ptr::null_mut(),
            });
            *lenhint(p) = if cfg!(rustynail_lua54) { c } else { c / 2 };
            #[cfg(rustynail_lua54)]
            {
                (*p).flags &= !BITRAS;
            }
            fill_empty(p, 0, c);
            self.allgc = p.cast();
            Some(TableRef::from_raw(p))
        }
    }

    /// T1 (docs/JIT_TRACE.md section 111A-T): `luaH_new` + `luaH_resize(t, 0, nhsize)` as ONE pool block (header, padding, the
    /// prefix of the hash part, the nodes) for a small hash part. The table is indistinguishable from the two-step one (same node
    /// count, same empty nodes, same accounted bytes: `size_of::<Table>() + sizehash_bytes`); its node vector moves out at the first
    /// rehash like any other (`release_hash`). `None` (nothing done): the knob is off, the size is outside the knob's range, the
    /// allocator is not the pool, or the block does not fit the memory limit: the caller takes the two-step path, whose failure
    /// behaviour (which allocation fails, emergency collections, what stays behind) is the reference's.
    #[inline]
    pub fn new_table_co(&mut self, nhsize: u32) -> Option<TableRef> {
        if nhsize == 0 || nhsize > 16 {
            return None;
        }
        let knob = coalloc();
        let lsize = ceillog2(nhsize);
        if lsize >= u32::from(knob) || !self.mem.is_pool() {
            return None;
        }
        let ls = lsize as u8;
        let n = 1usize << ls;
        let counted = std::mem::size_of::<Table>() + sizehash_bytes(ls);
        let raw = self.mem.alloc_counted(co_block_bytes(ls), counted).ok()?;
        let p = raw.as_ptr().cast::<Table>();
        // SAFETY: a fresh 16-aligned block of `co_block_bytes(ls)` bytes: the header, 8 bytes of padding, the prefix and `n` nodes fit;
        // everything is initialised before the table is linked.
        unsafe {
            let node = raw
                .as_ptr()
                .add(CO_HASH_OFF + prefix_bytes(ls))
                .cast::<Node>();
            if sized_haslastfree(ls) {
                *node.cast::<u8>().sub(LASTFREE_BYTES).cast::<*mut Node>() =
                    node.add(n - usize::from(mut_coalloc(4)));
            }
            if sized_hasid(ls) {
                *node
                    .cast::<u8>()
                    .sub(LASTFREE_BYTES + LAYOUT_BYTES)
                    .cast::<u64>() = born_layout_id();
            }
            // (an empty node as three words: value payload 0; `val_tt` = empty, `key_tt` = nil, `next` = 0; key payload 0)
            const W1: u64 = NODE_EMPTY_W1;
            let w = node.cast::<u64>();
            for i in 0..n {
                w.add(3 * i).write(0);
                w.add(3 * i + 1).write(W1);
                w.add(3 * i + 2).write(0);
            }
            p.write(Table {
                next: self.allgc,
                tt: LUA_VTABLE,
                marked: self.current_white,
                flags: MASKFLAGS,
                lsizenode: ls,
                asize: 0,
                array: std::ptr::null_mut(),
                node,
                metatable: std::ptr::null_mut(),
                gclist: std::ptr::null_mut(),
            });
            self.allgc = p.cast();
            Some(TableRef::from_raw(p))
        }
    }

    /// T6 (docs/JIT_TRACE.md section 111A-T): a co-allocated table built from a [`TableTemplate`]: the table `NEWTABLE` + one
    /// `t[k_i] = v_i` per key of the template would leave (the same node vector, chain links and `lastfree`, metamethod-absence flags
    /// cleared by the insertions, the same accounted bytes), with one allocation, one copy of the node image and one value store per
    /// key instead of the hash insertions. No write barrier: the table is new (white) and the caller keeps the collector stopped
    /// until it is rooted. `None` (nothing done): `vals` has another length or a nil in it, co-allocation is off for the size
    /// ([`Heap::new_table_co`]), or the block does not fit the memory limit: the caller builds the table the long way.
    ///
    /// # Safety
    /// The keys the template was made of are live interned short strings of this heap; collectable `vals` are live objects of it.
    #[inline]
    pub unsafe fn new_table_tpl(
        &mut self,
        tpl: &TableTemplate,
        vals: &[Value],
    ) -> Option<TableRef> {
        if vals.len() != tpl.idx.len() || vals.iter().any(|v| v.is_nil()) {
            return None;
        }
        let ls = tpl.lsize;
        if u32::from(ls) >= u32::from(coalloc()) || !self.mem.is_pool() {
            return None;
        }
        let n = 1usize << ls;
        let counted = std::mem::size_of::<Table>() + sizehash_bytes(ls);
        let raw = self.mem.alloc_counted(co_block_bytes(ls), counted).ok()?;
        let p = raw.as_ptr().cast::<Table>();
        // SAFETY: a fresh 16-aligned block of `co_block_bytes(ls)` bytes (header, padding, prefix, `n` nodes); the image has `3 * n`
        // words; every `idx` is below `n` (built by `table_template`); everything is initialised before the table is linked.
        unsafe {
            let node = raw
                .as_ptr()
                .add(CO_HASH_OFF + prefix_bytes(ls))
                .cast::<Node>();
            if sized_haslastfree(ls) {
                *node.cast::<u8>().sub(LASTFREE_BYTES).cast::<*mut Node>() =
                    node.add(usize::from(tpl.lastfree));
            }
            if sized_hasid(ls) {
                *node
                    .cast::<u8>()
                    .sub(LASTFREE_BYTES + LAYOUT_BYTES)
                    .cast::<u64>() = born_layout_id();
            }
            std::ptr::copy_nonoverlapping(tpl.image.as_ptr(), node.cast::<u64>(), 3 * n);
            for (k, v) in vals.iter().enumerate() {
                // (MUTANT `mattpl_val_order`: the values go to the keys in reverse)
                let k = if mut_coalloc(8) {
                    vals.len() - 1 - k
                } else {
                    k
                };
                set_nval(node.add(usize::from(*tpl.idx.get_unchecked(k))), v);
            }
            p.write(Table {
                next: self.allgc,
                tt: LUA_VTABLE,
                marked: self.current_white,
                // (an insertion clears the metamethod-absence cache: a key may be a metamethod name)
                flags: if vals.is_empty() { MASKFLAGS } else { 0 },
                lsizenode: ls,
                asize: 0,
                array: std::ptr::null_mut(),
                node,
                metatable: std::ptr::null_mut(),
                gclist: std::ptr::null_mut(),
            });
            self.allgc = p.cast();
            Some(TableRef::from_raw(p))
        }
    }

    /// 172AG-A: [`Heap::free_table`] without the accounting update: the blocks go back to the allocator and the bytes the free
    /// would have taken off `mem.total` are returned; the sweep batches them over a run of dead tables ([`Mem::sub_total`]).
    ///
    /// # Safety
    /// As [`Heap::free_table`]; the caller subtracts the returned bytes from the accounted total before anything observes it.
    #[inline(always)]
    pub(crate) unsafe fn free_table_deferred(&mut self, t: *mut Table) -> usize {
        // SAFETY: as `free_table`.
        unsafe {
            if !isdummy(t) && co_inline(t) {
                let ls = (*t).lsizenode;
                let asize = (*t).asize;
                let mut counted = 0;
                if asize != 0 {
                    let oc = arrcap(asize);
                    self.mem
                        .free_block_raw((*t).array.sub(oc as usize * 8), concretesize(oc));
                    counted += concretesize(asize);
                }
                self.mem.free_block_raw(t.cast(), co_block_bytes(ls));
                // (MUTANT `coalloc_free_hdr`: only the header's size is given back)
                return counted
                    + if mut_coalloc(1) {
                        std::mem::size_of::<Table>()
                    } else {
                        std::mem::size_of::<Table>() + sizehash_bytes(ls)
                    };
            }
            let mut counted = std::mem::size_of::<Table>();
            let mut hash = (std::ptr::null_mut(), 0);
            let mut arr = (std::ptr::null_mut(), 0);
            if !isdummy(t) {
                let ls = (*t).lsizenode;
                hash = (
                    (*t).node.cast::<u8>().sub(prefix_bytes(ls)),
                    sizehash_alloc(ls),
                );
                counted += sizehash_bytes(ls);
            }
            let asize = (*t).asize;
            if asize != 0 {
                let oc = arrcap(asize);
                arr = ((*t).array.sub(oc as usize * 8), concretesize(oc));
                counted += concretesize(asize);
            }
            self.mem
                .free_table_blocks_raw(t.cast(), std::mem::size_of::<Table>(), hash, arr);
            counted
        }
    }

    /// 182AQ (`RUSTYNAIL_GC_SWEEPBATCH=2`): [`Heap::free_table_deferred`] for the pool allocator: the blocks of the common shapes (header
    /// alone, header with an array part, co-allocated hash part, a separate node vector, with or without an array part) are pushed on the
    /// pool's free lists directly (same blocks, same order, same returned bytes). `None` (nothing done): a block beyond the pool's size
    /// range; the caller takes the general function.
    ///
    /// # Safety
    /// As [`Heap::free_table_deferred`].
    #[inline(always)]
    pub(crate) unsafe fn free_table_pool(
        t: *mut Table,
        pool: &mut crate::alloc::PoolAllocator,
    ) -> Option<usize> {
        use crate::alloc::PoolAllocator as P;
        // SAFETY: as `free_table_deferred`.
        unsafe {
            let asize = (*t).asize;
            let (mut ablk, mut acls, mut counted) = (
                std::ptr::null_mut::<u8>(),
                0usize,
                std::mem::size_of::<Table>(),
            );
            if asize != 0 {
                let oc = arrcap(asize);
                let bytes = concretesize(oc);
                if bytes > crate::alloc::POOL_MAX {
                    return None;
                }
                ablk = (*t).array.sub(oc as usize * 8);
                acls = P::class(bytes);
                counted += concretesize(asize);
            }
            if isdummy(t) {
                pool.free_small(t.cast(), P::class(std::mem::size_of::<Table>()));
                if asize != 0 {
                    pool.free_small(ablk, acls);
                }
                return Some(counted);
            }
            let ls = (*t).lsizenode;
            if ls > 4 {
                return None;
            }
            let (prefix, hcls, hcounted, cocls) = *POOL_HASH.get_unchecked(ls as usize);
            if co_inline(t) {
                if asize != 0 {
                    pool.free_small(ablk, acls);
                }
                pool.free_small(t.cast(), cocls);
                // (MUTANT `coalloc_free_hdr`: only the header's size is given back)
                return Some(if mut_coalloc(1) {
                    counted
                } else {
                    counted + hcounted
                });
            }
            // a separate node vector (the order of `free_table_blocks`: header, hash, array)
            pool.free_small(t.cast(), P::class(std::mem::size_of::<Table>()));
            pool.free_small((*t).node.cast::<u8>().sub(prefix), hcls);
            if asize != 0 {
                pool.free_small(ablk, acls);
            }
            Some(counted + hcounted)
        }
    }

    /// `luaH_free` (the object must already be unlinked from every list).
    ///
    /// # Safety
    /// `t` must be a live table of this heap; it is dead afterwards.
    #[inline(always)]
    pub(crate) unsafe fn free_table(&mut self, t: *mut Table) {
        // SAFETY: T1/T2; object allocated with `size_of::<Table>()`.
        // H4: one allocator call and one accounting update for the header, hash and array blocks (the sweep frees ~30 M
        // dead tables in `binary_trees`)
        unsafe {
            if !isdummy(t) && co_inline(t) {
                // T1: header and nodes are one block
                let ls = (*t).lsizenode;
                let asize = (*t).asize;
                if asize != 0 {
                    let oc = arrcap(asize);
                    self.mem.free_counted(
                        (*t).array.sub(oc as usize * 8),
                        concretesize(oc),
                        concretesize(asize),
                    );
                }
                // (MUTANT `coalloc_free_hdr`: only the header's size class gets the block back, the node bytes stay accounted)
                if mut_coalloc(1) {
                    self.mem.free_counted(
                        t.cast(),
                        co_block_bytes(ls),
                        std::mem::size_of::<Table>(),
                    );
                    return;
                }
                self.mem.free_counted(
                    t.cast(),
                    co_block_bytes(ls),
                    std::mem::size_of::<Table>() + sizehash_bytes(ls),
                );
                return;
            }
            let mut counted = std::mem::size_of::<Table>();
            let mut hash = (std::ptr::null_mut(), 0);
            let mut arr = (std::ptr::null_mut(), 0);
            if !isdummy(t) {
                let ls = (*t).lsizenode;
                hash = (
                    (*t).node.cast::<u8>().sub(prefix_bytes(ls)),
                    sizehash_alloc(ls),
                );
                counted += sizehash_bytes(ls);
            }
            let asize = (*t).asize;
            if asize != 0 {
                let oc = arrcap(asize);
                arr = ((*t).array.sub(oc as usize * 8), concretesize(oc));
                counted += concretesize(asize);
            }
            self.mem
                .free_table_blocks(t.cast(), std::mem::size_of::<Table>(), hash, arr, counted);
        }
    }
}

impl Table {
    /// `luaH_size`: bytes used by the table (object + array + hash).
    pub fn byte_size(&self) -> usize {
        let mut sz = std::mem::size_of::<Table>() + concretesize(self.asize);
        if self.flags & BITDUMMY == 0 {
            sz += sizehash_bytes(self.lsizenode);
        }
        sz
    }
}

impl TableRef {
    // ---- inspection ---------------------------------------------------------------------------

    /// Test only: the length hint of the array part (5.4: `alimit`, with `BITRAS` in bit 32), 0 without an array part.
    #[cfg(test)]
    pub(crate) fn limit_image(self) -> u64 {
        // SAFETY: handle invariant; T1 (the hint slot exists when `asize > 0`).
        unsafe {
            let t = self.as_ptr();
            if (*t).asize == 0 {
                return 0;
            }
            #[cfg(rustynail_lua54)]
            let ras = u64::from((*t).flags & BITRAS != 0) << 32;
            #[cfg(not(rustynail_lua54))]
            let ras = 0;
            u64::from(*lenhint(t)) | ras
        }
    }

    /// Size of the array part.
    pub fn array_size(self) -> u32 {
        // SAFETY: handle invariant.
        unsafe { (*self.as_ptr()).asize }
    }
    /// Number of hash nodes allocated (0 for the dummy node).
    pub fn hash_size(self) -> usize {
        // SAFETY: handle invariant.
        unsafe {
            if isdummy(self.as_ptr()) {
                0
            } else {
                sizenode(self.as_ptr())
            }
        }
    }
    pub fn metatable(self) -> Option<TableRef> {
        // SAFETY: handle invariant; metatable null or live.
        unsafe {
            let m = (*self.as_ptr()).metatable;
            if m.is_null() {
                None
            } else {
                Some(TableRef::from_raw(m))
            }
        }
    }
    /// Set the metatable (the caller handles GC barriers and `__gc` registration).
    pub fn set_metatable(self, mt: Option<TableRef>) {
        // SAFETY: handle invariant.
        unsafe { (*self.as_ptr()).metatable = mt.map_or(std::ptr::null_mut(), TableRef::as_ptr) }
    }
    /// 5.4 `alimit`: the array limit kept in the hint slot (0 without an array part). Read-only; the trace
    /// recorder's lockstep model compares it with its own `ATOUCH` bookkeeping (docs/JIT_TRACE.md TR30).
    #[cfg(rustynail_lua54)]
    pub fn alimit_hint(self) -> u32 {
        // SAFETY: handle invariant; `alimit` checks `asize` (T1).
        unsafe { alimit(self.as_ptr()) }
    }
    /// S4: the layout id of the hash part: the 64-bit slot at `node - 16` (0 when the part has no such slot: the dummy node or fewer
    /// than 8 nodes). Always 0 after any change of which key lives in which node (see `clear_layout_id`).
    #[inline]
    pub fn layout_id(self) -> u64 {
        // SAFETY: handle invariant; the slot exists iff `sized_hasid(lsizenode)` (dummy: `lsizenode == 0`).
        unsafe {
            let t = self.as_ptr();
            if sized_hasid((*t).lsizenode) {
                *layout_slot(t)
            } else {
                0
            }
        }
    }
    /// S4, tests and the trace compiler: store `id` in the layout-id slot; `false` (nothing stored) when the part has no slot.
    #[inline]
    pub fn set_layout_id(self, id: u64) -> bool {
        // SAFETY: as `layout_id`.
        unsafe {
            let t = self.as_ptr();
            if sized_hasid((*t).lsizenode) {
                *layout_slot(t) = id;
                true
            } else {
                false
            }
        }
    }
    /// S4 (trace compiler): the key layout of the hash part as words, appended to `out`: `lsizenode`, then for every node whose key is
    /// not nil the pair `(index << 8 | key tag, key payload bits)`. Equal descriptors mean equal key layouts (dead keys included
    /// with their own tag). Read-only.
    pub fn layout_descriptor(self, out: &mut Vec<u64>) {
        // SAFETY: handle invariant: `node` is the node vector of `2^lsizenode` nodes (the dummy node: one).
        unsafe {
            let t = self.as_ptr();
            layout_descriptor_raw((*t).node, (*t).lsizenode, out);
        }
    }
    /// log2 of the node-vector size (0 for the shared dummy node, whose single node holds a dead key).
    /// Read-only; used by the trace recorder (docs/JIT_TRACE.md TR13.4, task F1).
    pub fn lsizenode(self) -> u8 {
        // SAFETY: handle invariant.
        unsafe { (*self.as_ptr()).lsizenode }
    }
    /// Index of the node that holds the short-string key `key` (a live interned string), `None` when the
    /// hash part has no such key. Read-only (the recorder's `HREFK` slot index, task F1).
    pub fn short_str_node(self, key: StrRef) -> Option<usize> {
        // SAFETY: handle invariants; `key` is a live short string; the found node lies in the node vector.
        unsafe {
            let t = self.as_ptr();
            let n = hgetshortstr(t, key.as_ptr());
            if n.is_null() {
                None
            } else {
                Some(n.offset_from((*t).node) as usize)
            }
        }
    }
    /// H1: index of the node that holds the integer key `key` in the hash part (`getintfromhash`), `None` when the key is in the
    /// array part or absent from the hash part. Read-only (the trace compiler's `HREFV` integer form).
    pub fn int_node(self, key: i64) -> Option<usize> {
        // SAFETY: handle invariants; the node found lies in the node vector.
        unsafe {
            let t = self.as_ptr();
            if ikeyinarray(t, key) > 0 {
                return None;
            }
            let n = getintfromhash(t, key);
            if n.is_null() {
                None
            } else {
                Some(n.offset_from((*t).node) as usize)
            }
        }
    }
    /// T5: index of the node that holds the collectable-object key `key` (a table, function, userdata or thread value: compared by tag and address,
    /// `getgeneric`) in the hash part, `None` when it is absent. Read-only (the trace compiler's `HREFV` object form).
    pub fn obj_node(self, key: &Value) -> Option<usize> {
        // SAFETY: handle invariants; `key` is a live value (its address is only compared); the node found lies in the node vector.
        unsafe {
            let t = self.as_ptr();
            let n = getgeneric(t, key, false);
            if n.is_null() {
                None
            } else {
                Some(n.offset_from((*t).node) as usize)
            }
        }
    }
    /// Index of the main position of the short-string key `key` (a live interned string): where `luaH_getshortstr`
    /// starts its chain walk. Read-only (P-A `HMISS` absent-key proof).
    pub fn short_str_mainpos(self, key: StrRef) -> usize {
        // SAFETY: handle invariants; `key` is a live short string; the main position lies in the node vector.
        unsafe {
            let t = self.as_ptr();
            let h = if crate::string::mut_hash(crate::string::MUT_RECORD_MAINPOS_RAW) {
                (*key.as_ptr()).short_hash_raw()
            } else {
                LuaString::short_hash(key.as_ptr())
            };
            hashpow2(t, h).offset_from((*t).node) as usize
        }
    }
    /// A1: where `insertkey` would put the short-string key `key` (a live interned string, **absent** from the table) and what
    /// it would change, for the trace compiler's inline `NEWREF`. Read-only. `None` when the insertion is not one of the two
    /// simple shapes (the key goes to its free main position, or the colliding node sits in its own main position and the
    /// new key goes to the free node `getfreepos` finds), when the hash part is the dummy node, has more than 8 nodes, holds a
    /// key that is not a short string (or a node that is not in the canonical state of a table built from nothing:
    /// a free node with a chain link), or needs a rehash. The plan is a function of the node vector alone (keys, chain links,
    /// which values are empty, the `lastfree` position), which is what makes it valid for every table that went through the same
    /// sequence of insertions (A1 / docs/JIT_TRACE_REF.md).
    #[cold]
    #[inline(never)]
    pub fn plan_shortstr_insert(self, key: StrRef) -> Option<InsertPlan> {
        // SAFETY: handle invariants; `key` is a live short string; every node touched lies in the node vector (T2/T3).
        unsafe {
            let t = self.as_ptr();
            if isdummy(t) || sizenode(t) > 8 {
                return None;
            }
            for i in 0..sizenode(t) {
                let n = gnode(t, i);
                let kt = (*n).key_tt;
                if kt != LUA_TNIL && kt != ctb(LUA_VSHRSTR) {
                    return None;
                }
                if kt == LUA_TNIL && (*n).next != 0 {
                    return None;
                }
            }
            if !hgetshortstr(t, key.as_ptr()).is_null() {
                return None;
            }
            let kv = Value::string(key);
            let mp = mainposition(t, &kv);
            let flags = (*t).flags & !MASKFLAGS;
            let mpi = mp.offset_from((*t).node) as u8;
            if !nval_empty(mp) || isdummy(t) {
                let mut f: *mut Node = std::ptr::null_mut();
                let mut last = 0usize;
                if haslastfree(t) {
                    let mut p = *lastfree_slot(t);
                    while p > (*t).node {
                        p = p.sub(1);
                        if key_is_nil(p) {
                            f = p;
                            break;
                        }
                    }
                } else {
                    let mut i = sizenode(t);
                    while i > 0 {
                        i -= 1;
                        if key_is_nil(gnode(t, i)) {
                            f = gnode(t, i);
                            break;
                        }
                    }
                }
                if f.is_null() || (*f).next != 0 {
                    return None;
                }
                let fi = f.offset_from((*t).node) as usize;
                if haslastfree(t) {
                    last = fi;
                }
                let othern = mainposition(t, &nkey(mp));
                if othern != mp {
                    return None; // the colliding node is out of its main position: it would be moved
                }
                let node_next = if (*mp).next != 0 {
                    mp.offset((*mp).next as isize).offset_from(f) as i32
                } else {
                    0
                };
                return Some(InsertPlan {
                    node: fi as u8,
                    main: mpi,
                    main_next: f.offset_from(mp) as i32,
                    node_next,
                    lastfree: if haslastfree(t) {
                        Some(last as u8)
                    } else {
                        None
                    },
                    flags,
                    layout: sized_hasid((*t).lsizenode),
                });
            }
            if !key_is_nil(mp) {
                return None; // an empty value behind a key (not canonical)
            }
            Some(InsertPlan {
                node: mpi,
                main: mpi,
                main_next: (*mp).next,
                node_next: (*mp).next,
                lastfree: None,
                flags,
                layout: sized_hasid((*t).lsizenode),
            })
        }
    }
    /// A1: the hash part as the trace recorder compares it to the state it expects: per node `(key tag, key payload, chain
    /// link, value is empty)`, and the index `lastfree` points at (0 without one). Read-only.
    #[cold]
    #[inline(never)]
    pub fn hash_image(self) -> HashImage {
        // SAFETY: handle invariant; nodes lie in the node vector (T2).
        unsafe {
            let t = self.as_ptr();
            let n = if isdummy(t) { 0 } else { sizenode(t) };
            let img = (0..n)
                .map(|i| {
                    let nd = gnode(t, i);
                    (
                        (*nd).key_tt,
                        (*nd).key.addr() as u64,
                        (*nd).next,
                        nval_empty(nd),
                    )
                })
                .collect();
            let last = if n > 0 && haslastfree(t) {
                (*lastfree_slot(t)).offset_from((*t).node) as usize
            } else {
                0
            };
            (img, last)
        }
    }
    /// Chain offset (`next`, in nodes) of node `idx` (`idx < 2^lsizenode`). Read-only (P-A `HMISS`).
    pub fn node_next(self, idx: usize) -> i32 {
        // SAFETY: handle invariant; `idx` is checked against the node count (T2).
        unsafe {
            let t = self.as_ptr();
            assert!(idx < sizenode(t), "node index out of range");
            (*gnode(t, idx)).next
        }
    }
    /// The trace compiler's `NEWREF`: insert the short-string key `key` (a live interned string) with the value `true`
    /// and return the index of the node that now holds it. `None` when the key is already in the hash part (also with an
    /// empty value) and `present_ok` is false (nothing done), or when the insertion fails (memory limit: the table is intact).
    /// Same result as `short_str_node` + `set_str` + `short_str_node`, with one lookup for the presence test and one for
    /// the answer instead of four (P-TINS3). Does what `set` does: rehash if needed, write barrier, TM cache invalidation.
    /// Pointer-returning core of [`TableRef::newref_shortstr`] for JIT trace helpers: avoids the
    /// `offset_from` (div-by-24) -> `node_addr` (mul-by-24) round-trip and skips generic `mainposition`
    /// dispatch on freshly promoted short strings. Returns null on failure / already present.
    pub fn newref_shortstr_ptr(self, heap: &mut Heap, key: StrRef, present_ok: bool) -> *mut Node {
        // SAFETY: handle invariants; `key` is a live short string (T3/T4); the node found lies in the node vector.
        unsafe {
            let t = self.as_ptr();
            let kp = key.as_ptr();
            let unpromoted =
                (*kp).extra_raw() == 0 && !crate::string::mut_hash(crate::string::MUT_PROMOTE_SKIP);
            let kv = Value::string(key);
            if unpromoted {
                // Invariant I-H: an unpromoted short string is not a key in any table yet.
                let h = LuaString::promote_short_with_seed(kp, heap.seed());
                if !isdummy(t) && ((*t).lsizenode != 0 || (*t).asize != 0) {
                    let mp = hashpow2(t, h);
                    if nval_empty(mp) {
                        if !mut_shape(1) {
                            clear_layout_id(t);
                        }
                        set_nkey(mp, &kv);
                        (*mp).val_tt = LUA_VTRUE;
                        heap.barrier_back(t.cast(), &kv);
                        self.invalidate_tm_cache();
                        return mp;
                    }
                    let n = insertkey_collide_node(t, mp, &kv, &Value::TRUE);
                    if !n.is_null() {
                        heap.barrier_back(t.cast(), &kv);
                        self.invalidate_tm_cache();
                        return n;
                    }
                }
            } else {
                if !hgetshortstr(t, kp).is_null() {
                    if !present_ok {
                        return std::ptr::null_mut();
                    }
                    if self.set_str(heap, key, &Value::TRUE).is_err() {
                        return std::ptr::null_mut();
                    }
                    return hgetshortstr(t, kp);
                }
                if !isdummy(t) && ((*t).lsizenode != 0 || (*t).asize != 0) {
                    let mp = hashpow2(t, (*kp).hdr.hash.get());
                    let n = if nval_empty(mp) {
                        if !mut_shape(1) {
                            clear_layout_id(t);
                        }
                        set_nkey(mp, &kv);
                        (*mp).val_tt = LUA_VTRUE;
                        mp
                    } else {
                        insertkey_collide_node(t, mp, &kv, &Value::TRUE)
                    };
                    if !n.is_null() {
                        heap.barrier_back(t.cast(), &kv);
                        self.invalidate_tm_cache();
                        return n;
                    }
                }
            }
            if newkey(heap, t, &kv, &Value::TRUE).is_err() {
                return std::ptr::null_mut();
            }
            self.invalidate_tm_cache();
            hgetshortstr(t, kp)
        }
    }
    pub fn newref_shortstr(self, heap: &mut Heap, key: StrRef, present_ok: bool) -> Option<usize> {
        let n = self.newref_shortstr_ptr(heap, key, present_ok);
        if n.is_null() {
            None
        } else {
            // SAFETY: `n` is a node in `(*t).node`.
            Some(unsafe { n.offset_from((*self.as_ptr()).node) as usize })
        }
    }
    /// P1 (docs/JIT_TRACE.md section 32): the first `NEWREF` of a group of `n` short-string keys that a trace inserts into a table it
    /// allocated, with nothing in between that can exit or look at the table: the hash part goes straight to the size the interpreter
    /// reaches after the `n` insertions (`2^lsize` nodes, `lsize = ceillog2(n)`) and `key` is inserted into it with the value `true`
    /// (the `HSTORE` that follows overwrites it), as [`TableRef::newref_shortstr`] does (barriers, `invalidateTMcache`). The growth
    /// steps the interpreter takes on the way (dummy -> 1 -> 2 -> 4 ... nodes, each new vector allocated before the old one is freed)
    /// are replayed on the allocator: the same `alloc_counted` / `free_counted` calls with the same sizes in the same order, without
    /// initialising the intermediate vectors. So the accounting, the memory-limit checks (each step checks exactly what the
    /// interpreter's step checks) and the allocator's free lists end as the interpreter leaves them. Returns the node index of
    /// `key`; `None` (nothing done, every intermediate block freed again) when the table is not empty (an array part, a hash part),
    /// `lsize` is not 1..=3, or an allocation fails: the trace then exits before the instruction and the interpreter inserts the
    /// keys one by one with its own error behaviour.
    pub fn newref_presize(self, heap: &mut Heap, key: StrRef, lsize: u8) -> Option<usize> {
        // SAFETY: handle invariants; every intermediate block is a fresh allocation freed with its own size and accounted bytes;
        // `setnodevector` writes the table only after its allocation succeeded.
        unsafe {
            let t = self.as_ptr();
            if !isdummy(t) || (*t).asize != 0 || !(1..=3).contains(&lsize) {
                return None;
            }
            let mut prev: Option<(*mut u8, u8)> = None;
            let free = |heap: &mut Heap, p: Option<(*mut u8, u8)>| {
                if let Some((b, l)) = p {
                    heap.mem
                        .free_counted(b, sizehash_alloc(l), sizehash_bytes(l));
                }
            };
            for l in 0..lsize {
                let b = match heap.mem.alloc_counted(sizehash_alloc(l), sizehash_bytes(l)) {
                    Ok(b) => b.as_ptr(),
                    Err(_) => {
                        free(heap, prev);
                        return None;
                    }
                };
                free(heap, prev);
                prev = Some((b, l));
            }
            if setnodevector(heap, t, 1u32 << lsize).is_err() {
                free(heap, prev);
                return None;
            }
            if !mut_presize(1) {
                free(heap, prev);
            }
            let kv = Value::string(key);
            let done = insertkey(t, &kv, &Value::TRUE);
            debug_assert!(done);
            heap.barrier_back(t.cast(), &kv);
            heap.barrier_back(t.cast(), &Value::TRUE);
            self.invalidate_tm_cache();
            let n = hgetshortstr(t, key.as_ptr());
            (!n.is_null()).then(|| n.offset_from((*t).node) as usize)
        }
    }
    /// Address of node `idx` (`idx < 2^lsizenode`). Read-only (J5 `NEWREF` hands it to the trace).
    pub fn node_addr(self, idx: usize) -> usize {
        // SAFETY: handle invariant; `idx` is checked against the node count (T2).
        unsafe {
            let t = self.as_ptr();
            assert!(idx < sizenode(t), "node index out of range");
            gnode(t, idx) as usize
        }
    }
    /// Key tag and key payload bits of node `idx` (`idx < 2^lsizenode`; the dummy node's key is a dead key).
    /// Read-only (task F1 lockstep model).
    pub fn node_key(self, idx: usize) -> (u8, u64) {
        // SAFETY: handle invariant; `idx` is checked against the node count (T2).
        unsafe {
            let t = self.as_ptr();
            assert!(idx < sizenode(t), "node index out of range");
            let n = gnode(t, idx);
            ((*n).key_tt, (*n).key.addr() as u64)
        }
    }
    /// The key of node `idx` as a pointer *with provenance* (F6: `node_key` returns the address as an integer, which Miri cannot turn
    /// back into a pointer). Meaningful only when the node's key tag is a collectable type; read-only, dereferenced by the caller only.
    pub fn node_key_gc(self, idx: usize) -> *mut GcHeader {
        // SAFETY: handle invariant; `idx` is checked against the node count (T2); the payload word is read as a pointer, which is
        // a plain copy of the stored bits (the caller checks the key tag before using it).
        unsafe {
            let t = self.as_ptr();
            assert!(idx < sizenode(t), "node index out of range");
            (*gnode(t, idx)).key.gc()
        }
    }
    /// Value of node `idx` as stored (nil variants included). Read-only (task F1 lockstep model).
    pub fn node_value(self, idx: usize) -> Value {
        // SAFETY: handle invariant; `idx` is checked against the node count (T2).
        unsafe {
            let t = self.as_ptr();
            assert!(idx < sizenode(t), "node index out of range");
            nval(gnode(t, idx))
        }
    }
    /// Metamethod-absence cache flags.
    pub fn flags(self) -> u8 {
        // SAFETY: handle invariant.
        unsafe { (*self.as_ptr()).flags }
    }
    /// `invalidateTMcache`.
    #[inline]
    pub fn invalidate_tm_cache(self) {
        // SAFETY: handle invariant.
        unsafe { (*self.as_ptr()).flags &= !MASKFLAGS }
    }
    /// `checknoTM`: true when the (optional) metatable is known not to have event `e` (fast events only).
    #[inline]
    pub fn no_tm(mt: Option<TableRef>, e: Tm) -> bool {
        match mt {
            None => true,
            Some(m) => m.flags() & (1u8 << e as u8) != 0,
        }
    }

    // ---- reads --------------------------------------------------------------------------------

    /// `luaH_getint`; absent and empty both give nil.
    #[inline]
    pub fn get_int(self, key: i64) -> Value {
        let t = self.as_ptr();
        // SAFETY: handle invariant; index checked against asize.
        unsafe {
            let k = ikeyinarray(t, key);
            if k > 0 {
                alimit_touch(t, k as u64 - 1);
                let v = arr_get(t, k as usize - 1);
                if v.is_nil() {
                    Value::NIL
                } else {
                    v
                }
            } else {
                node_value_or_nil(getintfromhash(t, key))
            }
        }
    }

    /// [`get_int_arr`](Self::get_int_arr) without the 5.4 `alimit_touch` side effect: for observers (the trace recorder's lockstep and
    /// its look-ahead reads) that must not move the array limit, which `#t` of a table with holes depends on. Identical on 5.5.
    #[inline(always)]
    pub fn peek_int_arr(self, key: i64) -> Option<Value> {
        let t = self.as_ptr();
        let u = (key as u64).wrapping_sub(1);
        // SAFETY: handle invariant; index checked against asize.
        unsafe {
            if u < (*t).asize as u64 {
                let tag = *arr_tag(t, u as usize);
                if tag & 0x0F != LUA_TNIL {
                    return Some(Value::from_parts(tag, *arr_val(t, u as usize)));
                }
            }
        }
        None
    }
    /// Array-part hit of `get_int`: `Some` only for a non-nil value in the array part.
    #[inline(always)]
    pub fn get_int_arr(self, key: i64) -> Option<Value> {
        let t = self.as_ptr();
        let u = (key as u64).wrapping_sub(1);
        // SAFETY: handle invariant; index checked against asize.
        unsafe {
            if u < (*t).asize as u64 {
                alimit_touch(t, u);
                let tag = *arr_tag(t, u as usize);
                if tag & 0x0F != LUA_TNIL {
                    return Some(Value::from_parts(tag, *arr_val(t, u as usize)));
                }
            }
        }
        None
    }

    /// `luaH_getshortstr`.
    #[inline]
    pub fn get_short_str(self, key: StrRef) -> Value {
        // SAFETY: handle invariants.
        unsafe { node_value_or_nil(hgetshortstr(self.as_ptr(), key.as_ptr())) }
    }

    /// Cached short-string lookup using a caller-owned node index hint (100% immune to value
    /// overwrites and table rehashes: verifies key identity at `slot` before returning its value).
    #[inline]
    pub fn get_short_str_cached(self, key: StrRef, slot: &std::cell::Cell<u32>) -> Value {
        let t = self.as_ptr();
        let kp = key.as_ptr();
        let idx = slot.get() as usize;
        // SAFETY: `t` and `kp` are live; `idx < sizenode(t)` guarantees `(*t).node.add(idx)` is in-bounds.
        unsafe {
            if idx < sizenode(t) {
                let n = (*t).node.add(idx);
                if (*n).key_tt == ctb(LUA_VSHRSTR) && (*n).key.addr() == kp as usize {
                    return node_value_or_nil(n);
                }
            }
            let n = hgetshortstr(t, kp);
            if !n.is_null() {
                slot.set(n.offset_from((*t).node) as u32);
            }
            node_value_or_nil(n)
        }
    }

    /// `luaH_getstr` (short or long).
    pub fn get_str(self, key: StrRef) -> Value {
        // SAFETY: handle invariants.
        unsafe { node_value_or_nil(hgetstr(self.as_ptr(), key.as_ptr())) }
    }

    /// [`TableRef::get`] with the key passed by value (in registers): the interpreter's fast
    /// paths use it so that their operand copies are never address-taken (spilled).
    #[inline(never)]
    pub fn get_by_val(self, key: Value) -> Value {
        self.get(&key)
    }

    /// `luaH_get`: raw get; absent keys (including nil/NaN) give nil.
    pub fn get(self, key: &Value) -> Value {
        let t = self.as_ptr();
        match key.tag() {
            x if x == ctb(LUA_VSHRSTR) => match key.as_gc() {
                // SAFETY: live short string; the pointer keeps the full provenance of the value's payload.
                Some(s) => unsafe { node_value_or_nil(hgetshortstr(t, s.cast())) },
                None => Value::NIL,
            },
            LUA_VNUMINT => self.get_int(key.as_int().unwrap_or(0)),
            LUA_VNIL | LUA_VEMPTY | LUA_VABSTKEY | LUA_VNOTABLE => Value::NIL,
            LUA_VNUMFLT => {
                let f = key.as_float().unwrap_or(0.0);
                match float_to_int(f, F2I::Eq) {
                    Some(k) => self.get_int(k),
                    // SAFETY: valid table.
                    None => unsafe { node_value_or_nil(getgeneric(t, key, false)) },
                }
            }
            // SAFETY: valid table.
            _ => unsafe { node_value_or_nil(getgeneric(t, key, false)) },
        }
    }

    // ---- writes -------------------------------------------------------------------------------

    /// `luaH_pset`: set if the key is present with a non-nil value; otherwise an encoding of where it
    /// was (see `HOK`..): `HNOTFOUND`, `HFIRSTNODE + node index`, or `~array index` (negative).
    pub fn pset(self, key: Value, val: Value) -> i32 {
        let t = self.as_ptr();
        match key.tag() {
            x if x == ctb(LUA_VSHRSTR) => match key.as_gc() {
                // SAFETY: live short string; payload pointer keeps full provenance (it may be stored as a key).
                Some(s) => unsafe { self.psetshortstr(s.cast(), val) },
                None => HNOTFOUND,
            },
            LUA_VNUMINT => self.psetint(key.as_int().unwrap_or(0), val),
            LUA_VNIL => HNOTFOUND,
            LUA_VNUMFLT => {
                let f = key.as_float().unwrap_or(0.0);
                match float_to_int(f, F2I::Eq) {
                    Some(k) => self.psetint(k, val),
                    // SAFETY: valid table.
                    None => unsafe { finishnodeset(t, getgeneric(t, &key, false), &val) },
                }
            }
            // SAFETY: valid table.
            _ => unsafe { finishnodeset(t, getgeneric(t, &key, false), &val) },
        }
    }

    /// Inline array-part store over a non-empty slot, or over an empty one of a table without
    /// a metatable (no `__newindex` to consult: filling a pre-sized array); `false` means "use
    /// [`TableRef::psetint`]".
    #[inline(always)]
    pub fn pset_existing_int_arr(self, key: i64, val: Value) -> bool {
        let t = self.as_ptr();
        let u = (key as u64).wrapping_sub(1);
        // SAFETY: handle invariant; index checked against asize.
        unsafe {
            if u < (*t).asize as u64 && (!arr_empty(t, u as usize) || (*t).metatable.is_null()) {
                alimit_touch(t, u);
                arr_set(t, u as usize, &val);
                return true;
            }
        }
        false
    }

    /// N2: bulk `t[dst + j] = t[src + j]` for `j` in `0..count` (the library's element-shifting
    /// loops of `table.insert/remove/move`, `memmove` semantics: the ranges may overlap).
    ///
    /// Taken only when both ranges lie entirely inside the array part (1-based indices, `src`,
    /// `dst` >= 1) and no metamethod can fire for these reads and writes (no metatable, or one
    /// known to lack `__index` and `__newindex`); otherwise nothing is touched and `false` is
    /// returned, so the caller runs the exact `lua_geti`/`lua_seti` loop.
    ///
    /// No GC barrier is needed: the table keeps exactly the children it had (a value only moves
    /// to another slot of the same table), so a black table cannot gain a white child.
    /// `backward` is the direction of the reference loop; it only matters for the 5.4 array-limit
    /// hint, which every `luaH_getint` / `luaH_setint` access updates.
    pub fn arr_move(self, src: i64, dst: i64, count: usize, backward: bool) -> bool {
        let t = self.as_ptr();
        let mt = self.metatable();
        if !mut_tbl_move_meta_skip()
            && !(TableRef::no_tm(mt, Tm::Index) && TableRef::no_tm(mt, Tm::NewIndex))
        {
            return false;
        }
        if src < 1 || dst < 1 {
            return false;
        }
        // SAFETY: handle invariant; both ranges are checked against asize before any access.
        unsafe {
            let asize = (*t).asize as u64;
            let n = count as u64;
            if (src as u64 - 1) + n > asize || (dst as u64 - 1) + n > asize {
                return false;
            }
            if n == 0 {
                return true;
            }
            #[cfg(rustynail_lua54)]
            {
                // replay the limit updates of the reference's alternating read / write accesses
                alimit_replay_move(t, src as u64 - 1, dst as u64 - 1, n, backward);
            }
            #[cfg(not(rustynail_lua54))]
            let _ = backward;
            let (s, d) = (src as usize - 1, dst as usize - 1);
            let c = count;
            // tags ascend with the index, payloads descend: the range [s, s + c) of payloads
            // starts at `arr_val(s + c - 1)`
            std::ptr::copy(arr_tag(t, s), arr_tag(t, d), c);
            std::ptr::copy(arr_val(t, s + c - 1), arr_val(t, d + c - 1), c);
        }
        true
    }

    /// M1 (rn-std `STR_FAST` bit `TMOVEPRE`, docs/JIT_TRACE.md section 59): before `table.move(self, spos, spos + count - 1, 1, dst)` copies
    /// element by element into the *empty* table `dst` (no metatable, no array part, the dummy node), give `dst` the array part that the
    /// copy's own growth ends with, so that the bulk [`TableRef::arr_copy_to`] applies. Exact only when the copy inserts every key `1..=count`
    /// in ascending order: every source value of the range is non-nil (a nil is not inserted and changes the growth). Then every insertion of
    /// key `k` into the full array `1..k-1` with an empty hash part resizes to `2^ceillog2(k)` with no hash part (5.5 `rehash_append` /
    /// `rehash_dummy_int`, 5.4 `computesizes`: more than half of `1..2^i` used), so the growth ends at `(2^ceillog2(count), 0)`: the same
    /// `resize` call this makes up front. Returns whether `dst` was resized (a failed allocation leaves `dst` empty and returns false: the
    /// element loop then fails as before). Mutant `tmove_presize_holes` (the hole test dropped).
    pub fn move_presize(self, heap: &mut Heap, dst: TableRef, spos: i64, count: u64) -> bool {
        if self == dst
            || spos < 1
            || count == 0
            || count > 1 << 26
            || dst.metatable().is_some()
            || dst.array_size() != 0
            || dst.hash_size() != 0
        {
            return false;
        }
        // SAFETY: handle invariants; the range is checked against the array size before the tags are read.
        unsafe {
            let s = self.as_ptr();
            let si = spos as u64 - 1;
            if si + count > (*s).asize as u64 {
                return false;
            }
            if !mut_tlib(1) && (si..si + count).any(|k| arr_empty(s, k as usize)) {
                return false;
            }
        }
        dst.resize(heap, 1u32 << ceillog2(count as u32), 0).is_ok()
    }

    /// N2: bulk `dst[dpos + j] = self[spos + j]` for `j` in `0..count` between two *different*
    /// tables (`table.move(a, f, e, t, b)`). Taken only when the source range lies in `self`'s
    /// array part, the destination range in `dst`'s, `self` has no `__index` and `dst` no
    /// `__newindex` (no metatable, or one known to lack it); otherwise nothing is touched and
    /// `false` is returned.
    ///
    /// GC: `dst` gains children, so a black `dst` is handled like the per-element `raw_set_int`
    /// barrier would (`barrier_back` for every collectable value; the first white one turns the
    /// table gray, the rest are no-ops).
    pub fn arr_copy_to(
        self,
        heap: &mut Heap,
        dst: TableRef,
        spos: i64,
        dpos: i64,
        count: usize,
    ) -> bool {
        let (s, d) = (self.as_ptr(), dst.as_ptr());
        if s == d || spos < 1 || dpos < 1 {
            return false;
        }
        if !mut_tbl_move_meta_skip()
            && !(TableRef::no_tm(self.metatable(), Tm::Index)
                && TableRef::no_tm(dst.metatable(), Tm::NewIndex))
        {
            return false;
        }
        // SAFETY: handle invariants; both ranges are checked against the array sizes before any access.
        unsafe {
            let n = count as u64;
            if (spos as u64 - 1) + n > (*s).asize as u64
                || (dpos as u64 - 1) + n > (*d).asize as u64
            {
                return false;
            }
            if n == 0 {
                return true;
            }
            let (si, di) = (spos as usize - 1, dpos as usize - 1);
            #[cfg(rustynail_lua54)]
            {
                // (the touches of two different tables commute: each table replays its own ascending run)
                alimit_replay_asc(s, si as u64, count as u64);
                alimit_replay_asc(d, di as u64, count as u64);
            }
            std::ptr::copy_nonoverlapping(arr_tag(s, si), arr_tag(d, di), count);
            std::ptr::copy_nonoverlapping(
                arr_val(s, si + count - 1),
                arr_val(d, di + count - 1),
                count,
            );
            // section 111A-L (`farr`): slots copied from a table that is no float array end the destination's invariant
            if BITFARR != 0 && (*s).flags & BITFARR == 0 {
                (*d).flags &= !BITFARR;
            }
            if (*d).marked & BLACKBIT != 0 {
                for j in 0..count {
                    let v = arr_get(d, di + j);
                    heap.barrier_back(d.cast(), &v);
                }
            }
        }
        true
    }

    /// `psetint` with the array fast path (`luaH_fastseti`).
    pub fn psetint(self, key: i64, val: Value) -> i32 {
        let t = self.as_ptr();
        // SAFETY: handle invariant; array index checked.
        unsafe {
            let u = (key as u64).wrapping_sub(1);
            if u < (*t).asize as u64 {
                alimit_touch(t, u);
                let u = u as usize;
                if !arr_empty(t, u) || TableRef::no_tm(self.metatable(), Tm::NewIndex) {
                    arr_set(t, u, &val);
                    HOK
                } else {
                    !(u as i32)
                }
            } else {
                finishnodeset(t, getintfromhash(t, key), &val)
            }
        }
    }

    /// Inline fast path of `psetshortstr`: overwrite an existing non-empty entry. `false` means
    /// "use [`TableRef::psetshortstr`]" (nothing has been modified).
    ///
    /// # Safety
    /// `key` must be a live short string.
    #[inline(always)]
    pub unsafe fn pset_existing_shortstr(self, key: *const LuaString, val: Value) -> bool {
        let t = self.as_ptr();
        // SAFETY: per contract; T2/T3.
        unsafe {
            let slot = hgetshortstr(t, key);
            if !slot.is_null() && !nval_empty(slot) {
                set_nval(slot, &val);
                return true;
            }
        }
        false
    }

    /// [`TableRef::pset_existing_shortstr`] that hands the lookup's result to
    /// [`TableRef::psetshortstr_after`] on a miss, so that a store of a new key (or one going to
    /// `__newindex`) does not look the key up twice.
    ///
    /// # Safety
    /// `key` must be a live short string.
    #[inline(always)]
    pub unsafe fn pset_existing_shortstr_slot(
        self,
        key: *const LuaString,
        val: Value,
    ) -> Result<(), StrSlot> {
        let t = self.as_ptr();
        // SAFETY: per contract; T2/T3.
        unsafe {
            let slot = hgetshortstr(t, key);
            if !slot.is_null() && !nval_empty(slot) {
                set_nval(slot, &val);
                return Ok(());
            }
            Err(StrSlot(slot))
        }
    }

    /// `luaH_psetshortstr`.
    ///
    /// # Safety
    /// `key` must be a live short string.
    pub unsafe fn psetshortstr(self, key: *const LuaString, val: Value) -> i32 {
        let t = self.as_ptr();
        // SAFETY: per contract; T2/T3.
        unsafe {
            let slot = hgetshortstr(t, key);
            if !slot.is_null() && !nval_empty(slot) {
                set_nval(slot, &val);
                return HOK;
            }
            self.psetshortstr_miss(key, slot, val)
        }
    }

    /// The rest of [`TableRef::psetshortstr`] after [`TableRef::pset_existing_shortstr_slot`]
    /// found no existing entry: insert the key if there is no `__newindex`, else (or when the
    /// insertion needs a rehash or a barrier) return the code for `finish_set`.
    ///
    /// # Safety
    /// `key` must be a live short string and `slot` the result of that lookup on this table, with
    /// nothing modified in between.
    #[inline(never)]
    pub unsafe fn psetshortstr_after(
        self,
        key: *const LuaString,
        slot: StrSlot,
        val: Value,
    ) -> i32 {
        // SAFETY: per contract.
        unsafe { self.psetshortstr_miss(key, slot.0, val) }
    }

    /// # Safety
    /// As [`TableRef::psetshortstr_after`] (`slot` null or a node of this table).
    #[inline(always)]
    unsafe fn psetshortstr_miss(self, key: *const LuaString, slot: *mut Node, val: Value) -> i32 {
        let t = self.as_ptr();
        // SAFETY: per contract of the callers; T2/T3.
        unsafe {
            if TableRef::no_tm(self.metatable(), Tm::NewIndex) {
                if val.is_nil() {
                    return HOK;
                }
                if !slot.is_null() {
                    set_nval(slot, &val);
                    self.invalidate_tm_cache();
                    return HOK;
                }
                let need_barrier =
                    (*t).marked & BLACKBIT != 0 && (*key).hdr.marked & WHITEBITS != 0;
                if !need_barrier {
                    let tk = Value::string(StrRef(NonNull::new_unchecked(key as *mut LuaString)));
                    if insertkey(t, &tk, &val) {
                        self.invalidate_tm_cache();
                        return HOK;
                    }
                }
            }
            retpsetcode(t, slot)
        }
    }

    /// `luaH_finishset`: complete a set after `pset` returned `hres != HOK`.
    pub fn finish_set(
        self,
        heap: &mut Heap,
        key: &Value,
        value: &Value,
        hres: i32,
    ) -> Result<(), TableError> {
        let t = self.as_ptr();
        debug_assert!(hres != HOK);
        // SAFETY: handle invariants; `hres` came from `pset` on this table.
        unsafe {
            if hres == HNOTFOUND {
                // not `*key`: the VM wrote the key as two 8-byte stores a moment ago; one 16-byte load of it fails
                // store-to-load forwarding (~12 cycles, 25-45 % of the whole insert on a fresh table: P-TINS1)
                let mut actk = Value::load(key);
                if key.is_nil() {
                    return Err(TableError::NilIndex);
                } else if let Some(f) = key.as_float() {
                    if let Some(k) = float_to_int(f, F2I::Eq) {
                        actk = Value::int(k);
                    } else if f.is_nan() {
                        return Err(TableError::NanIndex);
                    }
                } else if key.is_long_string() {
                    // an external string may be short: it must be internalised to be used as a key
                    if let (Some(s), Some(g)) = (key.as_string(), key.as_gc()) {
                        if s.len() <= crate::string::MAX_SHORT_LEN {
                            let sr = StrRef(NonNull::new_unchecked(g.cast::<LuaString>()));
                            actk = Value::string(heap.normalize_str(sr)?);
                        }
                    }
                }
                if actk.tag() == LUA_VNUMINT && isdummy(t) {
                    // 215BX: the append to a full array part of a table without a hash part (the interpreter's `t[#t + 1] = v`)
                    if let Some(r) = grow_append_nk(heap, t, &actk, value) {
                        r?;
                        heap.barrier_back(t.cast(), value);
                        return Ok(());
                    }
                }
                newkey(heap, t, &actk, value)
            } else if hres > 0 {
                set_nval(gnode(t, (hres - HFIRSTNODE) as usize), value);
                Ok(())
            } else {
                arr_set(t, (!hres) as usize, value);
                Ok(())
            }
        }
    }

    /// `luaH_set` + TM-cache invalidation (raw set, no metamethods).
    pub fn set(self, heap: &mut Heap, key: &Value, value: &Value) -> Result<(), TableError> {
        // SAFETY: references point to initialised values (`Value::load`: no 16-byte load, see `finish_set`).
        let hres = unsafe { self.pset(Value::load(key), Value::load(value)) };
        let r = if hres != HOK {
            self.finish_set(heap, key, value, hres)
        } else {
            Ok(())
        };
        self.invalidate_tm_cache();
        r
    }

    /// `luaH_setint`.
    pub fn set_int(self, heap: &mut Heap, key: i64, value: &Value) -> Result<(), TableError> {
        let t = self.as_ptr();
        // SAFETY: handle invariants.
        unsafe {
            let ik = ikeyinarray(t, key);
            if ik > 0 {
                alimit_touch(t, ik as u64 - 1);
                arr_set(t, ik as usize - 1, value);
                return Ok(());
            }
            set_int_hash(heap, t, key, value)
        }
    }

    /// H5: inserts the interned short string `key`, which the caller knows is absent, with the non-nil `value`: the insertion of
    /// `set_str` (`insertkey`: the free main position, or the collision / free-position path) without the lookup, the type dispatch
    /// and the table-error plumbing. `false` when the hash part has no free node (or none at all): nothing has changed, the caller
    /// falls back to `set_str` (rehash). The caller invalidates the metamethod-absence flags once after its insertions
    /// ([`TableRef::invalidate_tm_cache`]); no write barrier (the caller's table is white and the collector is stopped).
    #[inline]
    pub fn insert_absent_shortstr(self, key: StrRef, value: &Value) -> bool {
        // SAFETY: handle invariant; `key` is a live short string (T3/T4) that is not in the table (contract); `insertkey` only
        // writes a free node of the table's own node vector.
        unsafe { insertkey(self.as_ptr(), &Value::string(key), value) }
    }

    /// Raw set with a string key (interned or not).
    pub fn set_str(self, heap: &mut Heap, key: StrRef, value: &Value) -> Result<(), TableError> {
        self.set(heap, &Value::string(key), value)
    }

    /// `table.clear` (LuaJIT extension): sets every array slot and every hash value to nil, keeping the allocated array
    /// and hash capacity, the keys' node layout and the metatable. Raw (no metamethods). This is `t[k] = nil` for every
    /// present key, so it needs no write barrier (a nil store creates no reference) and leaves the shape that compiled
    /// code and traces guard on (array size, node count, key positions) untouched; entries are dead-keyed by the
    /// collector exactly as after individual removals, and a traversal in progress simply finds nothing left.
    pub fn clear_values(self) {
        let t = self.as_ptr();
        // SAFETY: handle invariant; every index is below `asize` / `sizenode`.
        unsafe {
            for i in 0..(*t).asize as usize {
                if !arr_empty(t, i) {
                    arr_set(t, i, &Value::NIL);
                }
            }
            if !isdummy(t) {
                for j in 0..sizenode(t) {
                    let n = gnode(t, j);
                    if !nval_empty(n) {
                        set_nval(n, &Value::NIL);
                    }
                }
            }
        }
        self.invalidate_tm_cache();
    }

    /// `luaH_resize`.
    pub fn resize(self, heap: &mut Heap, nasize: u32, nhsize: u32) -> Result<(), TableError> {
        // SAFETY: handle invariant.
        unsafe { resize(heap, self.as_ptr(), nasize, nhsize) }
    }

    /// `luaH_resizearray`.
    pub fn resize_array(self, heap: &mut Heap, nasize: u32) -> Result<(), TableError> {
        let nsize = self.hash_size() as u32;
        self.resize(heap, nasize, nsize)
    }

    /// Debugging aid: (index of the main position of `key`, node count, index of the node holding
    /// `key` if any, whether that main position currently holds a live value).
    #[doc(hidden)]
    pub fn debug_position(self, key: &Value) -> (usize, usize, Option<usize>, bool) {
        let t = self.as_ptr();
        // SAFETY: handle invariant.
        unsafe {
            let mp = mainposition(t, key);
            let n = getgeneric(t, key, false);
            (
                mp.offset_from((*t).node) as usize,
                sizenode(t),
                if n.is_null() {
                    None
                } else {
                    Some(n.offset_from((*t).node) as usize)
                },
                !nval_empty(mp),
            )
        }
    }

    /// Debugging aid: one line per hash node: `idx: E=<empty> next=<n> K=<key>`.
    #[doc(hidden)]
    pub fn debug_nodes(self) -> Vec<String> {
        let t = self.as_ptr();
        let mut out = vec![format!(
            "ASIZE {} NODES {}",
            self.array_size(),
            self.hash_size()
        )];
        // SAFETY: handle invariant.
        unsafe {
            if isdummy(t) {
                return out;
            }
            for i in 0..sizenode(t) {
                let n = gnode(t, i);
                let k = (*n).key_tt;
                let kd = if k == LUA_VNIL {
                    "nil".to_string()
                } else if k == LUA_TDEADKEY {
                    "dead".to_string()
                } else if k == LUA_VNUMINT {
                    format!("i{}", (*n).key.int())
                } else if k == LUA_VNUMFLT {
                    "fl".to_string()
                } else if let Some(s) = nkey(n).as_string() {
                    let b = s.as_bytes();
                    let head = String::from_utf8_lossy(&b[..b.len().min(12)]).into_owned();
                    if b.len() > 12 {
                        format!("s{head}{}", b[b.len() - 1] as char)
                    } else {
                        format!("s{head}")
                    }
                } else {
                    format!("?{k}")
                };
                out.push(format!(
                    "{i}: E={} next={} K={kd}",
                    nval_empty(n) as i32,
                    (*n).next
                ));
            }
        }
        out
    }

    // ---- length & traversal ---------------------------------------------------------------------

    /// 5.4 `luaH_getn`: a border of the table, using (and updating) the array limit `alimit`.
    #[cfg(rustynail_lua54)]
    pub fn len(self, heap: &Heap) -> u64 {
        let _ = heap;
        let t = self.as_ptr();
        // SAFETY: T1/T2; every index is checked against the real array size `asize`.
        unsafe {
            let asize = (*t).asize;
            let mut limit = alimit(t);
            if limit > 0 && arr_empty(t, limit as usize - 1) {
                // there must be a boundary before 'limit'
                if limit >= 2 && !arr_empty(t, limit as usize - 2) {
                    // 'limit - 1' is a boundary; can it be a new limit?
                    if ispow2realasize(t) && !(limit - 1).is_power_of_two() {
                        *lenhint(t) = limit - 1;
                        (*t).flags |= BITRAS; // now 'alimit' is not the real size
                    }
                    return (limit - 1) as u64;
                } else {
                    // must search for a boundary in [0, limit]
                    let boundary = binsearch(t, 0, limit);
                    // can this boundary represent the real size of the array?
                    if ispow2realasize(t) && boundary > asize / 2 {
                        *lenhint(t) = boundary;
                        (*t).flags |= BITRAS;
                    }
                    return boundary as u64;
                }
            }
            // 'limit' is zero or present in table
            if limit != asize {
                // 'limit' > 0 and array has more elements after 'limit'
                if arr_empty(t, limit as usize) {
                    return limit as u64; // 'limit + 1' is empty: this is the boundary
                }
                // else, try last element in the array
                limit = asize;
                if arr_empty(t, limit as usize - 1) {
                    // there must be a boundary in the array after old limit, and it must be a
                    // valid new limit
                    let boundary = binsearch(t, alimit(t), limit);
                    *lenhint(t) = boundary;
                    return boundary as u64;
                }
                // else, new limit is present in the table; check the hash part
            }
            if isdummy(t) || hashkeyisempty(t, limit as u64 + 1) {
                limit as u64 // 'limit + 1' is absent
            } else {
                hash_search54(t, limit as u64)
            }
        }
    }

    /// `luaH_getn`: a border of the table.
    #[cfg(not(rustynail_lua54))]
    pub fn len(self, heap: &Heap) -> u64 {
        let t = self.as_ptr();
        // SAFETY: T1/T2; indices checked against asize.
        unsafe {
            let asize = (*t).asize;
            if asize > 0 {
                const MAXVICINITY: u32 = 4;
                let mut limit = *lenhint(t);
                if limit == 0 {
                    limit = 1;
                }
                let newhint = |h: u32| -> u64 {
                    *lenhint(t) = h;
                    h as u64
                };
                if arr_empty(t, limit as usize - 1) {
                    let mut i = 0;
                    while i < MAXVICINITY && limit > 1 {
                        limit -= 1;
                        if !arr_empty(t, limit as usize - 1) {
                            return newhint(limit);
                        }
                        i += 1;
                    }
                    return newhint(binsearch(t, 0, limit));
                } else {
                    let mut i = 0;
                    while i < MAXVICINITY && limit < asize {
                        limit += 1;
                        if arr_empty(t, limit as usize - 1) {
                            return newhint(limit - 1);
                        }
                        i += 1;
                    }
                    if arr_empty(t, asize as usize - 1) {
                        return newhint(binsearch(t, limit, asize));
                    }
                }
                *lenhint(t) = asize;
            }
            if isdummy(t) || hashkeyisempty(t, asize as u64 + 1) {
                asize as u64
            } else {
                hash_search(heap.seed, t, asize)
            }
        }
    }

    /// `luaH_next`: the entry after `key` (nil = start). `Ok(None)` at the end of the traversal.
    pub fn next(self, key: &Value) -> Result<Option<(Value, Value)>, TableError> {
        let mut hint = 0u32;
        self.next_hinted(key, &mut hint)
    }

    /// `luaH_next` with a carried traversal index (F1): `*hint` is the `findindex` result of the key the previous call
    /// returned (node position + 1 + `asize`, 0 = none). One compare of the node's key with `key` replaces the rehash and
    /// the chain walk of `findindex`; any mismatch (another table, a rehash, a collected key) falls back to the lookup, so the
    /// result is always that of `luaH_next`. `*hint` is updated to the position of the returned hash entry.
    #[inline]
    pub fn next_hinted(
        self,
        key: &Value,
        hint: &mut u32,
    ) -> Result<Option<(Value, Value)>, TableError> {
        let t = self.as_ptr();
        // SAFETY: T1/T2.
        unsafe {
            let asize = (*t).asize;
            let mut i = 'idx: {
                let h = *hint;
                if h > asize && !key.is_nil() && keyinarray(t, key) == 0 {
                    let j = (h - 1 - asize) as usize;
                    if j < sizenode(t) {
                        let n = gnode(t, j);
                        let (kt, kp) = key.to_parts();
                        if (*n).key_tt == kt && (*n).key.addr() == kp.addr() {
                            break 'idx h;
                        }
                    }
                }
                findindex(t, key, asize)?
            };
            while i < asize {
                if !arr_empty(t, i as usize) {
                    return Ok(Some((Value::int(i as i64 + 1), arr_get(t, i as usize))));
                }
                i += 1;
            }
            let mut j = (i - asize) as usize;
            let size = sizenode(t);
            while j < size {
                let n = gnode(t, j);
                if !nval_empty(n) {
                    *hint = (j as u32) + 1 + asize;
                    return Ok(Some((nkey(n), nval(n))));
                }
                j += 1;
            }
            Ok(None)
        }
    }
}

unsafe fn retpsetcode(t: *const Table, slot: *mut Node) -> i32 {
    if slot.is_null() {
        HNOTFOUND
    } else {
        // SAFETY: `slot` is a node of `t`.
        unsafe { slot.offset_from((*t).node) as i32 + HFIRSTNODE }
    }
}

unsafe fn finishnodeset(t: *const Table, slot: *mut Node, val: &Value) -> i32 {
    // SAFETY: slot null or a node of `t`.
    unsafe {
        if !slot.is_null() && !nval_empty(slot) {
            set_nval(slot, val);
            HOK
        } else {
            retpsetcode(t, slot)
        }
    }
}

unsafe fn binsearch(t: *const Table, mut i: u32, mut j: u32) -> u32 {
    // SAFETY: indices within [1, asize].
    unsafe {
        while j - i > 1 {
            let m = (i + j) / 2;
            if arr_empty(t, m as usize - 1) {
                j = m;
            } else {
                i = m;
            }
        }
    }
    i
}

/// 5.4 `alimit`: the array limit (0 without an array part).
#[cfg(rustynail_lua54)]
#[inline]
unsafe fn alimit(t: *const Table) -> u32 {
    // SAFETY: T1 (the hint slot exists when asize > 0).
    unsafe {
        if (*t).asize == 0 {
            0
        } else {
            *lenhint(t)
        }
    }
}

/// 5.4 `ispow2realasize`.
#[cfg(rustynail_lua54)]
unsafe fn ispow2realasize(t: *const Table) -> bool {
    // SAFETY: valid table.
    unsafe { (*t).flags & BITRAS != 0 || (*t).asize.is_power_of_two() }
}

/// 5.4 `setlimittosize`.
#[cfg(rustynail_lua54)]
unsafe fn setlimittosize(t: *mut Table) {
    // SAFETY: T1.
    unsafe {
        if (*t).asize > 0 {
            *lenhint(t) = (*t).asize;
        }
        (*t).flags &= !BITRAS;
    }
}

/// 5.4 `hash_search` (no randomized probing).
#[cfg(rustynail_lua54)]
unsafe fn hash_search54(t: *const Table, mut j: u64) -> u64 {
    const MAXI: u64 = i64::MAX as u64;
    let mut i;
    if j == 0 {
        j += 1; // the caller ensures 'j + 1' is present
    }
    // SAFETY: valid table.
    unsafe {
        loop {
            i = j; // 'i' is a present index
            if j <= MAXI / 2 {
                j *= 2;
            } else {
                j = MAXI;
                if hashkeyisempty(t, j) {
                    break; // 'j' now is an absent index
                } else {
                    return j; // max integer is a boundary
                }
            }
            if hashkeyisempty(t, j) {
                break;
            }
        }
        while j - i > 1 {
            let m = (i + j) / 2;
            if hashkeyisempty(t, m) {
                j = m;
            } else {
                i = m;
            }
        }
    }
    i
}

#[cfg_attr(rustynail_lua54, allow(dead_code))]
unsafe fn hash_search(seed: u32, t: *const Table, asize: u32) -> u64 {
    const MAXI: u64 = i64::MAX as u64;
    let mut i: u64 = asize as u64 + 1;
    let mut rnd = seed;
    let n = if asize > 0 { ceillog2(asize) } else { 0 };
    let mask: u32 = if n >= 32 { u32::MAX } else { (1u32 << n) - 1 };
    let incr = (rnd & mask) as u64 + 1;
    let mut j: u64 = if incr <= MAXI - i { i + incr } else { i + 1 };
    rnd = if n >= 32 { 0 } else { rnd >> n };
    // SAFETY: valid table.
    unsafe {
        while !hashkeyisempty(t, j) {
            i = j;
            if j < MAXI / 2 {
                j = j * 2 + (rnd & 1) as u64;
                rnd >>= 1;
            } else {
                j = MAXI;
                if hashkeyisempty(t, j) {
                    break;
                } else {
                    return j;
                }
            }
        }
        while j - i > 1 {
            let m = (i + j) / 2;
            if hashkeyisempty(t, m) {
                j = m;
            } else {
                i = m;
            }
        }
    }
    i
}

// ---------------------------------------------------------------------------------------------
// helpers for the collector (same module: they touch private layout)
// ---------------------------------------------------------------------------------------------

/// Layout-level access used by `gc`: iterate hash nodes and array slots.
pub(crate) mod gcaccess {
    use super::*;

    pub unsafe fn asize(t: *const Table) -> u32 {
        // SAFETY: caller passes a valid table.
        unsafe { (*t).asize }
    }
    pub unsafe fn nodes(t: *const Table) -> usize {
        // SAFETY: caller passes a valid table.
        unsafe { sizenode(t) }
    }
    /// 5.4 `traversetable` work: `1 + alimit + 2 * allocsizenode(h)`.
    #[cfg(rustynail_lua54)]
    pub unsafe fn work54(t: *const Table) -> usize {
        // SAFETY: caller passes a valid table; the hint slot exists when `BITRAS` is set (T1).
        unsafe {
            let alimit = if (*t).flags & BITRAS != 0 {
                *lenhint(t) as usize
            } else {
                (*t).asize as usize
            };
            let nodes = if isdummy(t) { 0 } else { sizenode(t) };
            1 + alimit + 2 * nodes
        }
    }
    pub unsafe fn node(t: *const Table, i: usize) -> *mut Node {
        // SAFETY: caller keeps i < nodes(t).
        unsafe { gnode(t, i) }
    }
    pub unsafe fn node_empty(n: *const Node) -> bool {
        // SAFETY: valid node.
        unsafe { nval_empty(n) }
    }
    /// Collectable object in the value of node `n`, or null.
    pub unsafe fn node_val_gc(n: *const Node) -> *mut GcHeader {
        // SAFETY: valid node.
        unsafe {
            if (*n).val_tt & BIT_ISCOLLECTABLE != 0 {
                (*n).val.gc()
            } else {
                std::ptr::null_mut()
            }
        }
    }
    /// Collectable object in the key of node `n`, or null (dead keys are not collectable).
    pub unsafe fn node_key_gc(n: *const Node) -> *mut GcHeader {
        // SAFETY: valid node.
        unsafe {
            if key_is_collectable(n) {
                (*n).key.gc()
            } else {
                std::ptr::null_mut()
            }
        }
    }
    pub unsafe fn set_node_empty(n: *mut Node) {
        // SAFETY: valid node.
        unsafe { (*n).val_tt = LUA_VEMPTY }
    }
    /// `clearkey`: a node with an empty value gets a dead key.
    ///
    /// S4: a collectable key becoming dead changes the node's key tag, so the layout id of `t` (the table `n` belongs to) is
    /// cleared.
    pub unsafe fn clearkey(t: *mut Table, n: *mut Node, weak: bool) {
        // SAFETY: valid node with empty value, of table `t`.
        unsafe {
            if key_is_collectable(n) {
                if !mut_shape(if weak { 8 } else { 4 }) {
                    clear_layout_id(t);
                }
                (*n).key_tt = LUA_TDEADKEY;
            }
        }
    }
    pub unsafe fn arr_gc(t: *const Table, i: usize) -> *mut GcHeader {
        // SAFETY: i < asize.
        unsafe {
            if *arr_tag(t, i) & BIT_ISCOLLECTABLE != 0 {
                (*arr_val(t, i)).gc()
            } else {
                std::ptr::null_mut()
            }
        }
    }
    pub unsafe fn set_arr_empty(t: *const Table, i: usize) {
        // SAFETY: i < asize.
        unsafe {
            *arr_tag(t, i) = LUA_VEMPTY;
            // section 111A-L (`farr`): an emptied slot of a float array holds a NaN
            if BITFARR != 0 {
                *arr_val(t, i).cast::<u64>() = FARR_NAN;
            }
        }
    }
}

const _: () = assert!(std::mem::size_of::<Table>() == 48);
const _: () = assert!(std::mem::size_of::<GcHeader>() == 16);
#[cfg(test)]
mod fastmod_tests {
    use super::fastmod;

    /// `fastmod(n, l) == n % ((2^l - 1) | 1)` for every node-size exponent a table can have: edge values around
    /// each modulus and its multiples, plus random inputs (xorshift, fixed seed).
    #[test]
    fn fastmod_exact() {
        let mut x: u64 = 0x9E3779B97F4A7C15;
        for l in 0..32u8 {
            let d = (((1u64 << l) - 1) | 1) as u32;
            let mut edges = vec![
                0u32,
                1,
                2,
                3,
                u32::MAX,
                u32::MAX - 1,
                i32::MAX as u32,
                i32::MAX as u32 + 1,
            ];
            for m in [1u64, 2, 3, 7, 1000, 65535, 65536] {
                let b = (d as u64).wrapping_mul(m);
                for off in [-1i64, 0, 1] {
                    let v = b as i64 + off;
                    if (0..=u32::MAX as i64).contains(&v) {
                        edges.push(v as u32);
                    }
                }
            }
            for n in edges {
                assert_eq!(fastmod(n, l), n % d, "n={n} l={l}");
            }
            for _ in 0..100_000 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let n = x as u32;
                assert_eq!(fastmod(n, l), n % d, "n={n} l={l}");
                let small = (x >> 40) as u32 % d.saturating_mul(3);
                assert_eq!(fastmod(small, l), small % d, "n={small} l={l}");
            }
        }
    }

    /// Every residue of small moduli, exhaustively.
    #[test]
    fn fastmod_exhaustive_small() {
        for l in 0..12u8 {
            let d = (((1u64 << l) - 1) | 1) as u32;
            for n in 0..(d * 5 + 17) {
                assert_eq!(fastmod(n, l), n % d);
            }
        }
    }
}
