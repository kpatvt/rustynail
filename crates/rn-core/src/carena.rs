//! Section 76.4 (`carena`, docs/JIT_TRACE.md section 76.4): the compile arena. While a JIT compile runs (a recorder step and the trace
//! pipeline it may start, a tier-1 compile, a deferred exit stub: [`enter`] / [`leave`]) and the arena is switched on ([`set_enabled`]),
//! the process allocator ([`CArena`], registered by `rnlua` and by the `tr_core` test binary) serves the small allocations of that thread
//! from 16 KiB chunks of one reserved address range by bumping a pointer, and frees by counting: every chunk counts its live blocks, and a
//! chunk whose count drops to zero is recycled (a per-thread free list). A `realloc` of the newest block of the current chunk grows or
//! shrinks in place (the common `Vec` growth). Everything else (the arena off, outside a compile, blocks over [`MAX_BLOCK`], the range used
//! up) goes to the system allocator; a free decides by address range, so a block may be freed in any mode and on any thread.
//!
//! The arena changes no result: it only decides where the bytes of a block live. Blocks of a compile that outlive it (installed trace
//! descriptors, recorder state between steps) keep their chunk alive until they are freed.
//!
//! `unsafe` is allowed in this module; every block carries a `// SAFETY:` comment.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

/// Bytes of one chunk (a power of two, aligned: a block's chunk is its address rounded down).
pub const CHUNK: usize = 16 * 1024;
/// Bytes of the reserved range (one system block; its pages are committed when first touched).
pub const RANGE: usize = 256 << 20;
/// Largest block served by the arena.
pub const MAX_BLOCK: usize = 2 * 1024;
/// Bytes at the start of a chunk: the chunk header.
const HDR: usize = 64;

static ENABLED: AtomicBool = AtomicBool::new(false);
/// Nesting depth of compiles (section 76.8: process-wide, so that the allocator's fast path is one load of [`ACT`] and no thread-local).
static DEPTH: AtomicU32 = AtomicU32::new(0);
/// The arena serves allocations now (on, inside a compile): set by [`enter`] / [`leave`]. A thread that allocates while another thread
/// compiles takes its blocks from its own chunks (chunks are per thread), which is as correct as from the system allocator.
static ACT: AtomicBool = AtomicBool::new(false);
static BASE: AtomicUsize = AtomicUsize::new(0);
/// The next never-used chunk of the range (offset).
static FRESH: AtomicUsize = AtomicUsize::new(0);
/// Statistics: chunks recycled.
static RECYCLED: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "jit_trace_mut")]
static MUT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Test-only mutants of the compile arena (feature `jit_trace_mut`), a bit mask: `1` `carena_recycle_live` (a chunk is recycled while one block
/// of it is still live), `2` `carena_grow_any` (`realloc` grows any block of the current chunk in place, not only the newest).
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_carena(bits: u8) {
    MUT.store(bits, Ordering::Relaxed);
}

#[inline(always)]
fn mutant(bit: u8) -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT.load(Ordering::Relaxed) & bit != 0;
    #[cfg(not(feature = "jit_trace_mut"))]
    {
        let _ = bit;
        false
    }
}

/// The header of a chunk. Only its owner thread allocates from a chunk, so the owner counts the blocks handed out and the blocks it freed itself
/// in `live` (plain memory, owner thread only); a block freed by another thread is counted in `remote`. The chunk is empty when `live == remote`,
/// which only the owner tests (a remote free that empties a chunk leaves it unused: a leak of one chunk, never reached in `rnlua`).
#[repr(C)]
struct Chunk {
    /// The owner thread (the address of its [`MARK`]).
    owner: usize,
    /// Blocks handed out minus blocks the owner freed, plus one while it is the current chunk of its owner.
    live: Cell<u32>,
    /// Blocks of the chunk freed by other threads.
    remote: AtomicU32,
    /// The next chunk of the owner's free list (0 = none), owner thread only.
    next: usize,
}

#[derive(Clone, Copy)]
struct TlsState {
    /// The current chunk of this thread (address, 0 = none).
    cur: usize,
    /// Bump pointer within `cur`.
    top: usize,
    /// Newest block in `cur` (for in-place growth/free, 0 = none).
    last: usize,
    /// Recycled chunks of this thread (a list through `Chunk::next`).
    free: usize,
    /// Cached identity of this thread (`MARK` address, 0 = uninitialised).
    owner: usize,
    /// Blocks served on this thread.
    served: usize,
    /// Allocation events inside compiles not served as fresh arena blocks.
    other: usize,
}

impl TlsState {
    const fn empty() -> TlsState {
        TlsState {
            cur: 0,
            top: 0,
            last: 0,
            free: 0,
            owner: 0,
            served: 0,
            other: 0,
        }
    }
}

thread_local! {
    /// Single TLS slot combining chunk state and stats so `bump`/`dealloc`/`realloc` do one TLS lookup instead of four.
    static TLS: Cell<TlsState> = const { Cell::new(TlsState::empty()) };
    /// This thread's identity (its address).
    static MARK: u8 = const { 0 };
}

/// Section 112: the allocation events of this thread inside compiles so far: blocks served by the arena + blocks over [`MAX_BLOCK`] taken from
/// the system allocator + reallocations (the per-phase allocation counts of `RUSTYNAIL_JIT_PHASECTR=1`).
pub fn alloc_events() -> usize {
    TLS.with(|s| {
        let st = s.get();
        st.served + st.other
    })
}

/// Switches the arena on or off for the allocations from now on (the knob `carena`). The first switch-on reserves the range.
pub fn set_enabled(on: bool) {
    if on && BASE.load(Ordering::Acquire) == 0 {
        // one aligned system block for the whole range: the system allocator maps it (pages are committed when touched) and never returns
        // another block inside it while it is live (it is never freed)
        let Ok(l) = Layout::from_size_align(RANGE, CHUNK) else {
            return;
        };
        // SAFETY: a non-zero size; the result is checked.
        let p = unsafe { System.alloc(l) } as usize;
        if p == 0 {
            return;
        }
        if BASE
            .compare_exchange(0, p, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // another thread reserved it first
            // SAFETY: our own block with this layout, unused.
            unsafe { System.dealloc(p as *mut u8, l) };
        }
    }
    ENABLED.store(on && BASE.load(Ordering::Acquire) != 0, Ordering::Release);
}

/// Is the arena switched on?
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// A compile starts on this thread.
#[inline]
pub fn enter() {
    // (a plain load and store, not an atomic add: `enter` / `leave` run once per recorded bytecode; concurrent compiles on several threads
    // may lose a count, which only decides whether the arena serves, never whether a block is valid)
    let n = DEPTH.load(Ordering::Relaxed).wrapping_add(1);
    DEPTH.store(n, Ordering::Relaxed);
    ACT.store(n != 0 && ENABLED.load(Ordering::Relaxed), Ordering::Relaxed);
}

/// The compile of the matching [`enter`] ends.
#[inline]
pub fn leave() {
    let n = DEPTH.load(Ordering::Relaxed).saturating_sub(1);
    DEPTH.store(n, Ordering::Relaxed);
    ACT.store(n != 0 && ENABLED.load(Ordering::Relaxed), Ordering::Relaxed);
}

/// Blocks served by the arena on this thread / chunks recycled / chunks of the range ever taken (statistics).
pub fn stats() -> (usize, usize, usize) {
    (
        TLS.with(|s| s.get().served),
        RECYCLED.load(Ordering::Relaxed),
        FRESH.load(Ordering::Relaxed) / CHUNK,
    )
}

#[inline]
fn in_range(p: usize) -> bool {
    let b = BASE.load(Ordering::Relaxed);
    b != 0 && p.wrapping_sub(b) < RANGE
}

#[inline]
fn mark() -> usize {
    MARK.with(|m| m as *const u8 as usize)
}

/// Does this thread allocate from the arena now?
#[inline]
fn active() -> bool {
    ACT.load(Ordering::Relaxed)
}

/// Drops one live count of the chunk at `c`: on its owner thread the last one recycles it onto the owner's free list, on another thread it is
/// counted in `remote` (see [`Chunk`]).
///
/// # Safety
/// `c` is the address of a chunk of the range whose count includes the one dropped here.
unsafe fn unref(c: usize, owner: usize) {
    // SAFETY: `c` is a chunk of the range, its header was written when it was taken (caller contract).
    let h = unsafe { &*(c as *const Chunk) };
    let me = if owner != 0 { owner } else { mark() };
    if h.owner != me {
        h.remote.fetch_add(1, Ordering::AcqRel);
        return;
    }
    // (owner thread: `live` and `next` are ours)
    let n = h.live.get() - 1;
    h.live.set(n);
    let remote = h.remote.load(Ordering::Acquire);
    if n == remote || (mutant(1) && n == remote + 1) {
        RECYCLED.fetch_add(1, Ordering::Relaxed);
        TLS.with(|s| {
            let mut st = s.get();
            // SAFETY: the chunk has no live block and is not current: its owner may rewrite its header.
            unsafe { (*(c as *mut Chunk)).next = st.free };
            st.free = c;
            s.set(st);
        });
    }
}

/// A new current chunk for this thread, or `None` when the range is used up.
fn new_chunk() -> Option<usize> {
    let (c, owner) = TLS.with(|s| {
        let mut st = s.get();
        let c = st.free;
        if c != 0 {
            // SAFETY: a recycled chunk of this thread: its header is ours.
            st.free = unsafe { (*(c as *const Chunk)).next };
        }
        if st.owner == 0 {
            st.owner = mark();
        }
        s.set(st);
        (c, st.owner)
    });
    let c = if c != 0 {
        c
    } else {
        let off = FRESH.fetch_add(CHUNK, Ordering::Relaxed);
        if off + CHUNK > RANGE {
            return None;
        }
        BASE.load(Ordering::Relaxed) + off
    };
    // SAFETY: the chunk is unused (fresh, or recycled with no live block); the range is mapped read-write.
    unsafe {
        (c as *mut Chunk).write(Chunk {
            owner,
            live: Cell::new(1),
            remote: AtomicU32::new(0),
            next: 0,
        })
    };
    Some(c)
}

/// Bump allocation from this thread's current chunk (the arena active), or null (too big, range used up).
#[inline(always)]
fn bump(layout: Layout) -> *mut u8 {
    let size = layout.size().max(1);
    let align = layout.align().max(16);
    if size > MAX_BLOCK || align > 4096 {
        return std::ptr::null_mut();
    }
    TLS.with(|s| {
        let mut st = s.get();
        loop {
            let c = st.cur;
            if c != 0 {
                let p = (st.top + align - 1) & !(align - 1);
                if p + size <= c + CHUNK {
                    st.top = p + size;
                    st.last = p;
                    st.served += 1;
                    s.set(st);
                    // SAFETY: `c` is the current chunk of this thread, its header is live; `live` is the owner's.
                    let h = unsafe { &*(c as *const Chunk) };
                    h.live.set(h.live.get() + 1);
                    return p as *mut u8;
                }
                // retire the current chunk (drop its "current" count)
                let owner = st.owner;
                st.cur = 0;
                st.last = 0;
                s.set(st);
                // SAFETY: the current chunk holds the "current" count.
                unsafe { unref(c, owner) };
            }
            let c = match new_chunk() {
                Some(n) => n,
                None => return std::ptr::null_mut(),
            };
            st = s.get();
            st.cur = c;
            st.top = c + HDR;
        }
    })
}

/// The process allocator with the compile arena (see the module documentation).
pub struct CArena;

// SAFETY: blocks come either from `System` (and go back to it: decided by address range, and `System` never returns a block inside the reserved
// range, a live system block of its own) or from a chunk of the range, aligned and sized as the layout asks and disjoint from every other live
// block: the bump pointer only advances within a chunk (it moves back only over the newest block when that block is freed), a block grows in
// place only when it is the newest one of the chunk, and a chunk is reused only after its live count, which counts every block handed out from
// it, dropped to zero.
unsafe impl GlobalAlloc for CArena {
    // (section 100.3: only the mode / range tests are inlined at the allocation sites; the arena paths are out of line. Inlined whole, the
    // allocator grew `rnlua` by 780 KB (every `Vec` growth site of the program carried a bump allocator) and changed the inlining of the
    // compiler and the interpreter around it: `load_small` +3 % instructions and +10 % cycles against the global allocator alone.)
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if active() {
            return arena_alloc(layout);
        }
        // SAFETY: forwarded with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if active() {
            // SAFETY: forwarded with the caller's layout.
            return unsafe { arena_alloc_zeroed(layout) };
        }
        // SAFETY: forwarded with the caller's layout (section 76.8: `calloc`, which skips zeroing fresh pages; the default method of the trait
        // would `malloc` and clear every byte).
        unsafe { System.alloc_zeroed(layout) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if in_range(ptr as usize) {
            // SAFETY: a block of the range.
            unsafe { arena_dealloc(ptr as usize) };
            return;
        }
        // SAFETY: not an arena block: it came from `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if in_range(ptr as usize) {
            // SAFETY: a block of the range, the caller's layout.
            return unsafe { arena_realloc(ptr, layout, new_size) };
        }
        // (a system block growing inside a compile stays a system block: no copy into the arena)
        // SAFETY: a system block with this layout.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// [`CArena::alloc`] with the arena active.
#[inline(never)]
fn arena_alloc(layout: Layout) -> *mut u8 {
    let p = bump(layout);
    if !p.is_null() {
        return p;
    }
    TLS.with(|s| {
        let mut st = s.get();
        st.other += 1;
        s.set(st);
    });
    // SAFETY: forwarded with the caller's layout.
    unsafe { System.alloc(layout) }
}

/// [`CArena::alloc_zeroed`] with the arena active.
///
/// # Safety
/// As [`GlobalAlloc::alloc_zeroed`].
#[inline(never)]
unsafe fn arena_alloc_zeroed(layout: Layout) -> *mut u8 {
    let p = bump(layout);
    if !p.is_null() {
        // SAFETY: a fresh block of `layout.size()` bytes (a recycled chunk holds old bytes).
        unsafe { std::ptr::write_bytes(p, 0, layout.size()) };
        return p;
    }
    TLS.with(|s| {
        let mut st = s.get();
        st.other += 1;
        s.set(st);
    });
    // SAFETY: forwarded with the caller's layout.
    unsafe { System.alloc_zeroed(layout) }
}

/// [`CArena::dealloc`] of a block of the range.
///
/// # Safety
/// `p` is a live block of the range, freed once.
#[inline(never)]
unsafe fn arena_dealloc(p: usize) {
    let (lifo, owner) = TLS.with(|s| {
        let mut st = s.get();
        if st.last == p {
            // the newest block of this thread's current chunk: give its bytes back to the bump pointer;
            // `st.cur` holds the "current" count, so the chunk cannot reach zero live blocks here.
            st.top = p;
            st.last = 0;
            s.set(st);
            (true, st.owner)
        } else {
            (false, st.owner)
        }
    });
    let c = p & !(CHUNK - 1);
    if lifo {
        // SAFETY: `p` is the newest block of this thread's current chunk `c` (`owner` is this thread, live >= 2).
        let h = unsafe { &*(c as *const Chunk) };
        h.live.set(h.live.get() - 1);
        return;
    }
    // SAFETY: a block of the range: its chunk's count includes it.
    unsafe { unref(c, owner) };
}

/// [`CArena::realloc`] of a block of the range.
///
/// # Safety
/// As [`GlobalAlloc::realloc`], `ptr` a block of the range.
#[inline(never)]
unsafe fn arena_realloc(ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    let p = ptr as usize;
    // in place: the newest block of this thread's current chunk, if the new size fits the chunk
    let grown = TLS.with(|s| {
        let mut st = s.get();
        let c = st.cur;
        if (st.last == p || (mutant(2) && c == p & !(CHUNK - 1) && c != 0))
            && p + new_size <= c + CHUNK
            && new_size <= MAX_BLOCK
        {
            st.top = p + new_size.max(1);
            st.last = p;
            st.other += 1;
            s.set(st);
            true
        } else {
            false
        }
    });
    if grown {
        return ptr;
    }
    // SAFETY: a valid layout (the caller guarantees `new_size` rounded to this alignment does not overflow).
    let nl = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
    // SAFETY: as `alloc`.
    let q = unsafe { CArena.alloc(nl) };
    if !q.is_null() {
        // SAFETY: both blocks are live and disjoint, each at least `min(old, new)` bytes.
        unsafe { std::ptr::copy_nonoverlapping(ptr, q, layout.size().min(new_size)) };
        // SAFETY: the old block, freed once.
        unsafe { CArena.dealloc(ptr, layout) };
    }
    q
}
