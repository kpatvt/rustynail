//! Section 138P (docs/JIT_TRACE.md): a compile core in LuaJIT's architecture, built as a falsifiable prototype beside the
//! trace compiler of `tr` (knob `RUSTYNAIL_JIT_V3=1`, default off).
//!
//! The layout follows LuaJIT one structure at a time (138P.0 maps each one):
//!
//! * [`ir`]: 8-byte instructions (`op1`, `op2` 16-bit biased refs, type, opcode, `prev`) in one array indexed by the ref,
//!   constants below [`ir::BIAS`] growing down, instructions above it growing up, a CSE chain head per opcode, 64-bit constant
//!   payloads in a side array; arenas allocated once and reused by every compile.
//! * [`fold`]: the emission path: the fold rules dispatched by opcode and operand opcodes, forwarding of loads by a walk of the
//!   store chain bounded by the address operand (`lj_opt_mem.c`), CSE by a walk of the opcode's chain bounded by the operands.
//! * [`snap`]: snapshots as packed `u32` entries in one map, the merge rule of `lj_snap_add`.
//!
//! The hot paths use no `Vec` growth, `Option`, `Result`, `HashMap` or closures; indexing of the fixed arrays is unchecked
//! in release builds and asserted in debug builds ([`ix!`], [`ixm!`]).

/// Unchecked read of `$a[$i]` (a slice or boxed slice of `Copy` values): bounds asserted in debug builds only.
#[macro_export]
#[doc(hidden)]
macro_rules! tr3_ix {
    ($a:expr, $i:expr) => {{
        let i = $i as usize;
        let a = &$a;
        debug_assert!(i < a.len(), "tr3 index {} out of {}", i, a.len());
        // SAFETY: the callers keep `i` below the fixed capacity (checked in debug builds above).
        unsafe { *a.get_unchecked(i) }
    }};
}

/// Unchecked mutable reference to `$a[$i]`: bounds asserted in debug builds only.
#[macro_export]
#[doc(hidden)]
macro_rules! tr3_ixm {
    ($a:expr, $i:expr) => {{
        let i = $i as usize;
        let a = &mut $a;
        debug_assert!(i < a.len(), "tr3 index {} out of {}", i, a.len());
        // SAFETY: the callers keep `i` below the fixed capacity (checked in debug builds above).
        unsafe { a.get_unchecked_mut(i) }
    }};
}

pub use crate::tr3_ix as ix;
pub use crate::tr3_ixm as ixm;

pub mod asm;
pub mod call;
pub mod fold;
pub mod ir;
pub mod loop_;
pub mod rec;
pub mod snap;
