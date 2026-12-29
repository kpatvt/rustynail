//! Section 157K (`internfast`): the front cache of the string table (rn-core `heap.rs`: `jit_sfc_lookup` / `jit_sfc_note`, entries cleared by
//! `remove_short`) behind the `SUB` helper of the trace compiler. In-process tests of what the cache must keep: an entry answers for its bytes and only for
//! them (length included), it leaves the cache when its string is swept, and a hit is the very string `new_str` finds.
//!
//! Detectors of the mutants `sfc_stale_entry`, `sfc_len_skip` (and, with the program `i157_sub_cache` of `tr_core`, `sfc_hit_no_revive`).
#![cfg(feature = "trace")]
#![allow(clippy::undocumented_unsafe_blocks)] // test harness

use rn_core::state::{LuaState, LUA_MULTRET};
use rn_core::status::Status;

fn state() -> LuaState {
    let st = rn_std::new_state_with_libs().expect("state");
    #[cfg(feature = "tr_mutants")]
    rn_jit::tr::mutants::apply_vm_mutants();
    st
}

fn collect(st: &mut LuaState) {
    let base = st.top();
    assert_eq!(
        st.load_buffer(b"collectgarbage(); collectgarbage()", b"=gc", None),
        Status::Ok
    );
    let f = st.top() - 1;
    assert_eq!(st.pcall(f, LUA_MULTRET, 0), Status::Ok);
    st.set_top(base);
}

/// An entry is found by its bytes, answers with the interned string, and is gone once the string is swept (a stale entry would hand out freed memory).
#[test]
fn sfc_entry_leaves_the_cache_with_its_string() {
    let mut st = state();
    for bytes in [
        &b"ab"[..],
        b"abc",
        b"abcd",
        b"abcdefg",
        b"abcdefgh",
        b"a\0b\0",
    ] {
        let p = st.new_str(bytes).expect("string").as_ptr();
        let heap = st.heap();
        // SAFETY: 2..=8 bytes; `p` is the live interned string of `bytes`.
        unsafe {
            assert!(
                heap.jit_sfc_lookup(bytes).is_null(),
                "{bytes:?}: empty cache"
            );
            heap.jit_sfc_note(bytes, p);
            assert_eq!(heap.jit_sfc_lookup(bytes), p, "{bytes:?}: hit");
        }
    }
    // nothing anchors the strings: the collection sweeps them
    collect(&mut st);
    let heap = st.heap();
    for bytes in [
        &b"ab"[..],
        b"abc",
        b"abcd",
        b"abcdefg",
        b"abcdefgh",
        b"a\0b\0",
    ] {
        // SAFETY: 2..=8 bytes.
        assert!(
            unsafe { heap.jit_sfc_lookup(bytes) }.is_null(),
            "{bytes:?}: the entry of a swept string is gone"
        );
    }
}

/// The key of a 2-byte string equals the key of a 3-byte string `xyy` (and of a 4-byte `xyyy`...), and they share a slot: the cache tells them apart by the
/// length of the entry.
#[test]
fn sfc_length_is_part_of_the_entry() {
    let mut st = state();
    let p = st.new_str(b"abb").expect("string").as_ptr();
    let heap = st.heap();
    // SAFETY: 3 and 2 bytes; `p` is the live string of "abb".
    unsafe {
        heap.jit_sfc_note(b"abb", p);
        assert_eq!(heap.jit_sfc_lookup(b"abb"), p);
        assert!(
            heap.jit_sfc_lookup(b"ab").is_null(),
            "a 2-byte string was answered by the entry of a 3-byte one"
        );
    }
}
