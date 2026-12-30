//! The direct path for pure integer `for` loops (`tr/pure_loop.rs`): a loop it takes leaves the prototype uncompiled and must
//! compute what the interpreter computes. Own binary: `on` mode with explicit thresholds (process-wide).
#![cfg(all(feature = "jit", feature = "trace", target_arch = "x86_64"))]

use rn_core::state::{LuaState, LUA_MULTRET};
use rn_core::status::Status;
use rn_jit::tr::cache::{TrConfig, TrMode};
use rn_jit::{Config, Mode, Stats};
use std::sync::Once;

fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let cfg = Config {
            mode: Mode::On,
            entry_calls: 3,
            loop_edges: 50,
        };
        // traces stay on: the direct path belongs to the trace compiler (`RUSTYNAIL_JIT_TRACE=off` turns it off)
        assert!(rn_jit::register_with(cfg));
    });
}

fn run(src: &str, mode: Mode) -> (String, Stats) {
    run_with(src, mode, false)
}

fn run_with(src: &str, mode: Mode, trace_off: bool) -> (String, Stats) {
    init();
    let mut st: LuaState = rn_std::new_state_with_libs().expect("state");
    rn_jit::set_mode(&mut st, mode);
    if trace_off {
        rn_jit::set_trace(&mut st, TrConfig::for_mode(TrMode::Off));
    }
    let base = st.top();
    assert_eq!(st.load_buffer(src.as_bytes(), b"=t", None), Status::Ok);
    let func = st.top() - 1;
    assert_eq!(st.pcall(func, LUA_MULTRET, 0), Status::Ok, "{src}");
    let v = st.get(func);
    let out = match v.as_string() {
        Some(s) => String::from_utf8_lossy(s.as_bytes()).into_owned(),
        None => panic!("bad result {v:?} of {src}"),
    };
    st.set_top(base);
    (out, rn_jit::stats(&mut st))
}

/// Runs `src` with the JIT on and off; the two results must agree. Returns the JIT statistics.
fn same(src: &str) -> Stats {
    let (on, stats) = run(src, Mode::On);
    let (off, _) = run(src, Mode::Off);
    assert_eq!(on, off, "{src}");
    stats
}

/// Every operation the direct path accepts, over negative and positive operands.
#[test]
fn direct_loops_compute_what_the_interpreter_computes() {
    const BODIES: &[&str] = &[
        "s = s + i",
        "s = s - i",
        "s = s * i + 1",
        "s = s + (i & 0x5555) + (i | 3) + (i ~ s)",
        "s = s + i * 1000000007",
        "s = (s ~ 0x123456789abcdef) + 100000",
        "s = s + i % 7",
        "s = s + i % 8 + i % 1",
        "s = s + i // 7",
        "s = s + i // 1 + i // 8",
        "s = s + (i >> 3) + (i << 3)",
        "s = s ~ (i >> 70) ~ (i << 70)",
        "local n = i % 140 - 70 s = s ~ (s << n)",
        "local n = i % 140 - 70 s = s ~ (s >> n)",
        "s = s + (-i) + (~i)",
        "local a = i local b = 12 s = s + a + b",
    ];
    for body in BODIES {
        for range in [
            "-500, 1500",
            "1500, -500, -3",
            "math.maxinteger - 2000, math.maxinteger",
            "math.mininteger, math.mininteger + 2000",
        ] {
            let src = format!("local s = 1 for i = {range} do {body} end return tostring(s)");
            let st = same(&src);
            assert_eq!(st.compiled, 0, "not taken by the direct path: {src} {st:?}");
        }
    }
}

/// Trip counts outside the direct path's window go to the compiler; the result is the same either way.
#[test]
fn direct_loops_only_cover_their_trip_count_window() {
    let f = |n: u32| format!("local s = 0 for i = 1, {n} do s = s + i end return tostring(s)");
    for (n, compiled) in [(100, 1), (1_000, 0), (60_000, 0), (200_000, 1)] {
        let st = same(&f(n));
        assert_eq!(st.compiled, compiled, "n={n}: {st:?}");
    }
}

/// Operands that are not integers are left to the interpreter and the compiler.
#[test]
fn direct_loops_refuse_other_operand_types() {
    for k in ["0.5", "'7'"] {
        // (`k` keeps its type: it is read, never written, in the loop)
        let st = same(&format!(
            "local s, k = 0, {k} for i = 1, 1000 do s = s + k end return tostring(s)"
        ));
        assert_eq!(st.compiled, 1, "{k}: {st:?}");
    }
}

/// With traces off the direct path does not run: the loop it would take is compiled like any other.
#[test]
fn trace_off_turns_the_direct_path_off() {
    let src = "local s = 0 for i = 1, 1000 do s = s + i end return tostring(s)";
    let (out, st) = run_with(src, Mode::On, true);
    assert_eq!(out, "500500");
    assert_eq!(st.compiled, 1, "{st:?}");
}
