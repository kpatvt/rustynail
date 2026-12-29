//! Section 141C (docs/JIT_TRACE.md): the helpers v3 code calls (LuaJIT `lj_ircall.h`): one descriptor per call id, the C ABI with the
//! arguments in registers (`rdi rsi rdx rcx` / `xmm0 xmm1`) and the result in `rax` / `xmm0`. Each helper does what the old pipeline's helper
//! of the same name does (`tr::asm::{tnew_core, newref_core, setmt_core, calln_core}`), so the semantics match: the allocation helpers
//! refuse (return 0, nothing done) when the interpreter's `check_gc` would step after the same allocation, and the trace exits before the
//! bytecode.

use crate::tr::asm::calln_core;
use crate::tr::interp as ip;
use rn_core::state::Thread;

/// How an argument or the result is passed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// 64-bit integer register.
    Int,
    /// `f64` in an XMM register.
    Fp,
}

/// A call descriptor: the address, whether the thread is passed as the first argument, the kinds of the IR arguments and the result.
#[derive(Clone, Copy, Debug)]
pub struct CallDesc {
    pub addr: fn() -> u64,
    pub th: bool,
    pub nargs: u8,
    pub fp_args: bool,
    pub ret: Kind,
}

macro_rules! fp1 {
    ($name:ident, $which:expr) => {
        extern "C" fn $name(x: f64) -> f64 {
            f64::from_bits(calln_core($which, x.to_bits(), 0))
        }
    };
}
macro_rules! fp2 {
    ($name:ident, $which:expr) => {
        extern "C" fn $name(x: f64, y: f64) -> f64 {
            f64::from_bits(calln_core($which, x.to_bits(), y.to_bits()))
        }
    };
}
fp1!(h_sin, ip::CALLN_SIN);
fp1!(h_cos, ip::CALLN_COS);
fp1!(h_exp, ip::CALLN_EXP);
fp1!(h_log, ip::CALLN_LOG);
fp1!(h_floor, ip::CALLN_FLOOR);
fp2!(h_pow, ip::CALLN_POW);
fp2!(h_fmod, ip::CALLN_FMOD);

/// `luaV_idiv` of a float pair (`floor(a / b)`).
extern "C" fn h_fidiv(x: f64, y: f64) -> f64 {
    f64::from_bits(calln_core(ip::CALLN_FLOOR, (x / y).to_bits(), 0))
}

/// `luaV_mod` (the divisor is guarded non-zero by the trace).
extern "C" fn h_imod(m: i64, n: i64) -> i64 {
    if n == -1 {
        return 0;
    }
    let r = m % n;
    // (MUTANT `v3_imod_sign`: no correction toward the divisor's sign)
    if r != 0 && (r ^ n) < 0 && !crate::tr::mutants::active("v3_imod_sign") {
        r + n
    } else {
        r
    }
}

/// `luaV_idiv` (the divisor is guarded non-zero by the trace).
extern "C" fn h_iidiv(m: i64, n: i64) -> i64 {
    if n == -1 {
        return m.wrapping_neg();
    }
    let q = m / n;
    if (m ^ n) < 0 && m % n != 0 {
        q - 1
    } else {
        q
    }
}

#[inline(always)]
fn state(th: *mut Thread) -> rn_core::state::State {
    // SAFETY: `th` is the live thread pinned in `r12` of the trace that calls.
    unsafe { rn_core::jit_hooks::state_from_thread(th.cast()) }
}

/// `NEWTABLE B C` without the collector step (`tr::asm::tnew_core`): the table or 0.
extern "C" fn h_tnew(th: *mut Thread, b: u64, c: u64) -> u64 {
    let mut st = state(th);
    let t = crate::tr::asm::tnew_core(&mut st, b as u32, c as u32);
    if t == 0 {
        rn_core::jit_hooks::note_alloc_refusal();
    }
    t
}

/// The insertion of an absent short-string key (`tr::asm::newref_core`): the node's address or 0 (nothing done).
extern "C" fn h_newref(th: *mut Thread, t: u64, key: u64) -> u64 {
    let mut st = state(th);
    // SAFETY: the trace passes a live table and a live interned short string.
    unsafe { crate::tr::asm::newref_core(&mut st, t, key) }
}

/// `setmetatable(t, mt)` (`tr::asm::setmt_core`): 1 done, 0 nothing done (the interpreter runs the call).
extern "C" fn h_setmt(th: *mut Thread, t: u64, mt: u64) -> u64 {
    let mut st = state(th);
    // SAFETY: the trace passes a live table and a live table or 0.
    unsafe { crate::tr::asm::setmt_core(&mut st, t, mt) }
}

/// `luaH_getn` of a live table.
extern "C" fn h_tlen(th: *mut Thread, t: u64) -> u64 {
    let mut st = state(th);
    // SAFETY: the trace passes a live table.
    let t = unsafe { rn_core::table::TableRef::from_raw(t as *mut rn_core::table::Table) };
    t.len(st.heap())
}

/// The back barrier of a table store (`luaC_barrierback`): `t` black, the stored value `(tag, payload)`.
extern "C" fn h_tbar(th: *mut Thread, t: u64, payload: u64, tag: u64) -> u64 {
    BAR_CALLS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut st = state(th);
    // SAFETY: `Value` is `repr(C)` `{ tag word, payload }`; the pair is the value the trace stored (a live object).
    let v: rn_core::value::Value =
        unsafe { std::mem::transmute::<[u64; 2], rn_core::value::Value>([tag & 0xFF, payload]) };
    st.heap().barrier_back(t as *mut rn_core::gc::GcHeader, &v);
    0
}

/// The forward barrier of an upvalue store (`luaC_barrier`): `uv` black, the stored value `(tag, payload)`.
extern "C" fn h_ubar(th: *mut Thread, uv: u64, payload: u64, tag: u64) -> u64 {
    BAR_CALLS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut st = state(th);
    // SAFETY: as in `h_tbar`.
    let v: rn_core::value::Value =
        unsafe { std::mem::transmute::<[u64; 2], rn_core::value::Value>([tag & 0xFF, payload]) };
    st.heap().barrier(uv as *mut rn_core::gc::GcHeader, &v);
    0
}

/// Calls of the barrier slow paths (`[0]` tables, `[1]` upvalues): coverage evidence for the `[trace] v3 primary:` line.
/// 142C: the string of a string pointer (its variant from the header's type byte).
#[inline(always)]
fn str_of(s: u64) -> Option<rn_core::string::StrRef> {
    // SAFETY: `s` is a live string the trace holds (a typed value of the trace); its header's type byte is the variant tag.
    let tt = unsafe { *((s as *const u8).add(rn_core::jit_layout::string::TT)) };
    let v: rn_core::value::Value = unsafe {
        std::mem::transmute::<[u64; 2], rn_core::value::Value>([
            u64::from(rn_core::value::ctb(tt)),
            s,
        ])
    };
    v.as_strref()
}

/// 142C: `string.sub(s, i, j)` (the old pipeline's `sub_piece`): the substring, or 0 (a long result, or the collector would step).
extern "C" fn h_strsub(th: *mut Thread, s: u64, i: u64, j: u64) -> u64 {
    let mut st = state(th);
    match str_of(s) {
        Some(sr) => crate::tr::asm::sub_piece(&mut st, sr.get().as_bytes(), 0, [s, i, j]),
        None => 0,
    }
}

/// 142C: `string.byte(s, i)`: the byte + 1, or 0 when `i` is outside the string (no result).
extern "C" fn h_strbyte(s: u64, i: u64) -> u64 {
    let Some(sr) = str_of(s) else {
        return 0;
    };
    let b = sr.get().as_bytes();
    let l = b.len() as i64;
    let i = i as i64;
    let p = if i >= 0 { i } else { l + i + 1 };
    if p >= 1 && p <= l {
        u64::from(b[(p - 1) as usize]) + 1
    } else {
        0
    }
}

/// 142C: `t[key] = v` (the integer key, `table.insert`'s store; the old pipeline's `TSET`): 1 when done, 0 when not (a memory error).
extern "C" fn h_tset(th: *mut Thread, t: u64, key: u64, payload: u64, tag: u64) -> u64 {
    let mut st = state(th);
    let t = unsafe { rn_core::table::TableRef::from_raw(t as *mut rn_core::table::Table) };
    let v: rn_core::value::Value =
        unsafe { std::mem::transmute::<[u64; 2], rn_core::value::Value>([tag & 0xFF, payload]) };
    u64::from(t.set_int(st.heap(), key as i64, &v).is_ok())
}

pub static BAR_CALLS: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

pub const CI_SIN: u16 = 0;
pub const CI_COS: u16 = 1;
pub const CI_EXP: u16 = 2;
pub const CI_LOG: u16 = 3;
pub const CI_FLOOR: u16 = 4;
pub const CI_POW: u16 = 5;
pub const CI_FMOD: u16 = 6;
pub const CI_FIDIV: u16 = 7;
pub const CI_IMOD: u16 = 8;
pub const CI_IIDIV: u16 = 9;
pub const CI_TNEW: u16 = 10;
pub const CI_NEWREF: u16 = 11;
pub const CI_SETMT: u16 = 12;
pub const CI_TLEN: u16 = 13;
pub const CI_TBAR: u16 = 14;
pub const CI_UBAR: u16 = 15;
pub const CI_STRSUB: u16 = 16;
pub const CI_STRBYTE: u16 = 17;
pub const CI_TSET: u16 = 18;

const fn d(addr: fn() -> u64, th: bool, nargs: u8, fp_args: bool, ret: Kind) -> CallDesc {
    CallDesc {
        addr,
        th,
        nargs,
        fp_args,
        ret,
    }
}

/// The descriptors, indexed by call id.
pub static CALLS: [CallDesc; 19] = [
    d(
        || h_sin as *const () as usize as u64,
        false,
        1,
        true,
        Kind::Fp,
    ),
    d(
        || h_cos as *const () as usize as u64,
        false,
        1,
        true,
        Kind::Fp,
    ),
    d(
        || h_exp as *const () as usize as u64,
        false,
        1,
        true,
        Kind::Fp,
    ),
    d(
        || h_log as *const () as usize as u64,
        false,
        1,
        true,
        Kind::Fp,
    ),
    d(
        || h_floor as *const () as usize as u64,
        false,
        1,
        true,
        Kind::Fp,
    ),
    d(
        || h_pow as *const () as usize as u64,
        false,
        2,
        true,
        Kind::Fp,
    ),
    d(
        || h_fmod as *const () as usize as u64,
        false,
        2,
        true,
        Kind::Fp,
    ),
    d(
        || h_fidiv as *const () as usize as u64,
        false,
        2,
        true,
        Kind::Fp,
    ),
    d(
        || h_imod as *const () as usize as u64,
        false,
        2,
        false,
        Kind::Int,
    ),
    d(
        || h_iidiv as *const () as usize as u64,
        false,
        2,
        false,
        Kind::Int,
    ),
    d(
        || h_tnew as *const () as usize as u64,
        true,
        2,
        false,
        Kind::Int,
    ),
    d(
        || h_newref as *const () as usize as u64,
        true,
        2,
        false,
        Kind::Int,
    ),
    d(
        || h_setmt as *const () as usize as u64,
        true,
        2,
        false,
        Kind::Int,
    ),
    d(
        || h_tlen as *const () as usize as u64,
        true,
        1,
        false,
        Kind::Int,
    ),
    d(
        || h_tbar as *const () as usize as u64,
        true,
        3,
        false,
        Kind::Int,
    ),
    d(
        || h_ubar as *const () as usize as u64,
        true,
        3,
        false,
        Kind::Int,
    ),
    d(
        || h_strsub as *const () as usize as u64,
        true,
        3,
        false,
        Kind::Int,
    ),
    d(
        || h_strbyte as *const () as usize as u64,
        false,
        2,
        false,
        Kind::Int,
    ),
    d(
        || h_tset as *const () as usize as u64,
        true,
        4,
        false,
        Kind::Int,
    ),
];
