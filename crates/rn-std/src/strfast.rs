//! BUNDLE-B knob: the Rust string runtime fast paths (and, since section 59, two `table` library ones), each switchable alone.
//!
//! `RUSTYNAIL_STR_FAST` is a bit mask read once per process (decimal or `0x` hex); unset means [`DEFAULT`].
//! Tests force bits with [`set_mask`]. Every piece is semantically transparent (the same results, errors and
//! `collectgarbage("count")` with every bit on or off).
use std::sync::atomic::{AtomicU32, Ordering};

/// S1 `pat1`: direct scan for one-item patterns (and `MaybeUninit` captures are always on: they are not observable).
pub const PAT1: u32 = 1;
/// S2 `fmtc`: cache of parsed `string.format` specifications.
pub const FMTC: u32 = 2;
/// S3 `patc`: compiled pattern cache for general patterns (`pattern/patc.rs`). With `PAT1` the one-item analysis comes
/// from the cached program instead of being redone per call.
pub const PATC: u32 = 4;
/// S4 `copy`: inline small copies/compares in the string heap chain (reserved, see docs/PERF.md).
pub const COPY: u32 = 8;
/// R1 `memfind`: plain substring search 16 start positions at a time, filtered by the needle's first and last bytes (SSE2;
/// docs/STUDY_RUNTIME_GAP.md). The scalar first-byte search runs with the bit off, for needles of one byte and for haystacks
/// with fewer than 16 start positions.
pub const MEMFIND: u32 = 16;

/// M1 `tmovepre` (docs/JIT_TRACE.md section 59): `table.move(a, f, e, 1, b)` into an empty table `b` without a metatable sizes `b`'s array part
/// first when every value of `a[f..e]` is non-nil and in `a`'s array part (`TableRef::move_presize`: the size the element copy would grow to),
/// so that the bulk copy applies.
pub const TMOVEPRE: u32 = 32;
/// R1 `tpop` (docs/JIT_TRACE.md section 59): `table.remove(t)` (one argument) of a table without a metatable: raw border, raw read, raw store
/// of nil, without the generic argument checks.
pub const TPOP: u32 = 64;

/// S6 `gmplus` (docs/JIT_TRACE.md section 64): the `string.gmatch` iterator of a pattern that is exactly `%x+` (one class escape and
/// `+`) scans the class directly, without the pattern matcher's state, start filter, match dispatch and capture protocol.
pub const GMPLUS: u32 = 128;

/// Section 111A-L `caseid` (docs/JIT_TRACE.md): `string.lower` / `string.upper` of a *short* string that has no letter of the other case
/// returns its argument: the result is that interned string anyway, so nothing observable changes (no allocation either way); the copy,
/// the hash and the string-table probe are saved.
pub const CASEID: u32 = 256;

/// 181AP `tconcat`: `table.concat` reads the array part directly, reserves the result buffer once and skips an empty separator.
pub const TCONCAT: u32 = 512;

/// The process default (the one place that decides which pieces are on).
pub const DEFAULT: u32 = FMTC | PAT1 | PATC | MEMFIND | TMOVEPRE | TPOP | GMPLUS | CASEID | TCONCAT;

const UNINIT: u32 = u32::MAX;
static MASK: AtomicU32 = AtomicU32::new(UNINIT);

#[cold]
fn init() -> u32 {
    let m = match rn_core::env_cache::get("RUSTYNAIL_STR_FAST") {
        Some(v) => {
            let v = v.trim();
            match v.strip_prefix("0x") {
                Some(h) => u32::from_str_radix(h, 16).ok(),
                None => v.parse().ok(),
            }
            .unwrap_or(DEFAULT)
        }
        None => DEFAULT,
    };
    // keep the sentinel unreachable
    let m = m & 0xffff;
    let _ = MASK.compare_exchange(UNINIT, m, Ordering::Relaxed, Ordering::Relaxed);
    MASK.load(Ordering::Relaxed)
}

/// The active bit mask.
#[inline(always)]
pub fn mask() -> u32 {
    let m = MASK.load(Ordering::Relaxed);
    if m != UNINIT {
        m
    } else {
        init()
    }
}

/// Is the piece `bit` on?
#[inline(always)]
pub fn on(bit: u32) -> bool {
    mask() & bit != 0
}

/// Force the mask (tests).
pub fn set_mask(m: u32) {
    MASK.store(m & 0xffff, Ordering::Relaxed);
}

/// 210BS: does `s` contain a byte in `LO..=HI` (both below 0x80)? Eight bytes per step (SWAR), no byte loop: the byte-wise
/// `iter().any` loop of the `caseid` scan was a 5-instruction loop whose placement across a 64-byte line boundary (a layout lottery
/// of the PGO link) cost `lib/lower` 20% cycles at equal instructions.
#[inline(always)]
pub fn any_in_range<const LO: u8, const HI: u8>(s: &[u8]) -> bool {
    if s.len() < 16 {
        return s.iter().any(|&b| b.wrapping_sub(LO) <= HI - LO);
    }
    #[cfg(target_arch = "x86_64")]
    {
        any_in_range_sse2::<LO, HI>(s)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        any_in_range_words::<LO, HI>(s)
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[allow(unsafe_code)]
fn any_in_range_sse2<const LO: u8, const HI: u8>(s: &[u8]) -> bool {
    use std::arch::x86_64::{
        __m128i, _mm_add_epi8, _mm_cmpgt_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
    };
    debug_assert!(s.len() >= 16);
    let len = s.len();
    let ptr = s.as_ptr();
    // Map [LO..=HI] to [-128 ..= -128 + (HI - LO)] via wrapping add (0x80 - LO).
    // A byte is in range iff signed(b + (0x80 - LO)) <= signed((HI - LO) ^ 0x80).
    let lo_shift = 0x80u8.wrapping_sub(LO) as i8;
    let hi_bias = ((HI - LO) ^ 0x80) as i8;
    // SAFETY: SSE2 is baseline on x86_64 and `len >= 16` guarantees every load is in bounds.
    unsafe {
        let shift = _mm_set1_epi8(lo_shift);
        let bias = _mm_set1_epi8(hi_bias);
        let mut i = 0usize;
        while i + 16 < len {
            let v = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let shifted = _mm_add_epi8(v, shift);
            if _mm_movemask_epi8(_mm_cmpgt_epi8(shifted, bias)) != 0xffff {
                return true;
            }
            i += 16;
        }
        let v = _mm_loadu_si128(ptr.add(len - 16) as *const __m128i);
        let shifted = _mm_add_epi8(v, shift);
        _mm_movemask_epi8(_mm_cmpgt_epi8(shifted, bias)) != 0xffff
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(never)]
fn any_in_range_words<const LO: u8, const HI: u8>(s: &[u8]) -> bool {
    const ONES: u64 = 0x0101_0101_0101_0101;
    #[inline(always)]
    fn word<const LO: u8, const HI: u8>(x: u64) -> bool {
        let h = x & (0x7f * ONES);
        let ge = h.wrapping_add((0x80 - LO as u64) * ONES);
        let gt = h.wrapping_add((0x80 - HI as u64 - 1) * ONES);
        ge & !gt & !x & (0x80 * ONES) != 0
    }
    let (words, r) = s.as_chunks::<8>();
    for c in words {
        // early exit: `upper` of a lower-case string (the common case) finds a hit in the first word
        if word::<LO, HI>(u64::from_le_bytes(*c)) {
            return true;
        }
    }
    let mut last = [0u8; 8];
    last[..r.len()].copy_from_slice(r);
    word::<LO, HI>(u64::from_le_bytes(last))
}
