//! Scripts that crashed the trace JIT, run through the stand-alone interpreter (the failures depend on the trace layout and GC pacing of
//! `rnlua`, which the in-process rn-jit harnesses do not reproduce).
use std::process::{Command, Stdio};

/// `bench/awfy/json.lua` on 5.4: the GC-due exit of the inline 1-byte `string.sub` skipped the register reloads behind the call, and the
/// exit restored an inlined callee's function slot from a register holding an integer (segfault from 16 iterations on).
#[cfg(feature = "jit")]
#[test]
fn json_sub_gc_exit_reloads() {
    // the GC pacing depends on the chunk name: a relative one from the script's directory, the same in every checkout
    for n in ["16", "35", "100"] {
        run_json(n);
    }
}

#[cfg(feature = "jit")]
fn run_json(n: &str) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_rnlua"));
    c.current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bench/awfy"));
    c.args(["json.lua", n]).stdin(Stdio::null());
    for (k, _) in std::env::vars() {
        if k.starts_with("RUSTYNAIL_JIT") {
            c.env_remove(k);
        }
    }
    c.env("RUSTYNAIL_SEED", "0");
    let o = c.output().unwrap();
    assert!(
        o.status.success(),
        "{:?}: {}",
        o.status,
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim(),
        "json\t8465\t769\t246452.256000\t3521\t8136"
    );
}

/// The escape loop of `bench/clx/mandelbrot.lua` (`tr/outer_simd.rs`) without exact counting, which no in-process harness runs (they
/// build with `t15_oracle` or set a count budget): a lost loop setup wrote garbage pixels. The output must be the interpreter's.
#[cfg(feature = "jit")]
#[test]
fn mandelbrot_escape_loop_uncounted() {
    let run = |jit: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rnlua"));
        c.current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bench/clx"));
        c.arg("mandelbrot.lua").stdin(Stdio::null());
        for (k, _) in std::env::vars() {
            if k.starts_with("RUSTYNAIL_JIT") {
                c.env_remove(k);
            }
        }
        c.env("RUSTYNAIL_JIT", jit);
        let o = c.output().unwrap();
        assert!(
            o.status.success(),
            "{:?}: {}",
            o.status,
            String::from_utf8_lossy(&o.stderr)
        );
        o.stdout
    };
    let want = run("off");
    assert!(want.starts_with(b"P4\n600 600\n"));
    assert!(
        run("on") == want,
        "the JIT's image differs from the interpreter's"
    );
}
