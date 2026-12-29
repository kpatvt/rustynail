//! Experimental x86-64 JIT backend (Phase 10, see `docs/JIT_PLAN.md`).
//!
//! Nothing in this crate is used by the interpreter unless the `jit` feature is enabled (plan F1). It is
//! organised as: `arch::x86_64` (instruction encoder, no knowledge of Lua), `mem` (executable memory
//! manager: W^X arenas, probe, code cap), and, with the `jit` feature, the template compiler: `ir` (micro-op
//! IR), `emu` (Rust emulator of the IR, runnable under Miri), `x86` (IR backend and entry thunk), `lower`
//! (bytecode -> IR templates) and `rt` (runtime: configuration, per-state arena, entry, registration).
//!
//! All `unsafe` in this crate is confined to `mem` (executable memory), `rt` (calling generated code) and
//! the emulator's raw memory accesses; the encoder is safe code operating on `Vec<u8>`.
// Internal-only crate (nothing is published, the facade re-exports a small surface): the JIT's constants, phase counters and
// IR fields are documented where they are defined or by their names, and the unsafe blocks of the trace compiler share the
// crate-level contract above (as in rn-capi).
// Rustdoc: the internal docs link to private helpers by name (useful in the source, nothing to render for them).
// (the float-array bit `BITFARR` is 0 without the `farr` feature: the tests on it fold away)
#![allow(clippy::bad_bit_mask)]
#![allow(
    missing_docs,
    clippy::undocumented_unsafe_blocks,
    rustdoc::private_intra_doc_links,
    rustdoc::broken_intra_doc_links
)]

pub mod arch;
#[cfg(feature = "jit")]
pub mod benc;
#[cfg(feature = "jit")]
#[doc(hidden)]
pub mod fx;
pub mod mem;

#[cfg(feature = "jit")]
pub mod emu;
#[cfg(feature = "jit")]
pub mod ir;
#[cfg(feature = "jit")]
pub mod live;
#[cfg(feature = "jit")]
pub mod lower;
#[cfg(feature = "jit")]
pub mod rt;
#[cfg(feature = "jit")]
pub mod t15;
#[cfg(feature = "jit")]
mod templates_alloc;
#[cfg(feature = "jit")]
mod templates_arith;
#[cfg(feature = "jit")]
mod templates_ctor;
#[cfg(feature = "jit")]
mod templates_loops;
#[cfg(feature = "jit")]
mod templates_table;
#[cfg(feature = "trace")]
pub mod tr;
#[cfg(feature = "trace")]
pub mod tr3;
#[cfg(feature = "jit")]
pub mod x86;

#[cfg(feature = "jit")]
pub use rt::{
    available, register, register_with, register_with_trace_pinned_off, set_code_cap,
    set_count_budget, set_mode, set_t15, stats, Config, Mode, Stats,
};
#[cfg(feature = "trace")]
pub use rt::{set_trace, set_trace_enabled};

/// Section 76.10: mutant `htramp_swap_args` (the helper trampoline of tier 1 exchanges thread and `ci`).
#[inline(always)]
pub(crate) fn tr_mut_htramp_swap() -> bool {
    #[cfg(feature = "trace")]
    return crate::tr::mutants::active("htramp_swap_args");
    #[cfg(not(feature = "trace"))]
    false
}

/// Section 113D: mutant `be2_link_fix_base` (the linker of a directly encoded trace does not rebase the references of a forward piece).
#[inline]
pub(crate) fn tr_mut_be2_link_fix_base() -> bool {
    #[cfg(feature = "trace")]
    return crate::tr::mutants::active("be2_link_fix_base");
    #[cfg(not(feature = "trace"))]
    false
}

/// Section 132F (`RUSTYNAIL_JIT_ENC`, bits; default [`ENC_DEFAULT`]): encoding choices of both encoders (`x86::emit_ex` and `benc`, which
/// stay byte-identical). Bit 0: `cmp r, 0` is encoded `test r, r`. Bit 1: tier-1 branches that fit are relaxed to `rel8`
/// (`x86::with_tier1`).
/// Section 139: read from the environment only with the `jit-knobs` feature (137K: the shipped build has no run-time knobs).
#[cfg(not(feature = "jit-knobs"))]
#[inline(always)]
pub fn enc_bits() -> u32 {
    ENC_DEFAULT
}

/// [`enc_bits`] with the `jit-knobs` feature: `RUSTYNAIL_JIT_ENC`, default [`ENC_DEFAULT`].
#[cfg(feature = "jit-knobs")]
pub fn enc_bits() -> u32 {
    static B: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *B.get_or_init(|| {
        rn_core::env_cache::get("RUSTYNAIL_JIT_ENC")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(ENC_DEFAULT)
    })
}

/// Section 132F: the default of [`enc_bits`].
pub const ENC_DEFAULT: u32 = 1;

/// Section 132F (`enc_bits` bit 0): `cmp r, 0` -> `test r, r`.
#[inline]
pub(crate) fn cmp0_test() -> bool {
    enc_bits() & 1 != 0
}

/// Section 132F: mutant `cmp0_test_reg` (the direct encoder tests the register against `rax` instead of itself).
#[inline]
pub(crate) fn tr_mut_cmp0_test_reg() -> bool {
    #[cfg(feature = "trace")]
    return crate::tr::mutants::active("cmp0_test_reg");
    #[cfg(not(feature = "trace"))]
    false
}

/// Section 115D: mutant `benc_imm8_wide` (the direct encoder's writer gives an ALU immediate that fits a byte four bytes).
#[inline]
pub(crate) fn tr_mut_benc_imm8_wide() -> bool {
    #[cfg(feature = "trace")]
    return crate::tr::mutants::active("benc_imm8_wide");
    #[cfg(not(feature = "trace"))]
    false
}

/// Section 113D: mutant `be2_enc_disp32` (the direct encoder writes a displacement that fits a byte in four).
#[inline]
pub(crate) fn tr_mut_be2_enc_disp32() -> bool {
    #[cfg(feature = "trace")]
    return crate::tr::mutants::active("be2_enc_disp32");
    #[cfg(not(feature = "trace"))]
    false
}

/// Section 113D: a mutant of the micro-op encoder is active (`enc2_label_shift`): the paths that replace that encoder (`be2`) stand back, so that
/// the mutant's code runs and stays detectable.
#[inline]
pub(crate) fn tr_mut_old_encoder() -> bool {
    #[cfg(feature = "trace")]
    return crate::tr::mutants::active("enc2_label_shift");
    #[cfg(not(feature = "trace"))]
    false
}

/// Section 112: mutant `enc2_label_shift` (a label reference of the micro-op encoder names the next label).
#[inline(always)]
pub(crate) fn tr_mut_enc2_label_shift() -> bool {
    #[cfg(feature = "trace")]
    return crate::tr::mutants::active("enc2_label_shift");
    #[cfg(not(feature = "trace"))]
    false
}

/// Section 121D: a named test-only mutant (always false without the `tr_mutants` feature).
#[inline(always)]
pub(crate) fn tr_mut_active(name: &str) -> bool {
    #[cfg(feature = "trace")]
    return crate::tr::mutants::active(name);
    #[cfg(not(feature = "trace"))]
    {
        let _ = name;
        false
    }
}

/// Section 76.10: mutant `chain_end_nil` (the rolled `__index` chain of tier 1 answers nil when it runs out of levels).
#[inline(always)]
pub(crate) fn tr_mut_chain_end_nil() -> bool {
    #[cfg(feature = "trace")]
    return crate::tr::mutants::active("chain_end_nil");
    #[cfg(not(feature = "trace"))]
    false
}

/// Section 193BB: `RUSTYNAIL_JIT_DUMP`, read once (the compiles asked for it, each time: a `getenv` scans the whole environment).
pub(crate) fn dump_dir() -> Option<&'static str> {
    static D: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    D.get_or_init(|| std::env::var("RUSTYNAIL_JIT_DUMP").ok())
        .as_deref()
}

/// Section 193BB: is `RUSTYNAIL_JIT_T1SIZE` set (read once)?
pub(crate) fn t1size_on() -> bool {
    static D: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *D.get_or_init(|| std::env::var_os("RUSTYNAIL_JIT_T1SIZE").is_some())
}
