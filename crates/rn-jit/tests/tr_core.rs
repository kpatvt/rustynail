#![allow(clippy::undocumented_unsafe_blocks)] // test harness: the raw accesses are on buffers the test just built

//! J5 PI: the trace compiler end to end through the REAL pipeline (`rn_jit::tr::install_driver`: recorder -> passes ->
//! register allocation -> exits -> assembler -> install), on live programs (docs/JIT_TRACE.md 9.3 subset, 9.5).
//!
//! Every job runs in a child process (this binary re-executed with `TR_CORE_JOB=<spec>`), so crashes, `RLIMIT_AS`, the
//! GC-stress / stack-move environment and the per-process hooks are contained. A job is one program (`tests/tr_core/
//! progs.rs`) in one mode; the parent compares the child's captured output (`print` / `io.write`, the final status and
//! error message with traceback) with the interpreter run (JIT off) and reads the trace statistics the child prints at
//! state close (`RUSTYNAIL_JIT_VERBOSE=1` summary).
//!
//! Matrix: modes {always, on (hot 2,2), on (default thresholds, JIT `on`), trace off}, count budgets {none, 3, 17, 200},
//! options (`-fold -cse`, `-loop`, `+exitstorm=1,2,7,61`, `+randra=1,2,3,7`, `+membudget`, `+tracemove`, `+verify`,
//! `+emurun`, `+emuverify`), GC stress 1 and 2, `RUSTYNAIL_JIT_STRESS=stackmove`, trace limits, a tiny code cap. With
//! feature `t15_oracle` the instruction-count identity of 9.5 (`fetches(off) == fetches(run) + Stats::insns(run)`).
//!
//! Run: `systemd-run --user --scope -q -p MemoryMax=8G -p MemorySwapMax=0 timeout 900 cargo test -p rn-jit --features
//! trace --test tr_core -- --nocapture </dev/null` (`TR_CORE_ONLY=<substr>` selects programs, `TR_CORE_V=1` prints
//! every job's statistics).
#![cfg(feature = "trace")]

/// Section 76.4 (`carena`): the jobs run with the process allocator of `rnlua` (the compile arena; on by default, `carena=0` switches it off).
#[global_allocator]
static GLOBAL: rn_core::carena::CArena = rn_core::carena::CArena;

#[path = "tr_core/a1_progs.rs"]
mod a1_progs;
#[path = "tr_core/h1_progs.rs"]
mod h1_progs;
#[path = "tr_core/h2_progs.rs"]
mod h2_progs;
#[path = "tr_core/k4_progs.rs"]
mod k4_progs;
#[path = "tr_core/n1_progs.rs"]
mod n1_progs;
#[path = "tr_core/nr_progs.rs"]
mod nr_progs;
#[path = "tr_core/progs.rs"]
mod progs;
#[path = "tr_core/r1_progs.rs"]
mod r1_progs;
#[path = "tr_core/s4_progs.rs"]
mod s4_progs;
#[path = "tr_core/s50_progs.rs"]
mod s50_progs;
#[path = "tr_core/s51_progs.rs"]
mod s51_progs;
#[path = "tr_core/s52_progs.rs"]
mod s52_progs;
#[path = "tr_core/s59_progs.rs"]
mod s59_progs;
#[path = "tr_core/s60_progs.rs"]
mod s60_progs;
#[path = "tr_core/s64_progs.rs"]
mod s64_progs;
#[path = "tr_core/s68_progs.rs"]
mod s68_progs;
#[path = "tr_core/s76_progs.rs"]
mod s76_progs;
#[path = "tr_core/s77_progs.rs"]
mod s77_progs;
#[path = "tr_core/s87_progs.rs"]
mod s87_progs;
#[path = "tr_core/s92_progs.rs"]
mod s92_progs;
#[path = "tr_core/sink_progs.rs"]
mod sink_progs;
#[path = "tr_core/surv_progs.rs"]
mod surv_progs;
#[path = "tr_core/t5_progs.rs"]
mod t5_progs;
#[path = "tr_core/t7_progs.rs"]
mod t7_progs;

use a1_progs::{A1_PROGS, G1_SLOW};
use h1_progs::H1_PROGS;
use h2_progs::H2_PROGS;
use k4_progs::K4_PROGS;
use n1_progs::N1_PROGS;
use nr_progs::NR_PROGS;
use progs::{Prog, PROGS, Y_PROGS};
use r1_progs::R1_PROGS;
use rn_core::state::{LuaState, LUA_MULTRET};
use rn_core::status::Status;
use rn_jit::tr::cache::{TrConfig, TrLimits, TrMode};
use rn_jit::tr::TraceOpts;
use rn_jit::{Config, Mode};
use s4_progs::S4_PROGS;
use s50_progs::S50_PROGS;
use s51_progs::S51_PROGS;
use s52_progs::S52_PROGS;
use s59_progs::S59_PROGS;
use s60_progs::S60_PROGS;
use s64_progs::S64_PROGS;
use s68_progs::S68_PROGS;
use s76_progs::S76_PROGS;
use s77_progs::S77_PROGS;
use s87_progs::S87_PROGS;
use s92_progs::S92_PROGS;
use sink_progs::SINK_PROGS;
use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use t5_progs::T5_PROGS;
use t7_progs::T7_PROGS;

const BEGIN: &str = "<<<TR-CORE-BEGIN>>>";
const END: &str = "<<<TR-CORE-END>>>";

/// Lua prelude of every run: captured `print` / `io.write`.
const PRELUDE: &str = "local __b = {} \
 print = function(...) local n = select('#', ...) for i = 1, n do __b[#__b+1] = tostring((select(i, ...))) if i < n then __b[#__b+1] = '\\t' end end __b[#__b+1] = '\\n' end \
 io.write = function(...) for i = 1, select('#', ...) do __b[#__b+1] = tostring((select(i, ...))) end end \
 function __result() return table.concat(__b) end ";

// ---- the child ------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Job {
    prog: String,
    /// `off` (JIT off), `t1` (JIT always, trace off), `always`, `on2` (on, hot 2,2), `on` (JIT on, defaults).
    trace: String,
    opts: String,
    budget: Option<i32>,
    limits: String,
    code_cap: Option<usize>,
    /// Environment of the child: `RUSTYNAIL_GC_STRESS`, `RUSTYNAIL_GC_VERIFY`, `RUSTYNAIL_JIT_STRESS`.
    env: Vec<(String, String)>,
    ident: bool,
    /// `TR_CORE_SEED` of the child (the string-hash seed; `None`: inherited from the test process, random per process when unset). Pinned per job, never with
    /// `std::env::set_var` (that leaked the seed into the children of the tests that run at the same time in this process: docs/JIT_TRACE.md section 33).
    seed: Option<u32>,
}

impl Job {
    fn new(prog: &str, trace: &str) -> Job {
        Job {
            prog: prog.into(),
            trace: trace.into(),
            ..Job::default()
        }
    }
    fn limits_s(mut self, l: &str) -> Job {
        self.limits = l.into();
        self
    }
    fn opts(mut self, o: &str) -> Job {
        self.opts = o.into();
        self
    }
    fn budget(mut self, b: i32) -> Job {
        self.budget = Some(b);
        self
    }
    fn env(mut self, k: &str, v: &str) -> Job {
        self.env.push((k.into(), v.into()));
        self
    }
    fn seed(mut self, s: u32) -> Job {
        self.seed = Some(s);
        self
    }
    fn spec(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}",
            self.prog,
            self.trace,
            self.opts,
            self.budget.map_or(String::new(), |b| b.to_string()),
            self.limits,
            self.code_cap.map_or(String::new(), |b| b.to_string()),
            u8::from(self.ident)
        )
    }
    fn tag(&self) -> String {
        format!(
            "{} [{} {} budget={} {:?}{}{}]",
            self.prog,
            self.trace,
            self.opts,
            self.budget.map_or("none".into(), |b| b.to_string()),
            self.env,
            if self.limits.is_empty() {
                ""
            } else {
                " limits"
            },
            self.seed.map_or(String::new(), |s| format!(" seed={s}"))
        )
    }
}

#[test]
fn child_entry() {
    if let Ok(spec) = std::env::var("TR_CORE_JOB") {
        child_main(&spec);
    }
}

fn find(name: &str) -> &'static Prog {
    // `@path`: an ad-hoc program read from a file (see `adhoc_file`); leaked, it lives for the process
    if let Some(path) = name.strip_prefix('@') {
        let src = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        return Box::leak(Box::new(Prog {
            name: Box::leak(name.to_string().into_boxed_str()),
            small: false,
            src: Box::leak(src.into_boxed_str()),
        }));
    }
    PROGS
        .iter()
        .chain(SINK_PROGS)
        .chain(NR_PROGS)
        .chain(A1_PROGS)
        .chain(R1_PROGS)
        .chain(G1_SLOW)
        .chain(H1_PROGS)
        .chain(T5_PROGS)
        .chain(T7_PROGS)
        .chain(H2_PROGS)
        .chain(K4_PROGS)
        .chain(N1_PROGS)
        .chain(S59_PROGS)
        .chain(S60_PROGS)
        .chain(S4_PROGS)
        .chain(Y_PROGS)
        .chain(S50_PROGS)
        .chain(S51_PROGS)
        .chain(S52_PROGS)
        .chain(S59_PROGS)
        .chain(S60_PROGS)
        .chain(S68_PROGS)
        .chain(S77_PROGS)
        .chain(S64_PROGS)
        .chain(S76_PROGS)
        .chain(S87_PROGS)
        .chain(S92_PROGS.iter().chain(CNT_PROGS))
        .chain(surv_progs::SURV_PROGS)
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("no program {name}"))
}

/// The chunk that runs `src` and returns the captured output plus the final status.
fn wrap(src: &str) -> String {
    // `TR_CORE_GCMODE=gen|inc` (set by a job's environment): the collector mode of the run
    let mode = match std::env::var("TR_CORE_GCMODE").as_deref() {
        Ok("gen") => "collectgarbage('generational') ",
        Ok("inc") => "collectgarbage('incremental') ",
        _ => "",
    };
    format!(
        "{mode}{PRELUDE}local __ok, __e = xpcall(function(...)\n{src}\nend, debug.traceback)\n\
         return __result() .. 'STATUS ' .. tostring(__ok) .. ' ' .. tostring(__e) .. '\\n'"
    )
}

fn run_chunk(st: &mut LuaState, src: &str) -> String {
    let base = st.top();
    let s = st.load_buffer(src.as_bytes(), b"=prog", None);
    assert_eq!(s, Status::Ok, "load");
    let func = st.top() - 1;
    let status = st.pcall(func, LUA_MULTRET, 0);
    let v = st.get(func);
    let out = v.as_string().map_or_else(
        || format!("<non-string result {v:?}>"),
        |s| String::from_utf8_lossy(s.as_bytes()).into_owned(),
    );
    st.set_top(base);
    format!("{status:?}|{out}")
}

fn trace_cfg(job: &Job) -> TrConfig {
    let mode = if job.trace == "always" {
        TrMode::Always
    } else {
        TrMode::On
    };
    let mut cfg = TrConfig::for_mode(mode);
    if job.trace == "on2" {
        cfg.hot_loop = 2;
        cfg.hot_exit = 2;
    }
    if job.trace == "t1x" {
        // traces on (the tier-1 paths that need them) but nothing ever gets hot: every function runs in tier 1
        cfg.hot_loop = 2_000_000_000;
        cfg.hot_exit = 2_000_000_000;
    }
    if job.trace == "on16" {
        // (H2: hot loops at once, the default exit threshold: the inline stubs of the frameful exits run before the handler is wanted)
        cfg.hot_loop = 2;
    }
    cfg.opts = TraceOpts::parse(&job.opts).expect("options");
    // section 154G: `TR_CORE_DUMP=dir` writes the `trace-<n>.txt` files of the job (a job's own `env`)
    cfg.dump = std::env::var("TR_CORE_DUMP").ok().filter(|d| !d.is_empty());
    // the twin programs are tiny: their side traces are shorter than the default `sidemin`
    cfg.limits.sidemin = 0;
    if !job.limits.is_empty() {
        let sidemin = if job.limits.contains("sidemin") {
            None
        } else {
            Some(0)
        };
        cfg.limits = TrLimits::parse(&job.limits).0;
        if let Some(m) = sidemin {
            cfg.limits.sidemin = m;
        }
    }
    // Section 87: `TR_ASMFUSE=N` runs every job without its own `asmfuse` with the fused back end at level N (the whole matrix as its oracle)
    if let Some(v) = std::env::var("TR_ASMFUSE")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
    {
        if !job.limits.contains("asmfuse") {
            cfg.limits.asmfuse = v.min(2);
        }
    }
    // Section 91: `TR_FUSECOV=N` likewise for `fusecov`
    if let Some(v) = std::env::var("TR_FUSECOV")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
    {
        if !job.limits.contains("fusecov") {
            cfg.limits.fusecov = v.min(31);
        }
    }
    // Section 111B-P: `TR_LAZYEXIT=N` likewise for `lazyexit`
    if let Some(v) = std::env::var("TR_LAZYEXIT")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
    {
        if !job.limits.contains("lazyexit") {
            cfg.limits.lazyexit = v.min(1);
        }
    }
    // Section 111B-P: `TR_NOFWD=N` likewise for `nofwd`
    if let Some(v) = std::env::var("TR_NOFWD")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
    {
        if !job.limits.contains("nofwd") {
            cfg.limits.nofwd = v.min(1);
        }
    }
    // K3a: the struct default of every knob is the shipped value, so every job already runs the shipped configuration. `TR_CORE_PROCESS=1` is kept
    // as an alias that additionally applies `apply_process_limits` (which differs from the default only in `lockstep`: off in a process, on in the
    // tests); the start gates stay off (the programs are tiny)
    if std::env::var("TR_CORE_PROCESS").is_ok_and(|v| v == "1") {
        let named = job.limits.clone();
        cfg.apply_process_limits(Some(&named));
        if !named.contains("sidemin") {
            cfg.limits.sidemin = 0;
        }
        if !named.contains("warm") && !named.contains("wgate") {
            cfg.limits.warm = 0;
            cfg.limits.wgate = 0;
        }
    }
    // BUNDLE-S: `TR_CORE_LOOPANY=1` runs every job with the shipped process default `loopany=1` (the struct default of the tests is 0) unless the job names it
    if let Ok(v) = std::env::var("TR_CORE_LOOPANY") {
        if !job.limits.contains("loopany") {
            cfg.limits.loopany = v.parse().unwrap_or(1);
        }
    }
    // P2 bundle 1: `TR_CORE_XREGS=3` runs every job with `rbp` / `r14` allocatable (`xregs`, the struct default of the tests is 0) unless the job names it
    if let Ok(v) = std::env::var("TR_CORE_XREGS") {
        if !job.limits.contains("xregs") {
            cfg.limits.xregs = v.parse().unwrap_or(3);
        }
    }
    // R1: `TR_CORE_REARM=4` runs every job with `rearm=4` (the struct default of the tests is 0; only the `on` jobs have a production sampling tick) unless the job names it
    if let Ok(v) = std::env::var("TR_CORE_REARM") {
        if !job.limits.contains("rearm") {
            cfg.limits.rearm = v.parse().unwrap_or(4);
        }
    }
    cfg.verbose = std::env::var("TR_CORE_VERBOSE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    // BUNDLE-M: `TR_CORE_DUMPDIR=<dir>` writes the `RUSTYNAIL_JIT_DUMP` files of the run (IR, micro-ops, machine code of every trace)
    if let Ok(d) = std::env::var("TR_CORE_DUMPDIR") {
        cfg.dump = Some(d);
    }
    cfg
}

/// One state, one run of `prog`; returns the output. `trace_on`: the J5 pipeline is attached.
/// BUNDLE-M: `__citop()` = the `CallInfo.top` of the calling Lua frame relative to its base, in slots (`top - (func + 1)`; the interpreter's value is the
/// prototype's `maxstacksize`). The native-self-call push of a trace stores `top` by hand (mutant `rec_push_top_off`); nothing else observes it.
fn citop(st: &mut rn_core::state::State) -> rn_core::status::LuaResult<usize> {
    let th = rn_core::jit_hooks::thread_ptr(st);
    // SAFETY: `th` is the running thread; its `ci` is the frame of this native, `previous` the Lua frame that called it (CallInfo fields at the
    // `jit_layout::callinfo` offsets).
    let v = unsafe {
        let ci = *th.add(rn_core::jit_hooks::thread::CI).cast::<*mut u8>();
        let prev = *ci
            .add(rn_core::jit_layout::callinfo::PREVIOUS)
            .cast::<*mut u8>();
        let top = *prev.add(rn_core::jit_layout::callinfo::TOP).cast::<usize>();
        let func = *prev
            .add(rn_core::jit_layout::callinfo::FUNC)
            .cast::<usize>();
        (top - func) as i64 - 1
    };
    st.push(rn_core::value::Value::int(v));
    Ok(1)
}

fn one_state(job: &Job, baseline: bool) -> (String, u64, u64) {
    // BUNDLE-M: `TR_CORE_SEED=<n>` pins the string-hash seed (the identity test compares dumps, whose node indices follow it)
    let mut st = match std::env::var("TR_CORE_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        Some(seed) => {
            let mut st = rn_std::new_state(seed).expect("state");
            rn_std::open_libs(&mut st).expect("libs");
            st
        }
        None => rn_std::new_state_with_libs().expect("state"),
    };
    // (E9: `TR_CORE_T15=1` in a job's environment runs it with tier 1.5 in `always` mode: recompiles while frames of the old version are live)
    let t15 = if std::env::var_os("TR_CORE_T15").is_some() {
        rn_jit::t15::runtime::T15Mode::Always
    } else {
        rn_jit::t15::runtime::T15Mode::Off
    };
    rn_jit::set_t15(&mut st, rn_jit::t15::runtime::T15Config::for_mode(t15));
    {
        let g = st.globals();
        st.raw_set_str(g, b"__citop", rn_core::value::Value::native(citop))
            .unwrap();
    }
    if let Some(c) = job.code_cap {
        rn_jit::set_code_cap(&mut st, c);
    }
    let traced =
        !baseline && matches!(job.trace.as_str(), "always" | "on2" | "on" | "on16" | "t1x");
    if baseline || job.trace == "off" {
        rn_jit::set_mode(&mut st, Mode::Off);
    } else {
        rn_jit::set_mode(
            &mut st,
            if job.trace == "on" {
                Mode::On
            } else {
                Mode::Always
            },
        );
        if traced {
            rn_jit::rt::set_trace(&mut st, trace_cfg(job));
            rn_jit::tr::attach_driver(&mut st);
        } else {
            // (BUNDLE-Q: a tier-1-only job may name limits; the knobs of tier 1 itself (`t1q`) apply when named)
            let mut c = TrConfig::for_mode(TrMode::Off);
            if !job.limits.is_empty() {
                c.limits = TrLimits::parse(&job.limits).0;
            }
            rn_jit::rt::set_trace(&mut st, c);
        }
        if let Some(b) = job.budget {
            rn_jit::set_count_budget(&mut st, b);
        }
    }
    let out = run_chunk(&mut st, &wrap(find(&job.prog).src));
    let stats = rn_jit::stats(&mut st);
    let iters = if traced && job.opts.contains("+verify") {
        // SAFETY: the exit area follows the budget word of the live per-state data.
        unsafe {
            (*rn_jit::rt::trace_budget_ptr(&mut st)
                .cast::<u8>()
                .add(rn_jit::tr::exit_area::FROM_R15 as usize)
                .cast::<rn_jit::tr::ExitArea>())
            .spill[rn_jit::tr::asm::ITER_SLOT as usize]
        }
    } else {
        0
    };
    drop(st); // prints the `[trace]` summary on stderr
    (out, stats.insns, iters)
}

#[cfg(feature = "t15_oracle")]
mod oracle {
    use std::sync::atomic::{AtomicU64, Ordering};
    pub static FETCHES: AtomicU64 = AtomicU64::new(0);

    pub fn reset() {
        FETCHES.store(0, Ordering::SeqCst);
        rn_core::oracle::reset_unfetched();
    }

    /// The oracle hook: counts fetches (the unfetched `TFORCALL` / `TFORLOOP` chains are counted by the interpreter
    /// itself when it executes them, `rn_core::oracle::unfetched`, Q5).
    pub fn hook(
        _frame: usize,
        _p: *const rn_core::func::Proto,
        _pc: usize,
        _base: *mut rn_core::value::Value,
        _ms: usize,
    ) {
        FETCHES.fetch_add(1, Ordering::Relaxed);
    }

    pub fn total() -> u64 {
        FETCHES.load(Ordering::SeqCst) + rn_core::oracle::unfetched()
    }
}

fn child_main(spec: &str) {
    // memory cap (CLAUDE.md memory-safety rules); not under ASan (`RUSTYNAIL_TEST_NOULIMIT=1`, scripts/asan-jit.sh): its shadow memory
    // needs terabytes of address space, the cgroup cap of the caller applies instead
    if std::env::var_os("RUSTYNAIL_TEST_NOULIMIT").is_none() {
        // SAFETY: plain libc call.
        unsafe {
            let lim = libc::rlimit {
                rlim_cur: 6 << 30,
                rlim_max: 6 << 30,
            };
            libc::setrlimit(libc::RLIMIT_AS, &lim);
        }
    }
    let f: Vec<&str> = spec.split('|').collect();
    let job = Job {
        prog: f[0].into(),
        trace: f[1].into(),
        opts: f[2].into(),
        budget: f[3].parse().ok(),
        limits: f[4].into(),
        code_cap: f[5].parse().ok(),
        ident: f[6] == "1",
        env: Vec::new(),
        seed: None,
    };
    let cfg = Config::for_mode(if job.trace == "on" {
        Mode::On
    } else {
        Mode::Always
    });
    assert!(rn_jit::register_with_trace_pinned_off(cfg), "register");
    rn_jit::tr::install_driver();
    #[cfg(feature = "tr_mutants")]
    rn_jit::tr::mutants::apply_vm_mutants();
    if let Some(n) = std::env::var("TR_CORE_MATFAULT")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        rn_jit::tr::exit::set_materialise_fault(n);
    }
    if job.ident {
        #[cfg(feature = "t15_oracle")]
        {
            rn_core::oracle::set_hook(Some(oracle::hook));
            oracle::reset();
            let (o0, i0, _) = one_state(&job, true);
            let f0 = oracle::total();
            oracle::reset();
            let (o1, insns, _) = one_state(&job, false);
            let f1 = oracle::total();
            rn_core::oracle::set_hook(None);
            println!(
                "{BEGIN}\nIDENT off={f0} fetches={f1} insns={insns} baseline_insns={i0} same_output={}\n{END}",
                o0 == o1
            );
            return;
        }
        #[cfg(not(feature = "t15_oracle"))]
        panic!("ident jobs need feature t15_oracle");
    }
    let (out, insns, iters) = one_state(&job, false);
    println!(
        "{BEGIN}\n{out}\n@@insns={insns} iterations={iters} verified={}\n{END}",
        rn_jit::tr::emuverify_count()
    );
}

// ---- the parent -----------------------------------------------------------------------------------------------------

/// What the child's `[trace]` summary said.
#[derive(Clone, Debug, Default)]
struct TStats {
    /// S1 (`lazystub`): bytes of trace code installed, deferred stubs assembled / patched in / failed.
    code_bytes: u64,
    /// P1 (`presize`): presized insertion groups installed (`presize: groups N`).
    presized: u64,
    /// E1 / E2 (docs/JIT_TRACE.md section 34): `unroll: installed U demoted D flushed F; idfold: traces T ustore S banned B`.
    unroll_installed: u64,
    unroll_demoted: u64,
    unroll_flushed: u64,
    idfold_traces: u64,
    idfold_ustore: u64,
    idfold_banned: u64,
    /// E4 (docs/JIT_TRACE.md section 35): candidate prototypes with loops decided lazy-aware (`lazyloop: lazy-aware N`).
    lazyloop_on: u64,
    /// E5: `midfold: traces T refused R banned B`.
    midfold_traces: u64,
    midfold_refused: u64,
    /// E6: `dlink: attached A unlinked U`.
    dlink_attached: u64,
    dlink_unlinked: u64,
    /// T4: `t4: late returns L start sides S`.
    ret_late: u64,
    ret_start_sides: u64,
    /// Section 78.1: `stitch: cont roots C side stitches S gmatch ends G pops P tprep links T`.
    stitch_use: [u64; 8],
    /// Section 102.2: `gmtid: identity-first getmetatable N`.
    gmtid: u64,

    /// Section 122B.1: `gcfix: poll resumes P shape resumes S closure roots R`.
    gcfix: [u64; 3],
    /// Section 151B.1: `tbardedupe: repeated barriers dropped N`.
    tbardedupe: u64,
    /// Section 124B.3: `hdrbar: peels across barriers declined N`.
    hdrbar_declined: u64,
    /// Section 131B.2: the `(not built M)` part of that line (`hdrbar` bit 4).
    hdrbar_notbuilt: u64,
    /// Section 131B.2: the `remembered R` part of that line.
    hdrbar_remembered: u64,
    /// Section 131B.1: `retf131: caller loop stops S long continuations refused R`.
    retf131: [u64; 2],
    /// Section 82.1 / 127B.1: `pfam: families on F dispatch misses M member recordings R refused (full) X`.
    pfam: [u64; 4],

    /// Section 111B.8: `bhtbar: loops with barrier calls admitted N`.
    bhtbar: u64,
    /// Section 111B.6: `recx: long returns A tail stitches B tail inlines C nil fills D entry tops E foreign returns F top stubs G`.
    recx: [u64; 7],
    /// Section 108.1: `numwiden: widened loads L ops O stores S dead slots dropped D sites T`.
    numw_loads: u64,
    numw_sites: u64,
    /// Section 111B-R: `tlpred: side recordings predicted TooLong N`.
    tlpred_side: u64,
    /// Section 104.1: `abpred: side retries skipped S leaf samples counted twice F`.
    abpred_side: u64,
    abpred_fn: u64,
    /// Section 104.2: `tickjit: jittered resets N`.
    tickjit: u64,
    /// Section 105.1: `loopdebt: prototypes compiled by their loop debt N`.
    loopdebt: u64,
    /// Section 105.2: `dynpol: nested-loop sites refused N`.
    dynpol_nested: u64,
    /// Section 102.3: `cloopmv: counted tails with back-edge moves N`.
    cloopmv: u64,
    /// Section 111A-L: `farr: float-array loads N guards G`.
    farr_loads: u64,
    /// Section 111A-L: `lib111: streq fused N dead collectable temporaries as nil M`.
    streq_fused: u64,
    prune_nils: u64,
    /// Section 184AS: `snaplive: entries left out: numbers root A frames B, collectables as nil root C frames D, step snapshots cut E`.
    live_drops: [u64; 5],
    /// Section 197BF: `peel retries: pre-rolls shared A stopped early B verified C contradicted D retried ok E`.
    peel_retries: [u64; 5],
    /// Section 111A.3: `sinkdead: sunk tables left unbuilt at dead slots N`.
    sinkdead: u64,
    /// Section 111A.4: `hdrbar: traces optimised across barriers N`.
    hdrbar: u64,
    /// Section 111A.5: `sinkphi: loop-carried tables sunk N`.
    sinkphi: u64,
    /// Section 111A-T: `tnewfast: inline allocations assembled N`.
    tnew_inline: u64,
    /// Section 111A-T: `mattpl: sunk tables rebuilt from templates N`.
    mat_stamped: u64,
    /// T9: `innerlink: links L rets R linked heads H exits woken W`.
    inner_links: u64,
    inner_rets: u64,
    inner_woken: u64,
    /// Section 59: `reroot: roots R drops D given up G`.
    reroots: u64,
    reroot_drops: u64,
    /// Section 63: `budhoist: loops hoisted H kept by bhmin K`.
    bh_hoisted: u64,
    bh_kept: u64,
    /// Section 62: `... kept K reverted V` of the same line.
    reroot_kept: u64,
    reroot_held: u64,
    sretry_starts: u64,
    reroot_reverts: u64,
    dstubs: u64,
    dstub_patched: u64,
    dstub_failed: u64,
    /// S0: tables sunk by the compiles of the run.
    sunk: u64,
    /// J1-2: calls of the materialising helper by inline exit stubs.
    stub_calls: u64,
    /// Tables materialised by exits (`sink: ... materialised N`).
    materialised: u64,
    stub_frames: u64,
    /// Section 52 (`resink`): side traces installed that keep their replayed tables sunk (`resink: side traces N`).
    resink_sides: u64,
    /// BUNDLE-1: loops peeled by the compiles of the run.
    peeled: u64,
    /// BUNDLE-N: installed traces with a `RETF`.
    retf: u64,
    recorded: u64,
    installed: u64,
    entered: u64,
    flushes: u64,
    rerecord: u64,
    blacklisted: u64,
    refused: u64,
    ineffective: u64,
    hot_type: u64,
    hot_other: u64,
    exits: u64,
    aborts: BTreeMap<String, u64>,

    /// Section 107 (`headadapt`): looping roots that got head variants / that skipped them / experiments started / decided for an alternative.
    adapt_built: u64,
    adapt_skipped: u64,
    adapt_exps: u64,
    adapt_won: u64,
    adapt_cuts: u64,
    adapt_reent: u64,
    /// F2a: side recordings started / side traces installed / failed.
    side_recorded: u64,
    side_installed: u64,
    side_failed: u64,
    side_preludes: u64,
    /// S1: side recordings started inside inlined frames (frames kept virtual).
    side_framed: u64,
    /// H3-A: handler calls for blacklisted exits.
    black_handled: u64,
    /// BUNDLE-J: prototypes registered as C-entered / of those with a light root / calls from C that entered compiled code.
    c_registered: u64,
    c_light: u64,
    c_entries: u64,
    /// J1-1: fused HREFK+HLOAD pairs of the installed traces.
    hk_fused: u64,
    /// J1-1: of those, with two exits.
    hk_split: u64,
    side_aborts: BTreeMap<String, u64>,
    /// F2b: nest roots installed / traces with a linking exit.
    nest_roots: u64,
    frame_links: u64,
    /// C38: side traces that end with a frame-linking exit.
    side_links: u64,
    stitches: u64,
    /// J2-2: sites re-recorded deeper / deep recordings started.
    deep_sites: u64,
    deep_recs: u64,
    /// docs/JIT_TRACE.md section 38 (`deepprobe`): closed root recordings of deep sites dropped as probes or short tries.
    deep_probes: u64,
    /// docs/JIT_TRACE.md section 39.2 (`heatside`): side traces granted beyond `maxside`.
    heat_granted: u64,
    /// docs/JIT_TRACE.md section 76.2 (`sideback`): exit reports skipped by the back-off after failed side recordings.
    side_backoff: u64,
    /// docs/JIT_TRACE.md section 43.1 (TR24c, `restarts`): in-place `Unstable` restarts of root recordings.
    restarts: u64,

    /// BUNDLE-S/P: `loopany` guard firings / whole-family flushes / pruned side traces / of those the trace whose exit raised the guard.
    la_fired: u64,
    la_family: u64,
    la_pruned: u64,
    la_self: u64,
    /// C36: entry failures repaired by `cispare` / roots re-recorded by `domtop` / heads given a second chance / identical re-records installed by `second`.
    ci_repaired: u64,
    /// K4: root entries repaired in place by `cispare` (spare `CallInfo`).
    ci_root_repaired: u64,
    /// CP1: native entries repaired in place (spare `CallInfo`).
    rec_ci_added: u64,
    dom_flushes: u64,
    /// P3: chain re-orders / checks (`chainre`), heads re-recorded without entry callee guards (`ncallee`).
    chain_flushes: u64,
    chain_checks: u64,
    /// Section 155H (`sidereplace`): poor side traces flushed for a new recording.
    side_replaced: u64,
    /// Section 160R: root recordings that overflowed the snapshot table, starts refused by the negative cache, side attempts deferred (`sidedefer`).
    snap_overflows: u64,
    snap_refused: u64,
    snap_shrunk: u64,
    side_deferred: u64,
    /// Section 169AC (`doomed`): continuation starts refused, side budgets halved, `FnShort` samples predicted.
    doomed_cont: u64,
    doomed_side: u64,
    doomed_fn: u64,
    /// BUNDLE-G: callee-guard exits that got no further link (`chaindepth`).
    chain_deep: u64,
    ncallee_heads: u64,
    retried: u64,
    ident_kept: u64,
    /// C39: retry rounds started for heads blacklisted by `InnerLoop` aborts (`innerretry`).
    inner_retried: u64,
    /// BUNDLE-C: function-entry heads promoted by `fnpromo`.
    fn_promoted: u64,
    /// R1: rearm ticks armed / entering a traced head / without one.
    rearm_arms: u64,
    rearm_enters: u64,
    rearm_misses: u64,
    rearm_restored: u64,
    /// Y5: calls of the barrier helper (`jit_tr_barrier`): back barrier of a table store / forward barrier of an upvalue store.
    barrier_table: u64,
    barrier_upvalue: u64,
    /// C45: young-head refusals by the clean test: (failed side recording, unrolled callee loop).
    rearm_unclean: (u64, u64),
}

impl TStats {
    fn parse(err: &str) -> TStats {
        let mut s = TStats::default();
        for l in err.lines().filter_map(|l| l.strip_prefix("[trace] ")) {
            if let Some(r) = l.strip_prefix("recorded ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                let g = |k: &str| {
                    w.iter()
                        .position(|x| *x == k)
                        .and_then(|i| w.get(i + 1))
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0)
                };
                s.recorded = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.installed = g("installed");
                s.entered = g("entered");
                s.flushes = g("flushes");
                s.rerecord = g("rerecord");
                s.blacklisted = g("blacklisted");
                s.refused = g("refused");
                s.ineffective = g("ineffective");
            } else if let Some(r) = l.strip_prefix("hot exits: type-guard ") {
                let (a, b) = r.split_once(" other ").unwrap_or(("0", "0"));
                s.hot_type = a.trim().parse().unwrap_or(0);
                s.hot_other = b
                    .split(';')
                    .next()
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("headadapt: loops with variants ") {
                // "N skipped M; experiments E decided D (alternative W) given up G too dear T"
                let w: Vec<&str> = r.split_whitespace().collect();
                let num = |k: usize| {
                    w.get(k)
                        .and_then(|v| v.trim_end_matches(';').parse().ok())
                        .unwrap_or(0)
                };
                s.adapt_built = num(0);
                s.adapt_skipped = num(2);
                s.adapt_exps = num(4);
                let after = |key: &str| {
                    w.iter()
                        .position(|x| *x == key)
                        .and_then(|k| w.get(k + 1))
                        .and_then(|v| v.trim_end_matches(';').parse().ok())
                        .unwrap_or(0)
                };
                s.adapt_cuts = after("cuts");
                s.adapt_reent = after("re-entered");
                s.adapt_won = w
                    .iter()
                    .position(|x| *x == "(alternative")
                    .and_then(|k| w.get(k + 1))
                    .and_then(|v| v.trim_end_matches(')').parse().ok())
                    .unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("side traces: recorded ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                let g = |k: &str| {
                    w.iter()
                        .position(|x| *x == k)
                        .and_then(|i| w.get(i + 1))
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0)
                };
                s.side_recorded = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.side_installed = g("installed");
                s.side_failed = g("failed");
                s.side_preludes = g("preludes");
                s.side_framed = g("framed");
            } else if let Some(r) = l.strip_prefix("centry: registered ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.c_registered = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.c_light = w.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
                s.c_entries = w.get(4).and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("exit handler: blacklisted exits reported ") {
                s.black_handled = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("fused HREFK+HLOAD tag checks: ") {
                s.hk_fused = r
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                s.hk_split = r
                    .split("two exits: ")
                    .nth(1)
                    .and_then(|v| v.trim_end_matches(')').parse().ok())
                    .unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("loopany guard: fired ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                let g = |k: &str| {
                    w.iter()
                        .position(|x| *x == k)
                        .and_then(|i| w.get(i + 1))
                        .and_then(|v| v.trim_end_matches(')').parse::<u64>().ok())
                        .unwrap_or(0)
                };
                s.la_fired = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.la_family = g("flushes");
                s.la_pruned = g("sides");
                s.la_self = g("(self");
            } else if let Some(r) = l.strip_prefix("cispare: entry failures repaired ") {
                s.ci_repaired = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("cispare: root entries repaired in place ") {
                s.ci_root_repaired = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("recci: native entries repaired in place ") {
                s.rec_ci_added = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("sidereplace: poor side traces replaced ") {
                s.side_replaced = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("160R: snapshot overflows ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                let g = |k: &str| {
                    w.iter()
                        .position(|x| *x == k)
                        .and_then(|i| w.get(i + 1))
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0)
                };
                s.snap_overflows = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.snap_refused = g("refused");
                s.snap_shrunk = g("shrunk");
                s.side_deferred = g("deferred");
            } else if let Some(r) = l.strip_prefix("169AC: continuation starts refused ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                let g = |k: &str| {
                    w.iter()
                        .position(|x| *x == k)
                        .and_then(|i| w.get(i + 1))
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0)
                };
                s.doomed_cont = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.doomed_side = g("budgets");
                s.doomed_fn = g("predicted");
            } else if let Some(r) = l.strip_prefix("domtop: roots re-recorded ") {
                s.dom_flushes = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("chainre: callee chains re-ordered ") {
                s.chain_flushes = r
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                s.chain_checks = r
                    .split("checks ")
                    .nth(1)
                    .and_then(|v| v.trim_end_matches(')').trim().parse().ok())
                    .unwrap_or(0);
            } else if let Some(r) =
                l.strip_prefix("chaindepth: callee-guard exits that got no further link ")
            {
                s.chain_deep = r.trim().parse().unwrap_or(0);
            } else if let Some(r) =
                l.strip_prefix("ncallee: heads re-recorded without entry callee guards ")
            {
                s.ncallee_heads = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("code: traces ") {
                // `code: traces N B; lazystub: stubs built S (B B), patched P, failed F`
                let nums: Vec<u64> = r
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|w| !w.is_empty())
                    .filter_map(|w| w.parse().ok())
                    .collect();
                if let [c, n, _, p, f] = nums[..] {
                    s.code_bytes = c;
                    s.dstubs = n;
                    s.dstub_patched = p;
                    s.dstub_failed = f;
                }
            } else if let Some(r) = l.strip_prefix("presize: groups ") {
                s.presized = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("unroll: installed ") {
                // `unroll: installed U demoted D flushed F; idfold: traces T ustore S banned B`
                let nums: Vec<u64> = r
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|w| !w.is_empty())
                    .filter_map(|w| w.parse().ok())
                    .collect();
                if let [u, dm, f, t, us, b] = nums[..] {
                    s.unroll_installed = u;
                    s.unroll_demoted = dm;
                    s.unroll_flushed = f;
                    s.idfold_traces = t;
                    s.idfold_ustore = us;
                    s.idfold_banned = b;
                }
            } else if let Some(r) = l.strip_prefix("midfold: traces ") {
                let nums: Vec<u64> = r
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|w| !w.is_empty())
                    .filter_map(|w| w.parse().ok())
                    .collect();
                if let [t, rf, _] = nums[..] {
                    s.midfold_traces = t;
                    s.midfold_refused = rf;
                }
            } else if let Some(r) = l.strip_prefix("lib111: streq fused ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.streq_fused = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.prune_nils = w.last().and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("snaplive: entries left out: ") {
                let nums: Vec<u64> = r
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|w| !w.is_empty())
                    .filter_map(|w| w.parse().ok())
                    .collect();
                for (k, n) in nums.into_iter().take(5).enumerate() {
                    s.live_drops[k] = n;
                }
            } else if let Some(r) = l.strip_prefix("peel retries: pre-rolls shared ") {
                let nums: Vec<u64> = r
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|w| !w.is_empty())
                    .filter_map(|w| w.parse().ok())
                    .collect();
                for (k, n) in nums.into_iter().take(5).enumerate() {
                    s.peel_retries[k] = n;
                }
            } else if let Some(r) = l.strip_prefix("farr: float-array loads ") {
                s.farr_loads = r
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("cloopmv: counted tails with back-edge moves ") {
                s.cloopmv = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("tnewfast: inline allocations assembled ") {
                s.tnew_inline = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("mattpl: sunk tables rebuilt from templates ") {
                s.mat_stamped = r.trim().parse().unwrap_or(0);
            } else if let Some(r) =
                l.strip_prefix("sinkdead: sunk tables left unbuilt at dead slots ")
            {
                s.sinkdead = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("tbardedupe: repeated barriers dropped ") {
                s.tbardedupe = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("hdrbar: peels across barriers declined ") {
                // (section 131B.2: `N (not built M remembered R)`)
                let w: Vec<u64> = r
                    .split(|c: char| !c.is_ascii_digit())
                    .filter_map(|x| x.parse().ok())
                    .collect();
                s.hdrbar_declined = w.first().copied().unwrap_or(0);
                s.hdrbar_notbuilt = w.get(1).copied().unwrap_or(0);
                s.hdrbar_remembered = w.get(2).copied().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("hdrbar: traces optimised across barriers ") {
                s.hdrbar = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("sinkphi: loop-carried tables sunk ") {
                s.sinkphi = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("pfam: families on ") {
                let w: Vec<u64> = r
                    .split_whitespace()
                    .filter_map(|x| x.parse().ok())
                    .collect();
                for (k, v) in w.iter().take(4).enumerate() {
                    s.pfam[k] = *v;
                }
            } else if let Some(r) = l.strip_prefix("gcfix: poll resumes ") {
                let w: Vec<u64> = r
                    .split_whitespace()
                    .filter_map(|x| x.parse().ok())
                    .collect();
                for (k, v) in w.iter().take(3).enumerate() {
                    s.gcfix[k] = *v;
                }
            } else if let Some(r) = l.strip_prefix("retf131: caller loop stops ") {
                // (section 131B.1: `S long continuations refused R`)
                let w: Vec<u64> = r
                    .split(|c: char| !c.is_ascii_digit())
                    .filter_map(|x| x.parse().ok())
                    .collect();
                s.retf131 = [
                    w.first().copied().unwrap_or(0),
                    w.get(1).copied().unwrap_or(0),
                ];
            } else if let Some(r) = l.strip_prefix("bhtbar: loops with barrier calls admitted ") {
                s.bhtbar = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("recx: long returns ") {
                let nums: Vec<u64> = r
                    .split_whitespace()
                    .filter_map(|w| w.parse().ok())
                    .collect();
                if let [a, b, c, d, e, f, g] = nums[..] {
                    s.recx = [a, b, c, d, e, f, g];
                }
            } else if let Some(r) = l.strip_prefix("numwiden: widened loads ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.numw_loads = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.numw_sites = w.last().and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("gmtid: identity-first getmetatable ") {
                s.gmtid = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("tlpred: side recordings predicted TooLong ") {
                s.tlpred_side = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("abpred: side retries skipped ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.abpred_side = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.abpred_fn = w.get(5).and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("tickjit: jittered resets ") {
                s.tickjit = r.trim().parse().unwrap_or(0);
            } else if let Some(r) =
                l.strip_prefix("loopdebt: prototypes compiled by their loop debt ")
            {
                s.loopdebt = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("dynpol: nested-loop sites refused ") {
                s.dynpol_nested = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("budhoist: loops hoisted ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.bh_hoisted = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.bh_kept = w.get(4).and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("reroot: roots ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.reroots = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.reroot_drops = w.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
                s.reroot_kept = w.get(7).and_then(|v| v.parse().ok()).unwrap_or(0);
                s.reroot_reverts = w.get(9).and_then(|v| v.parse().ok()).unwrap_or(0);
                s.reroot_held = w.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("sretry: starts ") {
                s.sretry_starts = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("dlink: attached ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.dlink_attached = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.dlink_unlinked = w.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("t4: late returns ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.ret_late = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.ret_start_sides = w.get(3).and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("stitch: cont roots ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                for (k, at) in [0usize, 3, 6, 8, 11, 14, 16, 18].into_iter().enumerate() {
                    s.stitch_use[k] = w.get(at).and_then(|v| v.parse().ok()).unwrap_or(0);
                }
            } else if let Some(r) = l.strip_prefix("innerlink: links ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.inner_links = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.inner_rets = w.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
                s.inner_woken = w.get(8).and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("lazyloop: lazy-aware ") {
                s.lazyloop_on = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("barrier helper calls: table ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.barrier_table = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.barrier_upvalue = w.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("rearm: armed ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                s.rearm_arms = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.rearm_enters = w.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
                s.rearm_misses = w.get(4).and_then(|v| v.parse().ok()).unwrap_or(0);
                s.rearm_restored = w.get(6).and_then(|v| v.parse().ok()).unwrap_or(0);
                if let Some((a, b)) = w.get(8).and_then(|v| v.split_once('/')) {
                    s.rearm_unclean = (a.parse().unwrap_or(0), b.parse().unwrap_or(0));
                }
            } else if let Some(r) = l.strip_prefix("fnpromo: function heads promoted ") {
                s.fn_promoted = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("innerretry: rounds started ") {
                s.inner_retried = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("second: heads given a second chance ") {
                s.retried = r
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                s.ident_kept = r
                    .split("installed ")
                    .nth(1)
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("deep sites: ") {
                s.deep_sites = r
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                s.deep_recs = r
                    .split("recordings: ")
                    .nth(1)
                    .and_then(|v| v.split_whitespace().next())
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                s.deep_probes = r
                    .split("dropped: ")
                    .nth(1)
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("restarts: ") {
                s.restarts = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("heatside: granted ") {
                s.heat_granted = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("sideback: reports waited ") {
                s.side_backoff = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("links: nest roots ") {
                let w: Vec<&str> = r.split_whitespace().collect();
                let g = |k: &str| {
                    w.iter()
                        .position(|x| *x == k)
                        .and_then(|i| w.get(i + 1))
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0)
                };
                s.nest_roots = w.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                s.frame_links = g("links");
                s.stitches = g("stitches");
                s.side_links = g("sidelinks");
            } else if let Some(r) = l.strip_prefix("side aborted ") {
                if let Some((k, v)) = r.rsplit_once(": ") {
                    s.side_aborts
                        .insert(k.into(), v.trim().parse().unwrap_or(0));
                }
            } else if let Some(r) = l.strip_prefix("aborted ") {
                if let Some((k, v)) = r.rsplit_once(": ") {
                    s.aborts.insert(k.into(), v.trim().parse().unwrap_or(0));
                }
            } else if let Some(r) = l.strip_prefix("resink: side traces ") {
                s.resink_sides = r.trim().parse().unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("sink: tables ") {
                s.retf = r
                    .split(" retf ")
                    .nth(1)
                    .and_then(|v| v.split_whitespace().next())
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                s.peeled = r
                    .split("loops peeled ")
                    .nth(1)
                    .and_then(|v| v.split_whitespace().next())
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                s.sunk = r
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                s.materialised = r
                    .split("materialised ")
                    .nth(1)
                    .and_then(|v| v.split(|c: char| !c.is_ascii_digit()).next())
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                s.stub_frames = r
                    .split("stub-frames ")
                    .nth(1)
                    .and_then(|v| v.split_whitespace().next())
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                s.stub_calls = r
                    .split("stub-calls ")
                    .nth(1)
                    .and_then(|v| v.split_whitespace().next())
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            } else if let Some(r) = l.strip_prefix("exits ") {
                s.exits = r
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            }
        }
        s
    }

    fn aborted(&self) -> u64 {
        self.aborts.values().sum()
    }

    fn line(&self) -> String {
        format!(
            "deep {}/{} recorded {} installed {} entered {} exits {} flushes {} rerec {} black {} ineff {} hot(type/other) {}/{} aborts {:?} side(rec/inst/fail) {}/{}/{} {:?} sunk {} stub-calls {} stub-frames {} code {} lazystub {}/{}/{}",
            self.deep_sites,
            self.deep_recs,
            self.recorded,
            self.installed,
            self.entered,
            self.exits,
            self.flushes,
            self.rerecord,
            self.blacklisted,
            self.ineffective,
            self.hot_type,
            self.hot_other,
            self.aborts,
            self.side_recorded,
            self.side_installed,
            self.side_failed,
            self.side_aborts,
            self.sunk,
            self.stub_calls,
            self.stub_frames,
            self.code_bytes,
            self.dstubs,
            self.dstub_patched,
            self.dstub_failed
        )
    }
}

#[derive(Clone, Debug)]
struct Out {
    ok: bool,
    result: String,
    stderr: String,
    stats: TStats,
    insns: u64,
    iterations: u64,
    verified: u64,
}

fn run_job(job: &Job) -> Out {
    let exe = std::env::current_exe().expect("exe");
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
        .env("TR_CORE_JOB", job.spec())
        .env_remove("RUSTYNAIL_JIT")
        .env_remove("RUSTYNAIL_JIT_TRACE")
        .env_remove("RUSTYNAIL_GC_STRESS")
        .env_remove("RUSTYNAIL_JIT_STRESS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &job.env {
        cmd.env(k, v);
    }
    if let Some(s) = job.seed {
        cmd.env("TR_CORE_SEED", s.to_string());
    }
    // `TR_CORE_MEM_MB=n`: caps the address space of the job's process (RLIMIT_AS; a mutated pipeline can allocate
    // without bound, which got the mutant runners OOM-killed); 0 or unset: no cap
    // (default for the jobs of a mutant run: 2048)
    let mutated = job.env.iter().any(|(k, _)| k == "RUSTYNAIL_JIT_MUT");
    if let Some(mb) = std::env::var("TR_CORE_MEM_MB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .or(mutated.then_some(2048))
        .filter(|&m| m > 0)
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(move || {
                let l = libc::rlimit {
                    rlim_cur: mb << 20,
                    rlim_max: mb << 20,
                };
                libc::setrlimit(libc::RLIMIT_AS, &l);
                Ok(())
            });
        }
    }
    // `TR_CORE_NOASLR=1` in the job's environment (section 139): the child runs without address-space randomisation (`setarch -R`), so a
    // program whose trace formation follows heap addresses (114C.2) forms the same traces in every run with the same limits
    if job
        .env
        .iter()
        .any(|(k, v)| k == "TR_CORE_NOASLR" && v == "1")
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::personality(libc::ADDR_NO_RANDOMIZE as libc::c_ulong);
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().expect("spawn");
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let h1 = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = so.read_to_string(&mut s);
        s
    });
    let h2 = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = se.read_to_string(&mut s);
        s
    });
    let t0 = Instant::now();
    // a mutated pipeline may hang a child: those jobs get a short leash
    let default = if job.env.iter().any(|(k, _)| k == "RUSTYNAIL_JIT_MUT") {
        20
    } else {
        120
    };
    let limit = Duration::from_secs(
        std::env::var("TR_CORE_TIMEOUT").map_or(default, |v| v.parse().unwrap_or(default)),
    );
    let status = loop {
        match child.try_wait().expect("wait") {
            Some(s) => break Some(s),
            None if t0.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let elapsed = t0.elapsed();
    if status.is_none() || elapsed.as_secs() >= 30 {
        // (sanitizer builds run these children many times slower: say which job was slow or timed out)
        eprintln!(
            "tr_core child {} {:.1}s (limit {}s): {}",
            if status.is_none() {
                "TIMED OUT after"
            } else {
                "took"
            },
            elapsed.as_secs_f64(),
            limit.as_secs(),
            job.tag()
        );
    }
    let stdout = h1.join().unwrap();
    let stderr = h2.join().unwrap();
    let body = stdout
        .split_once(BEGIN)
        .and_then(|(_, r)| r.split_once(END))
        .map(|(b, _)| b.trim_start_matches('\n').to_string());
    let ok = status.is_some_and(|s| s.success()) && body.is_some();
    let body = body.unwrap_or_else(|| {
        format!(
            "<no result: status {status:?}, {:.1}s of {}s>\n{stdout}",
            elapsed.as_secs_f64(),
            limit.as_secs()
        )
    });
    let (result, insns, iterations, verified) = match body.rsplit_once("\n@@insns=") {
        Some((r, t)) => {
            let mut it = t.split_whitespace();
            let a = it.next().and_then(|v| v.parse().ok()).unwrap_or_default();
            let mut num = |k: &str| {
                it.next()
                    .and_then(|v| v.strip_prefix(k))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_default()
            };
            let b = num("iterations=");
            let c = num("verified=");
            (r.to_string(), a, b, c)
        }
        None => (body, 0, 0, 0),
    };
    let stats = TStats::parse(&stderr);
    Out {
        ok,
        result,
        stderr,
        stats,
        insns,
        iterations,
        verified,
    }
}

/// Runs the jobs on a few worker threads.
fn run_all(jobs: Vec<Job>) -> Vec<(Job, Out)> {
    // `TR_CORE_JOBS` caps the worker threads (each runs one child process); several tests run at once, so the
    // default stays small to keep a full run from oversubscribing the machine.
    let n = std::env::var("TR_CORE_JOBS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map_or(3, |n| n.get())
                .min(3)
        })
        .max(1);
    let queue = std::sync::Mutex::new(jobs.into_iter().enumerate().collect::<Vec<_>>());
    let results = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..n {
            s.spawn(|| loop {
                let next = queue.lock().unwrap().pop();
                let Some((i, j)) = next else { break };
                let o = run_job(&j);
                results.lock().unwrap().push((i, j, o));
            });
        }
    });
    let mut v = results.into_inner().unwrap();
    v.sort_by_key(|x| x.0);
    v.into_iter().map(|(_, j, o)| (j, o)).collect()
}

fn selected(small_only: bool) -> Vec<&'static Prog> {
    let only = std::env::var("TR_CORE_ONLY").ok();
    PROGS
        .iter()
        .chain(SINK_PROGS)
        .chain(NR_PROGS)
        .chain(A1_PROGS)
        .chain(R1_PROGS.iter().chain(CNT_PROGS))
        .filter(|p| !small_only || p.small)
        .filter(|p| only.as_ref().is_none_or(|o| p.name.contains(o.as_str())))
        .collect()
}

fn verbose() -> bool {
    std::env::var("TR_CORE_V").is_ok()
}

/// Runs `jobs` and compares each result with the interpreter baseline of its program; `Err` lists the divergences.
fn compare_try(jobs: Vec<Job>) -> Result<Vec<(Job, Out)>, String> {
    // (one interpreter baseline per program and pinned seed: the output of a program that prints in `pairs` order follows the seed)
    let mut base = BTreeMap::new();
    let progs: Vec<(String, Option<u32>)> = {
        let mut v: Vec<(String, Option<u32>)> =
            jobs.iter().map(|j| (j.prog.clone(), j.seed)).collect();
        v.sort();
        v.dedup();
        v
    };
    for (j, o) in run_all(
        progs
            .iter()
            .map(|(p, s)| Job {
                seed: *s,
                ..Job::new(p, "off")
            })
            .collect(),
    ) {
        assert!(
            o.ok,
            "baseline {} failed:\n{}\n{}",
            j.prog, o.result, o.stderr
        );
        assert!(
            o.result.contains("STATUS true"),
            "baseline {} did not finish: {}",
            j.prog,
            o.result
        );
        base.insert((j.prog.clone(), j.seed), o.result);
    }
    let res = run_all(jobs);
    let mut bad = Vec::new();
    for (j, o) in &res {
        if verbose() {
            eprintln!("{:<60} {}", j.tag(), o.stats.line());
        }
        if j.ident {
            if let Err(e) = ident_check(o) {
                bad.push(format!("{}: identity: {e}", j.tag()));
            }
        } else if !o.ok {
            bad.push(format!(
                "{}: child failed\n{}\n{}",
                j.tag(),
                o.result,
                tail(&o.stderr)
            ));
        } else if o.result != base[&(j.prog.clone(), j.seed)] {
            bad.push(format!(
                "{}: output differs\n--- interpreter\n{}\n--- run\n{}\n{}",
                j.tag(),
                base[&(j.prog.clone(), j.seed)],
                o.result,
                tail(&o.stderr)
            ));
        }
    }
    if bad.is_empty() {
        Ok(res)
    } else {
        Err(format!(
            "{} failure(s):\n{}",
            bad.len(),
            bad.join("\n=====\n")
        ))
    }
}

fn compare(jobs: Vec<Job>) -> Vec<(Job, Out)> {
    compare_try(jobs).unwrap_or_else(|e| panic!("{e}"))
}

/// The 9.5 identity of an `ident` job: `fetches(off) == fetches(run) + insns(run)` and the same output.
fn ident_check(o: &Out) -> Result<String, String> {
    let line = o
        .result
        .lines()
        .find(|l| l.starts_with("IDENT"))
        .unwrap_or("");
    let num = |k: &str| -> i64 {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(k))
            .and_then(|v| v.parse().ok())
            .unwrap_or(-1)
    };
    let (f0, f1, insns) = (num("off="), num("fetches="), num("insns="));
    if !o.ok || f0 < 0 || f0 != f1 + insns || !line.contains("same_output=true") {
        // (a child killed at the leash has no IDENT line and an empty stderr: say so, section 77.18)
        let why = if line.is_empty() {
            o.result.lines().next().unwrap_or("")
        } else {
            ""
        };
        Err(format!("{line} {} {why}", tail(&o.stderr)))
    } else {
        Ok(format!("off={f0} fetches={f1} insns={insns}"))
    }
}

fn tail(s: &str) -> String {
    let v: Vec<&str> = s.lines().collect();
    v[v.len().saturating_sub(25)..].join("\n")
}

fn report(title: &str, res: &[(Job, Out)]) {
    eprintln!("--- {title}");
    for (j, o) in res {
        eprintln!("{:<24} insns {:<8} {}", j.prog, o.insns, o.stats.line());
    }
}

// ---- the tests ------------------------------------------------------------------------------------------------------

/// Programs whose loops the prototype records and runs natively in `always` mode.
const MUST_TRACE: &[&str] = &[
    "int_sum",
    "float_poly",
    "array_rec",
    "int_rec2",
    "inline_leaf",
    "inline_2",
    "upval_acc",
    "intrinsics",
    "type_entry",
    "type_late",
    "nested_tables",
    "float_forloop",
    "while_repeat",
];

#[test]
fn twins_always_and_on() {
    let progs = selected(false);
    let mut jobs = Vec::new();
    for p in &progs {
        jobs.push(Job::new(p.name, "always"));
        jobs.push(Job::new(p.name, "on2"));
        jobs.push(Job::new(p.name, "on"));
        jobs.push(Job::new(p.name, "t1"));
    }
    let res = compare(jobs);
    report(
        "always (per-program trace statistics)",
        &res.iter()
            .filter(|(j, _)| j.trace == "always")
            .cloned()
            .collect::<Vec<_>>(),
    );
    let all = std::env::var("TR_CORE_ONLY").is_err();
    for (j, o) in &res {
        if j.trace == "t1" {
            assert_eq!(
                o.stats.installed,
                0,
                "{}: trace off must install nothing",
                j.tag()
            );
            assert_eq!(
                o.stats.recorded,
                0,
                "{}: trace off must record nothing",
                j.tag()
            );
        }
        if all && j.trace == "always" && MUST_TRACE.contains(&j.prog.as_str()) {
            assert!(
                o.stats.installed >= 1,
                "{}: no trace installed: {}",
                j.tag(),
                o.stats.line()
            );
            assert!(
                o.stats.entered >= 1,
                "{}: trace never entered: {}",
                j.tag(),
                o.stats.line()
            );
        }
    }
}

#[test]
fn twins_budgets() {
    let mut jobs = Vec::new();
    for p in selected(false) {
        for b in [3, 17, 200] {
            jobs.push(Job::new(p.name, "always").budget(b));
            jobs.push(Job::new(p.name, "on2").budget(b));
        }
    }
    compare(jobs);
}

#[test]
fn twins_options() {
    let variants = [
        "-fold -cse",
        "-fold",
        "-cse",
        "-loop -fwd -abc -sink",
        "-loop",
        "-fwd",
        "-loop -fold",
        "-cse -loop",
        "-fwd +exitstorm=3",
        "-loop +exitstorm=2",
        "+exitstorm=1",
        "+exitstorm=2",
        "+exitstorm=7",
        "+exitstorm=61",
        "+randra=1",
        "+randra=2",
        "+randra=3",
        "+randra=7",
        "+membudget",
        "+tracemove",
        "+verify",
        "+verify +randra=5 +exitstorm=5",
        "+verify -fwd +randra=6",
        "+randra=8 -loop",
    ];
    let mut jobs = Vec::new();
    for p in selected(false) {
        for v in variants {
            let mut j = Job::new(p.name, "always").opts(v);
            // K3a: `+tracemove` copies the whole Lua stack at every trace entry; with the shipped native recursion every level of a recursion to the
            // stack limit (`pm3_rec`, `bf_rec_deep`, `m1_interp`: ~200000 levels) is an entry, so the run is quadratic and hits the 120 s leash.
            // Those programs run the option without native recursion (the stack-move stress of native recursion is `twins_stackmove`).
            if v == "+tracemove"
                && ["pm3_rec", "bf_rec_deep", "m1_interp", "bk_obs2"].contains(&p.name)
            {
                j = j.limits_s("recnat=0,recany=0");
            }
            jobs.push(j);
        }
        jobs.push(Job::new(p.name, "on2").opts("+exitstorm=3 +randra=9"));
    }
    compare(jobs);
}

#[test]
fn twins_emulator_modes() {
    let mut jobs = Vec::new();
    for p in selected(false) {
        jobs.push(Job::new(p.name, "always").opts("+emurun"));
        jobs.push(Job::new(p.name, "always").opts("+emurun +exitstorm=7"));
        jobs.push(Job::new(p.name, "always").opts("+emuverify"));
        jobs.push(Job::new(p.name, "always").opts("+emuverify +exitstorm=5 +membudget"));
    }
    let res = compare(jobs);
    if std::env::var("TR_CORE_ONLY").is_err() {
        let emu: u64 = res
            .iter()
            .filter(|(j, _)| j.opts.contains("+emu"))
            .map(|(_, o)| o.stats.installed)
            .sum();
        assert!(emu > 20, "the emulator modes ran {emu} traces only");
        let verified: u64 = res
            .iter()
            .filter(|(j, _)| j.opts.contains("+emuverify"))
            .map(|(_, o)| o.verified)
            .sum();
        assert!(verified > 1000, "+emuverify compared only {verified} exits");
    }
}

/// PIb: `+emuverify` across the exit kinds that P5c added: generic entry-stub exits (`exitno` tagged with
/// `EXIT_ENTRY`: `type_entry*`, `type_flap` re-enter heads with changed types), rolled-layout first-iteration exits
/// (the extension-slot flag: `inline_exit*`, `tc_livein`, `nested_tables`), and hot diverts (`type_late`, `type_flap`,
/// `+exitstorm`). Without the decoding of the entry flag the verify probe indexed `meta.exits` out of bounds.
#[test]
fn emuverify_entry_rolled_hot() {
    let progs = [
        "type_entry",
        "type_flap",
        "type_late",
        "tc_livein",
        "inline_exit",
        "inline_exit_k",
        "nested_tables",
        "int_sum",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+emuverify"));
            jobs.push(Job::new(p, trace).opts("+emuverify +exitstorm=3 +membudget"));
            jobs.push(Job::new(p, trace).opts("+emuverify").budget(50));
        }
    }
    let res = compare(jobs);
    let verified: u64 = res.iter().map(|(_, o)| o.verified).sum();
    assert!(verified > 500, "+emuverify compared only {verified} exits");
}

#[test]
fn twins_gc_stress() {
    let mut jobs = Vec::new();
    for p in selected(true) {
        for stress in ["1", "2"] {
            jobs.push(Job::new(p.name, "always").env("RUSTYNAIL_GC_STRESS", stress));
            jobs.push(
                Job::new(p.name, "on2")
                    .opts("+exitstorm=7")
                    .env("RUSTYNAIL_GC_STRESS", stress),
            );
        }
    }
    // collector verification on the smallest ones
    for name in ["int_sum", "collectable_stores", "gc_in_loop", "intrinsics"] {
        if selected(true).iter().any(|p| p.name == name) {
            jobs.push(
                Job::new(name, "always")
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_GC_VERIFY", "1"),
            );
        }
    }
    compare(jobs);
}

/// `+exitstorm` with a fused `HREFK` + `HLOAD` that leaves through two exits: the forced exit of the `HLOAD` must sit behind the key compare, or a
/// side trace of that exit reads the node with the key unchecked. The seeds give the trace formation that showed it on 5.4 (wrong sum in
/// `s_laprune`).
#[test]
fn p_exitstorm_fused_hrefk() {
    let mut jobs = Vec::new();
    for seed in [2, 6] {
        jobs.push(Job::new("s_laprune", "on2").opts("+exitstorm=7").seed(seed));
    }
    compare(jobs);
}

#[test]
fn twins_stackmove() {
    let mut jobs = Vec::new();
    // (`pm3_rec`, `r2_rec_deep` and `bf_rec_deep` recurse to the stack limit: quadratic when the stack moves at every helper call; `pm3_rec2` and `r2_rec` cover it;
    // `s83_subtree` and `s89_lzretf` have a stack-overflow case too)
    for p in selected(false).into_iter().filter(|p| {
        p.name != "pm3_rec"
            && p.name != "s83_subtree"
            && p.name != "s89_lzretf"
            && p.name != "r2_rec_deep"
            && p.name != "bf_rec_deep"
            && p.name != "bk_obs2"
    }) {
        jobs.push(Job::new(p.name, "always").env("RUSTYNAIL_JIT_STRESS", "stackmove"));
        jobs.push(
            Job::new(p.name, "always")
                .opts("+tracemove")
                .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
        );
    }
    compare(jobs);
}

#[test]
fn twins_limits_and_caps() {
    let mut jobs = Vec::new();
    for p in selected(false) {
        let mut j = Job::new(p.name, "always");
        j.limits = "maxtrace=1".into();
        jobs.push(j);
        let mut j = Job::new(p.name, "always");
        j.limits = "maxrecord=20,maxsnap=3".into();
        jobs.push(j);
        let mut j = Job::new(p.name, "always");
        j.code_cap = Some(64 << 10);
        jobs.push(j);
        // F2b: linking exits and stitching on, linking off
        for (t, l) in [
            ("always", "nest=2,stitchmin=4"),
            ("on2", "nest=2,stitchmin=4"),
            ("always", "nest=0"),
        ] {
            let mut j = Job::new(p.name, t);
            j.limits = l.into();
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        // a refusal is a counted abort, never a half-installed trace: installed + aborted covers every recording
        assert!(
            o.stats.installed + o.stats.aborted() + o.stats.refused
                >= o.stats.recorded.saturating_sub(1),
            "{}: recordings unaccounted for: {}",
            j.tag(),
            o.stats.line()
        );
    }
}

/// 3.3: the two type-stability patterns and their stable twins (VERBOSE statistics).
#[test]
fn type_stability() {
    // BUNDLE-M M2: the expectations below encode the pre-hoist trace dynamics (`bhoist` is on by default now), so they pin `bhoist=0`;
    // `type_stability_hoisted` restates the type_late expectation under hoisting.
    let run = |p: &str, trace: &str| {
        let r = run_all(vec![Job::new(p, trace).limits_s("bhoist=0")])
            .remove(0)
            .1;
        assert!(r.ok, "{p}: {}", r.stderr);
        eprintln!("{p:<20} [{trace}] {}", r.stats.line());
        r.stats
    };
    for trace in ["always", "on2"] {
        let base_black = run("type_entry_stable", trace);
        let e = run("type_entry", trace);
        // the free peel (a live-in that is an integer at every entry) is never counted: no hot type-guard exit, no
        // re-record, the same single trace as the stable twin, the inner head never Black
        assert_eq!(e.hot_type, 0, "type_entry: hot type-guard exits");
        assert_eq!(e.rerecord, 0, "type_entry: re-records");
        assert_eq!(
            e.installed, base_black.installed,
            "type_entry: traces vs twin"
        );
        assert_eq!(
            e.blacklisted, base_black.blacklisted,
            "type_entry: a head went Black"
        );
        assert!(
            e.entered >= 500,
            "type_entry: the trace is not running: {}",
            e.line()
        );
        let s = run("type_entry_stable", trace);
        // (F3: the loop that fills the table, `t[j] = ...` past the array part, is traced too: one more trace)
        assert!(
            (1..=2).contains(&(s.installed - s.nest_roots)),
            "stable twin keeps one trace (besides nest roots, F2b, and the fill loop, F3)"
        );
        assert_eq!((s.rerecord, s.hot_type), (0, 0));
        // type_late: the hot type-guard exit of the peeled root gets a side trace (F2a); the root and its side trace
        // then ping-pong, which the ineffective-trace rule (Q2) ends with exactly one re-record
        let sl = run("type_late_stable", trace);
        let l = run("type_late", trace);
        assert!(
            (1..=2).contains(&(sl.installed - sl.nest_roots)),
            "type_late_stable keeps one trace (besides the fill loop, F3)"
        );
        assert_eq!((sl.rerecord, sl.hot_type), (0, 0));
        assert_eq!(
            l.rerecord,
            1,
            "type_late: exactly one re-record: {}",
            l.line()
        );
        assert_eq!(
            l.hot_type, 0,
            "type_late: the type-guard exit gets a side trace"
        );
        assert_eq!(l.ineffective, 1, "type_late: the ping-pong is cut by Q2");
        assert!(
            l.side_installed >= 1,
            "type_late: a side trace: {}",
            l.line()
        );
        // (+ the loop that fills the table, F3)
        assert_eq!(
            l.installed - l.nest_roots,
            3,
            "type_late: the integer trace and the float trace, and the fill loop"
        );
        assert_eq!(
            l.blacklisted, sl.blacklisted,
            "type_late: a head went Black"
        );
        assert!(
            l.entered >= 300,
            "type_late: the float trace is not running: {}",
            l.line()
        );
        // a head whose type keeps flipping is re-recorded three times and then goes Black
        let f = run("type_flap", trace);
        let fs = run("type_late_stable", trace);
        // (before F2a: 4; the side traces absorb part of the flips, the head still ends Black)
        assert!(
            f.rerecord >= 2,
            "type_flap: re-records before Black: {}",
            f.line()
        );
        assert!(
            f.blacklisted > fs.blacklisted,
            "type_flap: the head goes Black: {}",
            f.line()
        );
    }
}

/// BUNDLE-M M2: `type_late` with `bhoist=1` (the default). The hoisted pre-roll guards change the dynamics: the integer root's type-guard exit is
/// handled by side traces (their recording aborts with `LeaveFrame` more often), the ping-pong never reaches the ineffective-trace rule (`rerec 0`), but
/// the intent is the same: the float phase is covered by an installed side trace or re-recorded trace, runs natively, no head goes Black, no hot type-guard exit remains.
#[test]
fn type_stability_hoisted() {
    for trace in ["always", "on2"] {
        let run = |p: &str| {
            let r = run_all(vec![Job::new(p, trace).limits_s("bhoist=1")])
                .remove(0)
                .1;
            assert!(r.ok, "{p}: {}", r.stderr);
            r.stats
        };
        let sl = run("type_late_stable");
        let l = run("type_late");
        assert_eq!((sl.rerecord, sl.hot_type), (0, 0));
        assert!(
            l.rerecord <= 1,
            "type_late (hoisted): at most one re-record: {}",
            l.line()
        );
        assert_eq!(
            l.hot_type,
            0,
            "type_late (hoisted): the type-guard exit gets a side trace: {}",
            l.line()
        );
        assert!(
            l.side_installed >= 1,
            "type_late (hoisted): a side trace: {}",
            l.line()
        );
        assert_eq!(
            l.blacklisted,
            sl.blacklisted,
            "type_late (hoisted): a head went Black: {}",
            l.line()
        );
        assert!(
            l.entered >= 300,
            "type_late (hoisted): the float trace is not running: {}",
            l.line()
        );
        assert!(
            l.installed - l.nest_roots <= 3,
            "type_late (hoisted): no trace explosion: {}",
            l.line()
        );
    }
}

/// F2b: nests. The outer loop's recording reaches the head of the inner loop, which has a root trace, and ends with a
/// link into it (`nest roots` >= 1); the same programs with `nest=0` record no nest root (mutants `nest_link_never`,
/// `side_untraced_retry`: the exits of the inner loop wait for the outer trace and then get side traces that link back).
#[test]
fn nest_links() {
    for trace in ["always", "on2"] {
        for p in ["nest_mandel", "nest_types", "nest_flush", "nest_dep"] {
            let with = run_all(vec![Job::new(p, trace).opts("+verify")])
                .remove(0)
                .1;
            assert!(with.ok, "{p} [{trace}]: {}", with.stderr);
            let mut j = Job::new(p, trace).opts("+verify");
            j.limits = "nest=0".into();
            let without = run_all(vec![j]).remove(0).1;
            assert!(without.ok, "{p} [{trace}] nest=0: {}", without.stderr);
            eprintln!(
                "{p:<14} [{trace}] {} (nest=0: {})",
                with.stats.line(),
                without.stats.line()
            );
            assert_eq!(
                without.stats.nest_roots, 0,
                "{p}: nest=0 records no nest root"
            );
            assert!(
                with.stats.nest_roots >= 1,
                "{p} [{trace}]: no nest root: {}",
                with.stats.line()
            );
            if p == "nest_mandel" {
                // the inner loop's exits continue in side traces that link to the outer trace
                assert!(
                    with.stats.side_installed >= 2,
                    "{p} [{trace}]: {}",
                    with.stats.line()
                );
            }
        }
    }
}

/// F2b: linking exits (`nest=2`: the caller's trace materialises an inlined callee's frame and continues in the callee's
/// loop trace) and stitching at C calls (`stitchmin=4`). Mutants `frame_link_never`, `frame_link_cell_ignored` (the exit
/// lands at the tier-1 label: the callee's trace is entered less often), `stitch_never`.
#[test]
fn frame_links_and_stitches() {
    for trace in ["always", "on2"] {
        for p in ["nest_frame_scan", "nest_frame_pixel"] {
            let mut j = Job::new(p, trace).opts("+verify");
            // (BUNDLE-S: `loopany=0`: with the process default a callee `while` loop is unrolled into the caller instead of linked, which is what this test is not about)
            j.limits = "nest=2,loopany=0,retf=2".into();
            let with = compare(vec![j]).remove(0).1;
            assert!(with.ok, "{p} [{trace}]: {}", with.stderr);
            let mut j = Job::new(p, trace).opts("+verify");
            j.limits = "nest=1,loopany=0,retf=2".into();
            let without = run_all(vec![j]).remove(0).1;
            assert!(without.ok, "{p} [{trace}] nest=1: {}", without.stderr);
            eprintln!(
                "{p:<18} [{trace}] {} (nest=1: {})",
                with.stats.line(),
                without.stats.line()
            );
            assert_eq!(
                without.stats.frame_links, 0,
                "{p}: nest=1 records no linking exit"
            );
            assert!(
                with.stats.frame_links >= 1,
                "{p} [{trace}]: no linking exit: {}",
                with.stats.line()
            );
            // the callee's loop trace is entered from the caller's trace (through the cell): per outer iteration the
            // caller's trace and the callee's are both entered, against the callee's alone without the link (the mutant
            // `frame_link_cell_ignored` lands in tier 1 behind the callee's head and enters only the caller's)
            assert!(
                2 * with.stats.entered >= 3 * without.stats.entered,
                "{p} [{trace}]: the linked trace is not entered through the link: {} vs {}",
                with.stats.entered,
                without.stats.entered
            );
        }
        let mut j = Job::new("nest_stitch", trace).opts("+verify");
        j.limits = "stitchmin=4,libcall=7".into(); // (BUNDLE-R: `string.rep` is recorded by default now; the program wants a C call that stitches)
        let with = compare(vec![j]).remove(0).1;
        assert!(with.ok, "nest_stitch [{trace}]: {}", with.stderr);
        eprintln!("nest_stitch [{trace}] {}", with.stats.line());
        assert!(
            with.stats.stitches >= 1,
            "nest_stitch [{trace}]: no stitching trace: {}",
            with.stats.line()
        );
        let mut j = Job::new("nest_stitch", trace).opts("+verify");
        j.limits = "stitchmin=0,libcall=7".into();
        let off = run_all(vec![j]).remove(0).1;
        assert!(off.ok, "nest_stitch [{trace}] stitchmin=0: {}", off.stderr);
        assert_eq!(off.stats.stitches, 0, "stitchmin=0 stitches nothing");
    }
}

/// F2b (acceptance): a link enters the target's entry with its guards re-checked. The inner loop of `nest_tr6d` is entered
/// from the outer trace through the head's dispatch cell while the closure it calls changes between phases; the result
/// equals the interpreter's in every mode. (The recorder rule behind TR6d and the mutant `entry_guard_past_store` are
/// tested for nest roots at record level: `tr_record_calls::nest_root_shape_and_entry_guard_rules`.)
#[test]
fn link_enters_target_with_guards_rechecked() {
    let mut jobs = Vec::new();
    for t in ["always", "on2"] {
        for o in ["", "+exitstorm=3", "+verify"] {
            jobs.push(Job::new("nest_tr6d", t).opts(o));
        }
    }
    let clean = compare(jobs);
    assert!(
        clean.iter().any(|(_, o)| o.stats.nest_roots >= 1),
        "no nest root: {:?}",
        clean
            .iter()
            .map(|(_, o)| o.stats.line())
            .collect::<Vec<_>>()
    );
}

/// F2b: numeric `for` loops in a nest (`FORPREP` recorded for steps 1, -1, 3 and skipped loops; float loops and limits
/// are `Nyi`; side traces continue behind a loop that ends). Mutants `forprep_step_guard_skip`, `side_forloop_end_abort`.
#[test]
fn nest_for_loops() {
    for trace in ["always", "on2"] {
        let r = compare(vec![Job::new("nest_for_for", trace).opts("+verify")])
            .remove(0)
            .1;
        assert!(r.ok, "nest_for_for [{trace}]: {}", r.stderr);
        eprintln!("nest_for_for [{trace}] {}", r.stats.line());
        assert!(
            r.stats.nest_roots >= 1,
            "nest_for_for [{trace}]: {}",
            r.stats.line()
        );
        assert_eq!(
            r.stats.side_aborts.get("LeaveLoop").copied().unwrap_or(0),
            0,
            "{}",
            r.stats.line()
        );
        let r = run_all(vec![Job::new("nest_float_limit", trace)])
            .remove(0)
            .1;
        assert!(r.ok, "nest_float_limit [{trace}]: {}", r.stderr);
    }
}

/// P-F: loops with a run-time step (not a `LOADI` / `LOADK` literal right before the `FORPREP`) are traced with the
/// invariant step (`FORLOOP`) and a sign guard plus a variable divisor (`FORPREP` of a side trace); both signs, skipped
/// loops, huge steps and the error cases run identically. Mutants `forprep_var_sign_skip`, `forprep_step_always_var`.
#[test]
fn pf_variable_step_loops() {
    for trace in ["always", "on2"] {
        for opts in ["+verify", "", "+exitstorm=3"] {
            let r = compare(vec![Job::new("pf_var_step", trace).opts(opts)])
                .remove(0)
                .1;
            assert!(r.ok, "pf_var_step [{trace}] {opts}: {}", r.stderr);
            eprintln!("pf_var_step [{trace}] {opts}: {}", r.stats.line());
        }
        let r = compare(vec![Job::new("pf_var_step", trace).budget(17)])
            .remove(0)
            .1;
        assert!(r.ok);
    }
    // the sieve shape: the inner loop (step = the outer index) is one trace for all runs: no ineffective flush of it, no
    // blacklist. `sidemin=4` is the process default (P-F); the harness default is 0
    let mut j = Job::new("sieve_rounds", "on2");
    j.limits = "sidemin=4".into();
    let r = run_all(vec![j]).remove(0).1;
    assert!(r.ok, "{}", r.stderr);
    eprintln!("sieve_rounds [on2 sidemin=4] {}", r.stats.line());
    assert!(
        r.stats.blacklisted == 0 && r.stats.ineffective <= 1 && r.stats.installed <= 9,
        "sieve_rounds: {}",
        r.stats.line()
    );
    assert_eq!(
        r.stats.aborts.get("Identical").copied().unwrap_or(0),
        0,
        "{}",
        r.stats.line()
    );
    assert!(
        r.stats.side_aborts.get("SideShort").copied().unwrap_or(0) >= 1,
        "no SideShort abort: {}",
        r.stats.line()
    );
    // with no minimum the `FORPREP` of the inner loop is recorded in side traces: a run-time step must not make one side
    // trace per outer iteration (each guarded to its own step)
    let r = run_all(vec![Job::new("sieve_rounds", "on2")]).remove(0).1;
    assert!(r.ok, "{}", r.stderr);
    eprintln!("sieve_rounds [on2] {}", r.stats.line());
    assert!(
        r.stats.side_recorded <= 12,
        "sieve_rounds: {}",
        r.stats.line()
    );
}

/// P-L: an exit whose snapshot reads every scratch register still gets an inline stub (the exit counter lives in memory:
/// `cmp [ctr], hot-1; je divert; add [ctr], 1`), and its counter still reaches the hot threshold: the hot exit is handled
/// (a side recording is attempted at the vararg call) and the output is the interpreter's. Mutants
/// `exit_mem_counter_no_divert`, `exit_mem_counter_no_count`.
#[test]
fn pl_exit_counter_in_memory_without_a_free_register() {
    for trace in ["always", "on2"] {
        for opts in ["", "+verify"] {
            let r = compare(vec![Job::new("pl_varargs_exit", trace).opts(opts)])
                .remove(0)
                .1;
            assert!(r.ok, "pl_varargs_exit [{trace}] {opts}: {}", r.stderr);
            eprintln!("pl_varargs_exit [{trace}] {opts}: {}", r.stats.line());
            assert!(
                r.stats.side_recorded >= 1,
                "pl_varargs_exit [{trace}] {opts}: the hot exit was never handled: {}",
                r.stats.line()
            );
        }
    }
}

/// P-N: `%` / `//` by a constant power of two are an AND / an arithmetic shift; the result is the interpreter's for
/// every sign (trace modes `always`, `on2`, with `+verify`). Mutants `mod_pow2_mask_k`, `idiv_pow2_logical`.
#[test]
fn pn_pow2_divmod() {
    for trace in ["always", "on2"] {
        for opts in ["", "+verify"] {
            let r = compare(vec![Job::new("pn_pow2_divmod", trace).opts(opts)])
                .remove(0)
                .1;
            assert!(r.ok, "pn_pow2_divmod [{trace}] {opts}: {}", r.stderr);
        }
    }
}

/// P-V: `s:method` through the string metatable is a guarded constant resolution in traces; the metatable, its `__index`, the
/// table behind it and its methods are changed mid-loop (trace modes `always`, `on2`, with and without `+verify`). Mutant
/// `strmt_flush_skip`.
#[test]
fn pv_string_methods() {
    for trace in ["always", "on2"] {
        for opts in ["", "+verify"] {
            // (K3b: `hdrlib=0` is the row that detects `strmt_flush_skip`: with the shipped `hdrlib=2` the stale constant is not observable on this program)
            for lim in ["", "hdrlib=0"] {
                let r = compare(vec![Job::new("pv_string_methods", trace)
                    .opts(opts)
                    .limits_s(lim)])
                .remove(0)
                .1;
                assert!(
                    r.ok,
                    "pv_string_methods [{trace}] {opts} {lim}: {}",
                    r.stderr
                );
            }
        }
    }
}

/// P-O: `pcall` / `xpcall` of a Lua closure is a trace construct whose body's guards exit before the call (trace modes `always`,
/// `on2`, with and without `+verify`). Mutants `pcall_impure_ignored`,
/// `pcall_shift_off`, `pcall_ccalls_skip`, `pcall_room_skip`, `ccalls_guard_off`.
#[test]
fn po_protected_calls() {
    for trace in ["always", "on2"] {
        for opts in ["", "+verify"] {
            let r = compare(vec![Job::new("po_protected_calls", trace).opts(opts)])
                .remove(0)
                .1;
            assert!(r.ok, "po_protected_calls [{trace}] {opts}: {}", r.stderr);
            assert!(
                r.stats.entered >= 1,
                "po_protected_calls [{trace}] {opts}: trace never entered: {}",
                r.stats.line()
            );
        }
    }
}

/// BUNDLE-G2: the C-stack guard of an inlined `pcall` is hoisted out of the loop body (checked once per entry): the loop is entered from
/// shallow and from deep `pcall` recursion, in every trace mode with `+verify`, exit storms and the stack-move stress. Mutant `g2_ccalls_no_hoist`
/// (an IR test, `tr_record_calls::g2_ccalls_guard_is_hoisted`, detects it) and `ccalls_guard_off` / `pcall_ccalls_skip`.
#[test]
fn g2_pcall_depth() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("g2_pcall_depth", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        jobs.push(Job::new("g2_pcall_depth", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" {
            assert!(
                o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// BUNDLE-H1: the limits a process (`rnlua`) runs with that matter for recursion and frame side traces (the struct defaults of the tests
/// have none of them).
const H1_PROC: &str = "recnat=1,recany=1,siderooms=1,nilstore=1,siderooms=1,typesides=1,ineffcover=1,sidemin=4,fnroot=1";

/// T5 (docs/JIT_TRACE.md section 48): the limits the T5 programs run with (`t5=7`: reads, stores into present keys, insertions of object keys).
const T5_LIM: &str = "t5=7";

/// T5: object keys (`HREFV` object form, the absence proof, `HSTORE`, `TSET` with an object key) in every trace mode with `+verify`, exit storms,
/// small budgets, the stack-move stress, the optimiser off, each bit of the knob alone and with the knob off. Detector of the mutants
/// `hrefo_lsize_skip`, `hrefo_hash_64`, `hrefo_nil_meta_skip`, `hrefo_abs_meta_skip`, `hrefo_abs_lsize_skip`, `tset_key_tag_int`.
#[test]
fn t5_object_keys() {
    let progs = [
        "t5_get_present",
        "t5_get_absent",
        "t5_nilvalue_meta",
        "t5_set_present",
        "t5_insert",
        "t5_havlak_shape",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
                ("-loop", 0),
                ("-fwd", 0),
            ] {
                let mut j = Job::new(p, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                j.limits = T5_LIM.into();
                jobs.push(j.clone());
                j.limits = format!("{H1_PROC},{T5_LIM}");
                jobs.push(j);
            }
            let mut j = Job::new(p, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
            j.limits = T5_LIM.into();
            jobs.push(j);
        }
        for lim in ["t5=1", "t5=3", "t5=0"] {
            let mut j = Job::new(p, "always").opts("+verify");
            j.limits = lim.into();
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.limits == T5_LIM && j.env.is_empty() {
            assert!(
                o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// T7 (docs/JIT_TRACE.md section 48.6): function-entry roots of short functions. The limits `fnpromow=0` makes a promoted head record at once. With `t7=1` the
/// head of a short leaf method (shorter than `fnmin`) gets a root trace (`installed` goes up; `t7=0`: none), the output is the interpreter's in every
/// mode (`+verify`, exit storm, small budgets, stack-move stress, GC stress, all four `t7` classes, the static-leaf bit). Detector of `t7_fnmin_kept`.
#[test]
fn t7_leaf_roots() {
    let mut jobs = Vec::new();
    for p in ["t7_towers", "t7_accessors"] {
        for trace in ["always", "on2", "on"] {
            for lim in [
                "fnpromow=0,t7=0",
                "fnpromow=0,t7=1",
                "fnpromow=0,t7=2",
                "fnpromow=0,t7=3",
                "fnpromow=0,t7=5",
                "fnpromow=0,t7=9",
                "fnpromow=0,t7=13",
            ] {
                let mut j = Job::new(p, trace).opts("+verify");
                j.limits = lim.into();
                jobs.push(j);
            }
            for (opts, budget) in [("+exitstorm=3 +verify", 0), ("", 17)] {
                let mut j = Job::new(p, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                j.limits = "fnpromow=0,t7=1".into();
                jobs.push(j);
            }
            let mut j = Job::new(p, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
            j.limits = "fnpromow=0,t7=1".into();
            jobs.push(j);
        }
        for stress in ["1", "2"] {
            let mut j = Job::new(p, "on2").env("RUSTYNAIL_GC_STRESS", stress);
            j.limits = "fnpromow=0,t7=1".into();
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    let installed = |prog: &str, trace: &str, lim: &str| -> u64 {
        res.iter()
            .find(|(j, _)| {
                j.prog == prog
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map_or(0, |(_, o)| o.stats.installed)
    };
    // (the roots of the short leaf methods of `t7_towers`; the leaf-only bit changes nothing there: its methods hold `error` calls)
    let more = ["always", "on2", "on"].iter().any(|tr| {
        installed("t7_towers", tr, "fnpromow=0,t7=1")
            > installed("t7_towers", tr, "fnpromow=0,t7=0")
    });
    assert!(more, "t7=1 installed no root of a short leaf method");
    for tr in ["always", "on2", "on"] {
        assert_eq!(
            installed("t7_towers", tr, "fnpromow=0,t7=9"),
            installed("t7_towers", tr, "fnpromow=0,t7=0"),
            "{tr}: the leaf-only bit admits a function that holds calls"
        );
    }
}

/// T5: object keys under GC stress 1 and 2 (the key barrier of the `TSET` insertion, the value barrier of the `HSTORE`, weak-keyed tables).
#[test]
fn t5_gc_stress() {
    let mut jobs = Vec::new();
    for stress in ["1", "2"] {
        for trace in ["always", "on2"] {
            let mut j = Job::new("t5_gc_small", trace).env("RUSTYNAIL_GC_STRESS", stress);
            j.limits = T5_LIM.into();
            jobs.push(j);
        }
        for mode in ["gen", "inc"] {
            let mut j = Job::new("t5_gc_small", "always")
                .env("RUSTYNAIL_GC_STRESS", stress)
                .env("TR_CORE_GCMODE", mode);
            j.limits = T5_LIM.into();
            jobs.push(j);
        }
    }
    let mut j = Job::new("t5_gc_small", "always")
        .env("RUSTYNAIL_GC_STRESS", "2")
        .env("RUSTYNAIL_GC_VERIFY", "1");
    j.limits = T5_LIM.into();
    jobs.push(j);
    compare(jobs);
}

/// T5: one trace serves every object key of a big hash part: the exits of a loop over 200 present keys stay a handful (a wrong main position or
/// a walk that stops early is a miss, an exit per key). Detector of `hrefo_hash_64`.
#[test]
fn t5_object_keys_do_not_exit_per_key() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        let mut j = Job::new("t5_many_keys", trace).opts("+verify");
        j.limits = T5_LIM.into();
        jobs.push(j);
    }
    let res = compare(jobs);
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 1,
            "{} {}: {}",
            j.prog,
            j.trace,
            o.stats.line()
        );
        assert!(
            o.stats.exits < 400,
            "{} {} {}: too many exits: {}",
            j.prog,
            j.trace,
            j.opts,
            o.stats.line()
        );
    }
}

/// BUNDLE-H1: integer keys in the hash part on traces (`HREFV` integer form) in every trace mode with `+verify`, exit storms, small budgets,
/// the stack-move stress, the optimiser off, and with the feature off (`RUSTYNAIL_JIT_HASHINT=0`). Detector of the mutants `hrefi_mod_size`,
/// `hrefi_lsize_skip`, `hashint_nil_meta_skip`, `hashint_newindex_skip`.
#[test]
fn h1_hash_int_keys() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 17),
            ("-loop", 0),
            ("-fwd", 0),
        ] {
            let mut j = Job::new("h1_hash_int", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j.clone());
            // (the limits of a process: nil-valued nodes are stored into on traces)
            j.limits = H1_PROC.into();
            jobs.push(j);
        }
        jobs.push(Job::new("h1_hash_int", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
        jobs.push(Job::new("h1_hash_int", trace).env("RUSTYNAIL_JIT_HASHINT", "0"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// H1b (CP5): the absent integer-key read in traces (`Rec::int_absent`: metatable guard, `key - 1 >=u asize`, node-count guard, integer
/// `HREFV` with `HREF_ABS`) in every trace mode with `+verify`, exit storms, small budgets, stack-move stress, the optimiser off, the
/// limits of a process (recursion traces: the binary-tree leaf), and with the integer hash path off. Detector of `iabs_meta_skip`,
/// `iabs_array_guard_skip`, `iabs_lsize_skip` (with the record-level test `h1b_absent_int_key_records_its_guards`), `habs_found_ignored`.
#[test]
fn h1b_int_absent() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 17),
            ("-loop", 0),
            ("-fwd", 0),
        ] {
            let mut j = Job::new("h1b_int_absent", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j.clone());
            j.limits = H1_PROC.into();
            jobs.push(j);
        }
        jobs.push(Job::new("h1b_int_absent", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
        jobs.push(Job::new("h1b_int_absent", trace).env("RUSTYNAIL_JIT_HASHINT", "0"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// H1b (CP5): the binary_trees leaf (`tree[1]` on `{}`) records as an absent-key read, so the leaf exit of `ItemCheck`'s recursion root gets a
/// side trace instead of staying a blacklisted exit into tier 1 (the process limits; same output in every mode).
#[test]
fn h1b_binary_tree_leaf_side_trace() {
    let mut j = Job::new("h1b_bintree", "on");
    j.limits = H1_PROC.into();
    let mut j2 = Job::new("h1b_bintree", "on2").opts("+verify");
    j2.limits = H1_PROC.into();
    let res = compare(vec![
        j,
        j2,
        Job::new("h1b_bintree", "always").opts("+verify"),
    ]);
    for (j, o) in &res {
        if !j.limits.is_empty() {
            assert!(
                o.stats.side_installed >= 1,
                "{} [{}]: the leaf got no side trace: {}",
                j.prog,
                j.trace,
                o.stats.line()
            );
        }
    }
}

/// BUNDLE-H1: one trace serves every integer key of a big hash part: the exits of a loop over 200 hash keys stay a handful (a wrong main
/// position or a walk that stops early is a miss, an exit per key). Detector of `hrefi_mod_size`.
#[test]
fn h1_int_keys_do_not_exit_per_key() {
    let res = compare(vec![
        Job::new("h1_hash_int_many", "always").opts("+verify"),
        Job::new("h1_hash_int_many", "always"),
        Job::new("h1_hash_int_many", "on2"),
    ]);
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 1,
            "{} {}: {}",
            j.prog,
            j.trace,
            o.stats.line()
        );
        // (one exit per leave of the inner loop: about 100; a miss per key would be 8000)
        assert!(
            o.stats.exits < 300,
            "{} {} {}: too many exits: {}",
            j.prog,
            j.trace,
            j.opts,
            o.stats.line()
        );
    }
}

/// BUNDLE-H1: the thresholds of the frame side traces of function-entry / continuation families: `fck` (an exit gets its side trace at
/// `fck` times the hot-exit count) and `framemin` (no side trace of fewer bytecodes that ends at a stitching exit). Detector of the mutants
/// `fck_ignored` and `framemin_ignored`: an unreachable threshold records fewer side traces than none.
#[test]
fn h1_frame_side_thresholds() {
    let job = |lim: &str| {
        let mut j = Job::new("h1_towers_piles", "always").opts("+verify");
        // (K3: `fretry=0`: the retry of a short attempt is exempt from `framemin`, which this test is about)
        j.limits = format!("{H1_PROC},fretry=0,{lim}");
        j
    };
    let res = compare(vec![
        job("fck=1,framemin=0"),
        job("fck=1024,framemin=0"),
        job("fck=1,framemin=100000"),
    ]);
    let rec = |i: usize| res[i].1.stats.side_recorded;
    assert!(
        rec(0) > rec(1),
        "an unreachable fck still records side traces ({} vs {}): {}",
        rec(0),
        rec(1),
        res[1].1.stats.line()
    );
    assert!(
        rec(0) > rec(2),
        "an unreachable framemin still records side traces ({} vs {}): {}",
        rec(0),
        rec(2),
        res[2].1.stats.line()
    );
}

/// BUNDLE-H1: towers with a key-0 pile: the exits inside inlined frames of function-entry / continuation traces get side traces with virtual
/// frames (`fcfn`), in every trace mode with `+verify`, exit storms, small budgets, low `fck` / `framemin` (every exit gets one). Detector of the mutants `fcfn_cells_off` / `fcfn_family_excluded` (no side trace recorded in those families).
#[test]
fn h1_towers_frame_sides() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for (opts, lim) in [
            ("", ""),
            ("+verify", ""),
            ("+exitstorm=3 +verify", ""),
            ("+verify", "fck=1,framemin=0"),
            ("+verify", "fck=2,framemin=3"),
            ("+verify", "fck=1,framemin=0,unroll=4,maxdepth=6"),
        ] {
            let mut j = Job::new("h1_towers_piles", trace).opts(opts);
            j.limits = format!("{H1_PROC},{lim}");
            jobs.push(j);
        }
        for b in [1, 17] {
            let mut j = Job::new("h1_towers_piles", trace).budget(b);
            j.limits = format!("{H1_PROC},fck=1,framemin=0");
            jobs.push(j);
        }
        let mut j = Job::new("h1_towers_piles", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = format!("{H1_PROC},fck=1,framemin=0");
        jobs.push(j);
    }
    let res = compare(jobs);
    let rec = |lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.trace == "always" && j.opts == "+verify" && j.limits == format!("{H1_PROC},{lim}")
            })
            .map(|(_, o)| o.stats.side_recorded)
            .unwrap()
    };
    assert!(
        rec("fck=1,framemin=0") >= 30,
        "h1_towers_piles: the frame cells of function-entry / recursion traces record side traces ({})",
        rec("fck=1,framemin=0")
    );
}

/// H3-A: an exit that is blacklisted (it will never get a side trace) is not reported to the exit handler any more: the frame-materialising
/// stub of an unattached frameful exit diverted every `hot_exit`-th exit to the handler, which had nothing to do for a blacklisted one (queens:
/// 94% of the handler calls). The counter of a blacklisted exit carries `EXIT_BLACK_BIT`, which the stub's periodic test masks in. Detector of
/// the mutant `black_exit_report` (the bit is never set: every blacklisted exit is still reported).
#[test]
fn h3_black_exits_not_reported() {
    let mut jobs = Vec::new();
    // (BUNDLE-VA: with the shipped `sidenest=1` the frameful exits of these programs link instead of using the materialising stub, so no blacklisted
    // exit reaches the handler even with the mutant; `sidenest=0` restores the stub path: 2287 reports of `be_queens` with the mutant)
    for (name, trace) in [("be_queens", "on"), ("h1_towers_piles", "on")] {
        for extra in ["", ",sidenest=0"] {
            let mut j = Job::new(name, trace);
            j.limits = format!("{H1_PROC}{extra}");
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    let mut total = 0;
    for (j, o) in &res {
        assert!(o.ok, "{} {}: {}", j.prog, j.limits, o.stderr);
        total += o.stats.exits;
        assert_eq!(
            o.stats.black_handled,
            0,
            "{} {}: blacklisted exits reached the handler: {}",
            j.prog,
            j.limits,
            o.stats.line()
        );
    }
    assert!(total > 10000, "the programs exit through traces ({total})");
}

/// P-X: a trace exit lands on a tier-1 label whose register types were derived from the straight-line code before it
/// (`lower`: `land_checks`): the float case of `%` / `//` that tier 1 exits on is handled by the trace, so the label verifies
/// the tags (trace modes `always`, `on2`, with and without `+verify`). Mutant `land_type_check_skip`.
#[test]
fn px_typed_landing_labels() {
    for trace in ["always", "on2"] {
        for opts in ["", "+verify"] {
            let r = compare(vec![Job::new("px_typed_landing", trace).opts(opts)])
                .remove(0)
                .1;
            assert!(r.ok, "px_typed_landing [{trace}] {opts}: {}", r.stderr);
            assert!(
                r.stats.side_recorded >= 1,
                "px_typed_landing [{trace}] {opts}: {}",
                r.stats.line()
            );
        }
    }
}

/// P-M4: the P-X landing rule on the native-recursion paths (`recnat=1`): floats in an argument / a result behind the int-only
/// partial-leaf templates `%`, `//`, `&`, `|`, with traces `always`/`on2`, `+verify`, `+emurun`, a deeper unroll, small budgets.
/// Mutant `land_type_check_skip` must be caught by it as well.
#[test]
fn pm4_recursion_typed_landing() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for opts in ["", "+verify", "+emurun", "+exitstorm=3 +verify"] {
            for lim in ["recnat=1", "recnat=1,unroll=4,maxdepth=6"] {
                let mut j = Job::new("px_rec_landing", trace).opts(opts);
                j.limits = lim.into();
                jobs.push(j);
            }
        }
        for b in [1, 17] {
            let mut j = Job::new("px_rec_landing", trace).budget(b);
            j.limits = "recnat=1".into();
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    for (j, o) in res.iter().filter(|(j, _)| !j.opts.contains("emurun")) {
        // (under `+emurun` the emulator refuses the native self-call / return tails: `Compile(emu-unsupported)`, nothing runs)
        assert!(
            o.stats.entered >= 1 || o.stats.exits > 0,
            "px_rec_landing [{}] {}: no trace ran: {}",
            j.trace,
            j.opts,
            o.stats.line()
        );
    }
    // (the side recordings at the float iterations are what puts the exits mid-block)
    assert!(
        res.iter()
            .any(|(j, o)| j.trace == "always" && j.opts.is_empty() && o.stats.side_recorded >= 1),
        "px_rec_landing: no side trace recorded"
    );
}

/// P-M4: an inner entry (native return / push) books no entry, so a failing entry check there must not be taken for the failure
/// of a booked entry (stale first-iteration word: `entry_ok` wrapped to 2^32-1 and `entered` read ~4e9 per head). The sum of
/// `entry_ok` of a short program stays far below that. Mutant `rec_inner_first_stale`.
#[test]
fn pm4_recursion_entry_counters() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for opts in ["", "+verify"] {
            let mut j = Job::new("pm4_rec_counters", trace).opts(opts);
            // (`deepprobe=0`: the program's loop is a deep site; the stale-word case needs the formation of its first closed recording,
            // docs/JIT_TRACE.md section 38.7)
            j.limits = "recnat=1,deepprobe=0".into();
            jobs.push(j);
        }
    }
    for (j, o) in &compare(jobs) {
        assert!(
            o.stats.entered < 1 << 24,
            "pm4_rec_counters [{}] {}: entry counters wrapped: {}",
            j.trace,
            j.opts,
            o.stats.line()
        );
    }
}

/// F2a: programs whose hot exits must produce a side trace that runs (7.8, 7.9).
const MUST_SIDE: &[&str] = &[
    "side_branch",
    "side_nested",
    "side_entry0",
    "side_entry0_mixed",
    "side_midblock",
    "side_calls",
    "side_to_other_head",
    "side_poly_types",
    "side_many",
    "type_entry",
];

/// F2a: every program of `MUST_SIDE` installs a side trace, and the side trace RUNS: with `+verify` a side trace counts
/// its executions like a loop counts iterations, so the counter exceeds the one of a run without side traces
/// (`maxside=0`, the prototype's policy). `side_untraced_head` reaches a head without a trace (7.8: abort).
#[test]
fn side_traces_install_and_run() {
    for trace in ["always", "on2"] {
        for p in MUST_SIDE {
            let with = run_all(vec![Job::new(p, trace).opts("+verify")])
                .remove(0)
                .1;
            assert!(with.ok, "{p} [{trace}]: {}", with.stderr);
            let mut j = Job::new(p, trace).opts("+verify");
            j.limits = "maxside=0".into();
            let without = run_all(vec![j]).remove(0).1;
            assert!(without.ok, "{p} [{trace}] maxside=0: {}", without.stderr);
            eprintln!(
                "{p:<20} [{trace}] iterations {} (maxside=0: {}) {}",
                with.iterations,
                without.iterations,
                with.stats.line()
            );
            assert_eq!(
                without.stats.side_recorded, 0,
                "{p}: maxside=0 records nothing"
            );
            assert!(
                with.stats.side_installed >= 1,
                "{p} [{trace}]: no side trace: {}",
                with.stats.line()
            );
            if *p == "side_entry0_mixed" {
                // the prelude hands the entries it cannot serve (float accumulator) to the root trace: the root is
                // entered as often as without it (mutant `prelude_no_chain`: those runs stay in tier 1)
                assert!(
                    with.stats.entered + 8 >= without.stats.entered,
                    "{p} [{trace}]: root entered {} times, {} without the prelude",
                    with.stats.entered,
                    without.stats.entered
                );
            }
            assert!(
                with.iterations > without.iterations,
                "{p} [{trace}]: the side trace never ran ({} vs {} iterations): {}",
                with.iterations,
                without.iterations,
                with.stats.line()
            );
        }
    }
    // side traces shorter than `sidemin` are refused (the default is 8; the harness runs the twins with 0)
    for trace in ["always", "on2"] {
        let mut j = Job::new("side_branch", trace);
        j.limits = "sidemin=1000,retf=2".into(); // (a side recording that popped into its caller ends with a stitching exit that `sidemin` does not measure)
        let r = run_all(vec![j]).remove(0).1;
        assert!(r.ok, "side_branch sidemin: {}", r.stderr);
        assert_eq!(r.stats.side_installed, 0, "{}", r.stats.line());
        assert!(
            r.stats.side_aborts.get("SideShort").copied().unwrap_or(0) >= 1,
            "side_branch [{trace}] sidemin=1000: {}",
            r.stats.line()
        );
    }
    // the generic exit path (`+emuverify` sends every exit through the handler) follows the exit cells too, and
    // `maxside` bounds the side traces of a family
    for trace in ["always", "on2"] {
        let with = run_all(vec![
            Job::new("side_branch", trace).opts("+verify +emuverify")
        ])
        .remove(0)
        .1;
        let mut j = Job::new("side_branch", trace).opts("+verify +emuverify");
        j.limits = "maxside=0".into();
        let without = run_all(vec![j]).remove(0).1;
        assert!(
            with.ok && without.ok,
            "{} / {}",
            with.stderr,
            without.stderr
        );
        assert!(
            with.iterations > without.iterations,
            "side_branch [{trace} +emuverify]: the generic path never entered the side trace ({} vs {})",
            with.iterations,
            without.iterations
        );
        // (`heatside=0`: the hard cap; section 39.2's grants beyond it are bounded by `heatside`, checked below)
        let mut j = Job::new("side_many", trace);
        j.limits = "maxside=1,heatside=0".into();
        let one = run_all(vec![j]).remove(0).1;
        assert!(one.ok, "side_many maxside=1: {}", one.stderr);
        assert!(
            one.stats.side_installed <= 1,
            "side_many [{trace}] maxside=1: {}",
            one.stats.line()
        );
        let mut j = Job::new("side_many", trace);
        j.limits = "maxside=1,heatside=2".into();
        let three = run_all(vec![j]).remove(0).1;
        assert!(three.ok, "side_many maxside=1,heatside=2: {}", three.stderr);
        assert!(
            three.stats.side_installed <= 3,
            "side_many [{trace}] maxside=1,heatside=2: {}",
            three.stats.line()
        );
    }
    for trace in ["always", "on2"] {
        // (`recnat=0,recany=0`: with the shipped function-entry heads `f` is a trace root of its own and the `while` head is reached through it; the
        // abort this test is about is the one of a side recording that meets a head without any trace)
        let mut j = Job::new("side_untraced_head", trace);
        j.limits = "recnat=0,recany=0,libcall=7".into();
        let r = run_all(vec![j]).remove(0).1;
        assert!(r.ok, "side_untraced_head: {}", r.stderr);
        assert!(
            r.stats
                .side_aborts
                .get("SideUntraced")
                .copied()
                .unwrap_or(0)
                >= 1,
            "side_untraced_head [{trace}]: {}",
            r.stats.line()
        );
    }
}

/// F2a (7.9, TR6d): the entry-0 side trace of a loop whose root trace fails its entry check at (nearly) every entry
/// becomes the prelude of the head: the loop is entered through it and the failing root entry (a second exit per run)
/// is gone. `side_entry0_mixed` keeps both kinds of entries going. Mutants `prelude_never`, `prelude_no_chain`.
#[test]
fn entry0_prelude() {
    for trace in ["always", "on2"] {
        let e = run_all(vec![Job::new("type_entry", trace)]).remove(0).1;
        assert!(e.ok, "type_entry: {}", e.stderr);
        eprintln!("type_entry [{trace}] {}", e.stats.line());
        assert_eq!(
            e.stats.side_preludes,
            1,
            "type_entry [{trace}]: {}",
            e.stats.line()
        );
        // one exit per run (the loop end), not two (the failing entry as well, which the prelude takes over)
        let (exits, entered) = (e.stats.exits, e.stats.entered);
        assert!(
            entered >= 300 && exits * 10 <= entered * 13,
            "type_entry [{trace}]: {exits} exits for {entered} entries: {}",
            e.stats.line()
        );
        let m = run_all(vec![Job::new("side_entry0_mixed", trace).opts("+verify")])
            .remove(0)
            .1;
        assert!(m.ok, "side_entry0_mixed: {}", m.stderr);
        assert_eq!(m.stats.side_preludes, 1, "{}", m.stats.line());
    }
}

/// Q2: a trace that leaves through a pre-roll guard at (nearly) every entry is flushed by the ineffective-trace rule
/// (`cache::pre_exit_check`) and the head ends Black after the re-record limit; a healthy trace with the same shape is
/// untouched. `ineff_marking` is the sieve pattern: the recorded step guard fails at every iteration entry after the
/// first prime.
// needs the mutant `forloop_step_always_lit` (feature `tr_mutants`): without it the recorder no longer guards a run-time
// step as a constant and the pattern produces no ineffective trace
#[cfg(feature = "tr_mutants")]
#[test]
fn ineffective_trace_rule() {
    for trace in ["always", "on2"] {
        // P-F: a run-time loop step is no longer guarded as a constant, so the sieve pattern does not produce an ineffective
        // trace by itself any more; the mutant `forloop_step_always_lit` brings the old recording back (appended to the mutant
        // the runner may have activated for this test)
        let mut muts = std::env::var("RUSTYNAIL_JIT_MUT").unwrap_or_default();
        if !muts.is_empty() {
            muts.push(',');
        }
        muts.push_str("forloop_step_always_lit");
        let r = run_all(vec![
            Job::new("ineff_marking", trace).env("RUSTYNAIL_JIT_MUT", &muts)
        ])
        .remove(0)
        .1;
        assert!(r.ok, "ineff_marking: {}", r.stderr);
        eprintln!("ineff_marking [{trace}] {}", r.stats.line());
        let s = &r.stats;
        assert!(
            s.ineffective >= 1,
            "ineff_marking [{trace}]: the rule did not fire: {}",
            s.line()
        );
        assert!(
            s.blacklisted >= 1,
            "ineff_marking [{trace}]: the head must end Black: {}",
            s.line()
        );
        // at most a few thousand wasted entries per flushed trace (the rule evaluates every 1024 exits), nowhere
        // near one entry per iteration (hundreds of thousands)
        assert!(
            s.exits <= 64 * 1024,
            "ineff_marking [{trace}]: too many exits: {}",
            s.line()
        );
        // the healthy twin (the same loop, constant step) is never flushed by the rule
        let h = run_all(vec![Job::new("ineff_marking_stable", trace)])
            .remove(0)
            .1;
        assert!(h.ok, "ineff_marking_stable: {}", h.stderr);
        assert_eq!(h.stats.ineffective, 0, "stable twin: {}", h.stats.line());
    }
}

/// Q3: a head whose flushed trace (Rerec / Ineffective) is compiled again to the identical shape is blacklisted
/// instead of installing the same trace once more, and the second Ineffective flush of a head blacklists at once.
/// `sieve_rounds` installed 12 traces (4 identical generations per loop) before Q3.
#[test]
fn identical_regeneration_is_not_installed() {
    for trace in ["always", "on2"] {
        // (`maxside=0`: the prototype's policy. With side traces the same program ping-pongs through different
        // recordings and the rule is exercised less often, see `side_*` for the full-build behaviour)
        let mut j = Job::new("sieve_rounds", trace);
        j.limits = "maxside=0".into();
        let r = run_all(vec![j]).remove(0).1;
        assert!(r.ok, "sieve_rounds: {}", r.stderr);
        eprintln!("sieve_rounds [{trace}] {}", r.stats.line());
        let s = &r.stats;
        assert!(
            s.installed <= 8 // exact: a ninth is an identical regeneration (mutant `rfwd_consts_as_recorded`, `on2`)
                && s.flushes <= 9
                && s.aborts.get("Identical").copied().unwrap_or(0) >= 1,
            "sieve_rounds [{trace}]: too many installs: {}",
            s.line()
        );
    }
}

/// The traced runs of the bench programs' shapes keep working under `+verify` with iteration counting: the trace ran.
#[test]
fn iterations_are_counted_under_verify() {
    let r = run_all(vec![Job::new("int_sum", "always").opts("+verify")])
        .remove(0)
        .1;
    assert!(r.ok);
    assert!(r.iterations > 1000, "iterations {}", r.iterations);
}

/// The count-identity matrix of `progs`: `fetches(off) == fetches(run) + Stats::insns(run)` in every job.
#[cfg(feature = "t15_oracle")]
fn check_count_identity(progs: Vec<&'static Prog>) {
    let mut jobs = Vec::new();
    for p in progs {
        for b in [None, Some(3), Some(17), Some(200)] {
            for (t, o) in [
                ("always", ""),
                ("on2", ""),
                ("always", "-fold -cse +exitstorm=7"),
                ("always", "+emurun"),
                ("on", ""),
            ] {
                let mut j = Job::new(p.name, t).opts(o);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
            // F2b: linking exits and stitching on: the count model holds across links
            for t in ["always", "on2"] {
                let mut j = Job::new(p.name, t);
                j.budget = b;
                j.ident = true;
                j.limits = "nest=2,stitchmin=4".into();
                jobs.push(j);
            }
        }
    }
    let n = jobs.len();
    let res = run_all(jobs);
    let mut bad = Vec::new();
    for (j, o) in &res {
        match ident_check(o) {
            Ok(l) if verbose() => eprintln!("{:<70} {l}", j.tag()),
            Ok(_) => {}
            Err(e) => bad.push(format!("{}: {e}", j.tag())),
        }
    }
    assert!(
        bad.is_empty(),
        "{} of {n} identity failures:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// 9.5: `fetches(off) == fetches(run) + Stats::insns(run)` for every program, every budget, trace modes and options.
#[cfg(feature = "t15_oracle")]
#[test]
fn instruction_count_identity() {
    check_count_identity(selected(false));
}

/// The generic `for` over a Lua closure iterator alone (BUNDLE-Q: the unfetched `TFORLOOP` is charged at the iterator's return,
/// mutant `tfor_lua_ret_cost_skip`), so the mutant runner does not depend on the whole `instruction_count_identity` matrix.
#[cfg(feature = "t15_oracle")]
#[test]
fn tfor_lua_iterator_keeps_the_count_identity() {
    let progs: Vec<_> = PROGS.iter().filter(|p| p.name == "tfor_closure").collect();
    assert_eq!(progs.len(), 1);
    check_count_identity(progs);
}

/// Q5: the interpreter takes over from a trace exit that starts a side recording at a tier-1 label: tier 1 would give the
/// prepaid rest of the block back (`interp_rem`, `exit.rs`), so `fetches + insns` must still equal the interpreter's count.
/// A small, fixed family (the jobs start side recordings: asserted) that does not depend on the 3976-job
/// `instruction_count_identity` run, which the mutant runner could not rely on under load (mutant `side_interp_no_rem`).
#[cfg(feature = "t15_oracle")]
#[test]
fn side_recording_start_keeps_the_count_identity() {
    let mut jobs = Vec::new();
    for p in ["int_sum", "side_branch", "side_midblock", "nest_for_for"] {
        for b in [None, Some(3), Some(17), Some(200)] {
            let mut j = Job::new(p, "always");
            j.budget = b;
            j.ident = true;
            jobs.push(j);
        }
    }
    let n = jobs.len();
    let res = run_all(jobs);
    let (mut bad, mut started) = (Vec::new(), 0);
    for (j, o) in &res {
        if let Err(e) = ident_check(o) {
            bad.push(format!("{}: {e}", j.tag()));
        }
        started += o.stats.side_recorded;
    }
    assert!(
        started > 0,
        "no job started a side recording: the test is vacuous"
    );
    assert!(
        bad.is_empty(),
        "{} of {n} identity failures:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

#[test]
fn programs_are_deterministic() {
    // the interpreter baseline of every program is stable (twin comparisons are meaningful)
    let progs = selected(false);
    let a = run_all(progs.iter().map(|p| Job::new(p.name, "off")).collect());
    let b = run_all(progs.iter().map(|p| Job::new(p.name, "off")).collect());
    for ((j, x), (_, y)) in a.iter().zip(&b) {
        assert!(x.ok && y.ok, "{}", j.prog);
        assert_eq!(x.result, y.result, "{} is not deterministic", j.prog);
        assert!(
            x.result.contains("STATUS true"),
            "{} failed in the interpreter: {}",
            j.prog,
            x.result
        );
    }
}

/// `TR_CORE_DUMP=<dir>`: writes every program as `<dir>/<name>.lua` (for `rnlua` runs of the same corpus).
#[test]
fn dump_programs() {
    if let Ok(d) = std::env::var("TR_CORE_DUMP") {
        std::fs::create_dir_all(&d).expect("dir");
        for p in PROGS
            .iter()
            .chain(SINK_PROGS)
            .chain(NR_PROGS)
            .chain(A1_PROGS)
            .chain(R1_PROGS)
        {
            std::fs::write(format!("{d}/{}.lua", p.name), p.src).expect("write");
        }
    }
}

// ---- F3: class-A helpers (TR1): TNEW, SETLIST, NEWREF, TLEN ---------------------------------------------------------------

/// The allocation programs whose loops record and run with class-A helpers.
const CLASS_A: &[&str] = &[
    "alloc_ctor_array",
    "alloc_ctor_hash",
    "alloc_len",
    "alloc_newref_present",
    "alloc_newindex",
    "alloc_escape",
    "alloc_churn",
    "alloc_churn_gen",
    "alloc_churn_inc",
    "alloc_large_ctor",
    "alloc_interleaved",
    "alloc_append",
    "alloc_append_meta",
    "alloc_pool",
];

/// S0: the allocation-sinking programs (`tr_core/sink_progs.rs`).
const SINK: &[&str] = &[
    "sink_basic",
    "sink_exit_mid",
    "sink_alias_frames",
    "j1_sinkf",
    "j1_sinkf_mem_error",
    "sinkf_side",
    "sinkf_side_mem_error",
    "sinkroot_pre",
    "sink_live_local",
    "sink_hooks_getlocal",
    "sink_tail_multret",
    "sink_count",
    "sink_count_stopped",
    "sink_mem_error",
    "sink_pacing",
];

/// The allocation programs install and enter traces (the helpers run natively), in `always` and `on2`, with the lockstep
/// (`+verify`) and with every guard failing now and then (`+exitstorm`): the same results as the interpreter.
#[test]
fn class_a_helpers_run_on_traces() {
    let mut jobs = Vec::new();
    for p in CLASS_A {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=3"));
            jobs.push(Job::new(p, trace).budget(17));
        }
        jobs.push(Job::new(p, "always").opts("-loop -fwd"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// Under GC stress the interpreter steps the collector at every allocation, so the helpers always report "a step is due"
/// and the traces exit before each allocating instruction; the results stay those of the interpreter, and with the
/// collector verifier on the smallest programs.
#[test]
fn class_a_helpers_under_gc_stress() {
    let mut jobs = Vec::new();
    for p in CLASS_A {
        if p.starts_with("alloc_churn") {
            continue; // not small
        }
        for stress in ["1", "2"] {
            jobs.push(Job::new(p, "always").env("RUSTYNAIL_GC_STRESS", stress));
            jobs.push(
                Job::new(p, "on2")
                    .opts("+verify")
                    .env("RUSTYNAIL_GC_STRESS", stress),
            );
        }
        jobs.push(
            Job::new(p, "always")
                .env("RUSTYNAIL_GC_STRESS", "2")
                .env("RUSTYNAIL_GC_VERIFY", "1"),
        );
    }
    // the allocation-heavy programs in both collector modes without stress
    for p in ["alloc_churn", "alloc_churn_gen", "alloc_churn_inc"] {
        jobs.push(Job::new(p, "always"));
        jobs.push(Job::new(p, "on2"));
    }
    compare(jobs);
}

/// TR32 (acceptance of F3): a GC step during the recording frees an inlined callee whose closure was overwritten. The
/// edge registered when the call was inlined makes `free_code` abort the recording (`DepFreed`, no penalty): no trace
/// keeps a callee-identity guard on the address of a freed prototype. Mutant `dep_edge_at_install` registers the edge at
/// install, after the free: the recording completes with a stale guard (and the install reads the freed prototype).
#[test]
fn proto_churn_aborts_the_recording_with_dep_freed() {
    for trace in ["always", "on2"] {
        let j = Job::new("alloc_proto_churn", trace)
            .opts("+verify")
            .env("RUSTYNAIL_GC_STRESS", "1");
        let r = compare(vec![j]).remove(0).1;
        assert!(
            r.stats.aborts.get("DepFreed").copied().unwrap_or(0) >= 1,
            "alloc_proto_churn [{trace}]: no recording was aborted by a freed dependency: {}",
            r.stats.line()
        );
    }
}

/// TR32: a root freed before its callee: the root's trace is flushed when its prototype is freed, the later free of the
/// callee finds a stale `TrId` and flushes nothing (no second flush, no flush of a reused slot).
#[test]
fn root_freed_before_its_callee() {
    for trace in ["always", "on2"] {
        for (opts, stress) in [
            ("+verify", None),
            ("+verify +tracemove", None),
            ("", Some("2")),
        ] {
            let mut j = Job::new("alloc_root_before_callee", trace).opts(opts);
            if let Some(s) = stress {
                j = j.env("RUSTYNAIL_GC_STRESS", s);
            }
            let r = compare(vec![j]).remove(0).1;
            assert!(
                r.stats.flushes <= r.stats.installed + r.stats.side_installed,
                "alloc_root_before_callee [{trace} {opts}]: {} flushes for {} installed traces: {}",
                r.stats.flushes,
                r.stats.installed + r.stats.side_installed,
                r.stats.line()
            );
        }
    }
}

// ---- F3b: generic `for` (ipairs / next), CONCAT, STRTO ------------------------------------------------------------------

/// The F3b programs.
const F3B: &[&str] = &[
    "tfor_ipairs",
    "tfor_closure",
    "tfor_pairs",
    "tfor_errors",
    "tfor_te1",
    "tfor_te2",
    "tfor_te3",
    "tfor_te4",
    "tfor_te5",
    "tfor_te6",
    "str_concat",
    "strto_for",
    "str_temporaries",
    "tfor_iter_swap",
];

/// The F3b programs install and enter traces, in `always` and `on2`, with the lockstep (`+verify`), with every guard failing
/// now and then (`+exitstorm`) and with small budgets: the same results as the interpreter.
#[test]
fn f3b_programs_run_on_traces() {
    let mut jobs = Vec::new();
    for p in F3B {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=3"));
            jobs.push(Job::new(p, trace).budget(17));
        }
        jobs.push(Job::new(p, "always").opts("-loop -fwd"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always"
            && j.opts == "+verify"
            && !["tfor_te2", "tfor_te4"].contains(&j.prog.as_str())
        {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// GC stress 1 / 2 (and the collector verifier on the smallest programs) over the F3b programs, in both collector modes.
#[test]
fn f3b_programs_under_gc_stress() {
    let mut jobs = Vec::new();
    for p in F3B {
        for stress in ["1", "2"] {
            jobs.push(Job::new(p, "always").env("RUSTYNAIL_GC_STRESS", stress));
            jobs.push(
                Job::new(p, "on2")
                    .opts("+verify")
                    .env("RUSTYNAIL_GC_STRESS", stress),
            );
        }
        jobs.push(
            Job::new(p, "always")
                .env("RUSTYNAIL_GC_STRESS", "2")
                .env("RUSTYNAIL_GC_VERIFY", "1"),
        );
        // both collector modes, with and without stress
        for mode in ["gen", "inc"] {
            for stress in [None, Some("2")] {
                let mut j = Job::new(p, "always")
                    .opts("+verify")
                    .env("TR_CORE_GCMODE", mode);
                if let Some(st) = stress {
                    j = j.env("RUSTYNAIL_GC_STRESS", st);
                }
                jobs.push(j);
            }
        }
    }
    compare(jobs);
}

// ---- F4: recursion unroll, TAILCALL, multiple results with an explicit `top` ---------------------------------------------

/// The F4 programs.
const F4: &[&str] = &[
    "rec_fib",
    "rec_ack",
    "rec_depth",
    "rec_depth_locals",
    "rec_mutual",
    "rec_tree",
    "rec_error",
    "rec_error_deep",
    "rec_coroutine",
    "rec_coroutine_tail",
    "tail_loop",
    "tail_args",
    "tail_mutual",
    "tail_flag",
    "tail_locals",
    "swap_divmod",
    "multret_calls",
    "multret_return",
    "multret_intrinsic",
    "multret_cfunc",
    "multret_setlist",
    "vararg_select",
    "multret_vararg_root",
];

/// The F4 programs in every mode with the lockstep (`+verify`: a recorder model of `top`, of a replaced frame or of a
/// recursive frame that disagrees with the interpreter panics), with every guard failing now and then (`+exitstorm`: every
/// exit of every snapshot, with frames, replaced frames and `top`, is taken and compared) and with small budgets.
#[test]
fn f4_programs_run_on_traces() {
    let mut jobs = Vec::new();
    for p in F4 {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=1 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=3"));
            jobs.push(Job::new(p, trace).budget(17));
        }
        jobs.push(Job::new(p, "always").opts("-loop -fwd"));
    }
    compare(jobs);
}

/// P-G: `TrLimits::warm` (time stamp counter ticks between the first loop activity and the first recording): parses, defaults to 0 for the plain
/// configuration (the process default, 1200000, comes from the environment), and a gate longer than the program
/// runs means nothing is ever recorded, while a gate of 2 only delays the first recording.
#[test]
fn pg_warm_gate_delays_the_first_recording() {
    assert_eq!(TrLimits::default().warm, 0);
    assert_eq!(TrLimits::parse("warm=7").0.warm, 7);
    assert!(TrLimits::parse("warm=-1").1.len() == 1);
    assert_eq!(rn_jit::tr::cache::DEFAULT_WARM, 1_200_000);
    let mut jobs = Vec::new();
    for w in ["warm=4000000000", "warm=2", "warm=0"] {
        let mut j = Job::new("int_sum", "on2").opts("+verify");
        j.limits = format!("{w},fnroot=0");
        jobs.push(j);
    }
    let res = compare(jobs);
    assert_eq!(
        res[0].1.stats.recorded,
        0,
        "a gate beyond the program's firings: {}",
        res[0].1.stats.line()
    );
    assert_eq!(res[0].1.stats.installed, 0);
    assert!(
        res[1].1.stats.installed >= 1,
        "warm=2 only delays: {}",
        res[1].1.stats.line()
    );
    assert!(res[2].1.stats.installed >= res[1].1.stats.installed.min(1));
}

/// The recursion limit and the stitching exit beyond it: unroll 0 (the prototype's abort), 1, 2, 3 and stitching at four
/// bytecodes (so that the exit beyond the limit is taken), in every mode.
#[test]
fn f4_unroll_limits_and_the_exit_beyond() {
    let mut jobs = Vec::new();
    for p in F4 {
        for l in [
            "unroll=0",
            "unroll=1,stitchmin=4",
            "unroll=2,stitchmin=4",
            "unroll=3,stitchmin=4",
            "unroll=2,stitchmin=4,maxside=0",
        ] {
            for trace in ["always", "on2"] {
                // (`fnroot=0`: these are the F4 loop recordings, with `table.pack` as the stitching C call of `multret_cfunc`; P-E2 function-entry roots are covered by the `pe2_*` tests)
                let mut j = Job::new(p, trace).opts("+verify");
                j.limits = format!("{l},fnroot=0");
                jobs.push(j);
                let mut j = Job::new(p, trace).opts("+exitstorm=3");
                j.limits = format!("{l},fnroot=0");
                jobs.push(j);
            }
        }
    }
    compare(jobs);
}

/// The F4 programs install traces that run (and, for the recursion programs, leave them again through the exit beyond the
/// unroll limit), and the counters say what the recorder did.
#[test]
fn f4_programs_install_and_enter_traces() {
    let must = [
        "rec_fib",
        "rec_ack",
        "rec_depth",
        "rec_mutual",
        "rec_tree",
        "tail_loop",
        "tail_args",
        "tail_mutual",
        "tail_flag",
        "swap_divmod",
        "multret_calls",
        "multret_return",
        "multret_intrinsic",
    ];
    let mut jobs = Vec::new();
    for p in must {
        let mut j = Job::new(p, "always").opts("+verify");
        j.limits = "stitchmin=4".into();
        jobs.push(j);
    }
    let res = compare(jobs);
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
            "{}: no trace ran: {}",
            j.prog,
            o.stats.line()
        );
        eprintln!("{:<22} {}", j.prog, o.stats.line());
    }
}

/// GC stress 1 / 2 over the F4 programs (the exits materialise frames above stale registers; the collector scans them).
#[test]
fn f4_programs_under_gc_stress() {
    let mut jobs = Vec::new();
    for p in F4 {
        for stress in ["1", "2"] {
            jobs.push(Job::new(p, "always").env("RUSTYNAIL_GC_STRESS", stress));
            let mut j = Job::new(p, "on2")
                .opts("+verify")
                .env("RUSTYNAIL_GC_STRESS", stress);
            j.limits = "stitchmin=4".into();
            jobs.push(j);
        }
        jobs.push(
            Job::new(p, "always")
                .env("RUSTYNAIL_GC_STRESS", "2")
                .env("RUSTYNAIL_GC_VERIFY", "1"),
        );
        for mode in ["gen", "inc"] {
            jobs.push(
                Job::new(p, "always")
                    .opts("+verify")
                    .env("TR_CORE_GCMODE", mode),
            );
        }
    }
    compare(jobs);
}

// ---- P-E: inlined vararg callees, `select`, loops of callees unrolled --------------------------------------------------

/// The P-E programs.
const PE: &[&str] = &[
    "vararg_fwd",
    "vararg_loop",
    "vararg_types",
    "vararg_nested",
    "vararg_misc",
    "vararg_select",
    "multret_vararg_root",
];

/// The P-E programs in every mode with the lockstep (`+verify`: the recorder's model of the vararg frame layout, of `top` after
/// `VARARG C=0` and of the `select` results against the interpreter), with every guard failing now and then (`+exitstorm`:
/// every exit of every snapshot, including frames with `nextraargs`, is taken and compared) and with small budgets.
#[test]
fn pe_programs_run_on_traces() {
    let mut jobs = Vec::new();
    for p in PE {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=1 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=3"));
            jobs.push(Job::new(p, trace).budget(17));
        }
        jobs.push(Job::new(p, "always").opts("-loop -fwd"));
        for l in ["loopunroll=0", "loopunroll=3", "maxdepth=2"] {
            let mut j = Job::new(p, "always").opts("+verify");
            j.limits = l.into();
            jobs.push(j);
        }
    }
    compare(jobs);
}

// ---- P-E2: function-entry roots, `table.pack` -------------------------------------------------------------------------------

/// The P-E2 programs.
const PE2: &[&str] = &[
    "pack_basic",
    "fnroot_fib",
    "fnroot_mutual",
    "fnroot_error",
    "fnroot_coro",
    "fnroot_hook",
    "fnroot_types",
];

/// The P-E2 programs in every mode with the lockstep, exit storms (every exit of every snapshot is taken and compared), small
/// budgets and the unroll / depth limits that make the function roots record deeper trees.
#[test]
fn pe2_programs_run_on_traces() {
    let mut jobs = Vec::new();
    for p in PE2 {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=1 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=3"));
            jobs.push(Job::new(p, trace).budget(17));
        }
        jobs.push(Job::new(p, "always").opts("-loop -fwd"));
        for l in [
            "fnroot=0",
            "fnroot=1",
            "fnroot=1,unroll=4,maxdepth=6,fnmin=4",
            "fnroot=1,unroll=8,maxdepth=8,fnmin=8,maxside=0",
            "fnroot=1,fnmin=0",
        ] {
            let mut j = Job::new(p, "always").opts("+verify");
            j.limits = l.into();
            jobs.push(j);
        }
    }
    // (function-entry roots are off by default: the jobs without limits turn them on)
    for j in jobs.iter_mut().filter(|j| j.limits.is_empty()) {
        j.limits = "fnroot=1".into();
    }
    compare(jobs);
}

/// A function root whose entries leave through a guard of the recorded path (nothing after it runs) is flushed by the
/// ineffective-trace rule (`P >= 20%` of the entries for a function root). Mutants `fn_exits_not_pre`, `fn_ineff_pct_ignored`.
fn ineffective_fn_root(prog: &str) {
    let mut j = Job::new(prog, "always");
    // (no side traces: an exit with a side trace attached bypasses the handler that evaluates the rule)
    // (section 129B.1: `closrec=0`: the programs keep their calling loops untraceable with a `CLOSURE`)
    j.limits = "fnroot=1,fnmin=4,maxside=0,closrec=0".into();
    let res = compare(vec![j]);
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 1,
            "{}: no function root was installed: {}",
            j.prog,
            o.stats.line()
        );
        assert!(
            o.stats.ineffective >= 1,
            "{}: the ineffective function root was not flushed: {}",
            j.prog,
            o.stats.line()
        );
    }
}

/// The final exit of a function root (before the root frame's `RETURN`) is taken by every entry; it gets no side trace
/// (an empty one would only add an entry, an exit and another hot exit). Mutant `fn_side_at_return`.
#[test]
fn fn_root_final_exit_gets_no_side_trace() {
    let res = compare(
        ["fnroot_mixed", "fnroot_vararg_loop"]
            .map(|p| Job::new(p, "always").limits_s("fnroot=1,fnmin=4,maxside=8"))
            .into(),
    );
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 1,
            "{}: no function root was installed: {}",
            j.prog,
            o.stats.line()
        );
        assert!(
            o.stats.side_installed < 8,
            "{}: a chain of empty side traces: {}",
            j.prog,
            o.stats.line()
        );
    }
}

/// A function whose recordings all end short (a leaf call, below `fnmin` bytecodes) is blacklisted after `MAX_FN_SHORT`
/// attempts, not after the 16 of a short loop. Mutants `fn_short_budget_ignored`, `fnpromo_kl_keep`.
#[test]
fn fn_root_short_recordings_blacklist_the_head() {
    // `fnpromo=0` is the rule itself (four short recordings blacklist the head); the shipped `fnpromo` gives the head two more recordings
    // (a promotion round, H1b: the promoted root's leaf-sample budget is not spent) before it is blacklisted for good
    let mut j = Job::new("fnroot_leafy", "always");
    // (`centry=0`: the program's `leafy` is called from `gsub`, a C-entered function root that is exempt from `fnmin`)
    j.limits = "fnroot=1,fnmin=64,fnpromo=0,centry=0".into();
    let mut j2 = Job::new("fnroot_leafy", "always");
    j2.limits = "fnroot=1,fnmin=64,centry=0".into();
    let res = compare(vec![j, j2]);
    for (j, o) in &res {
        let short = o.stats.aborts.get("FnShort").copied().unwrap_or(0);
        let want = if j.limits.contains("fnpromo=0") { 4 } else { 6 };
        assert_eq!(
            short,
            want,
            "{} [{}]: the head is blacklisted after {want} short recordings: {}",
            j.prog,
            j.limits,
            o.stats.line()
        );
    }
}

#[test]
fn fn_root_with_a_dead_path_is_flushed_ineffective() {
    ineffective_fn_root("fnroot_dead");
}

#[test]
fn fn_root_with_a_mixed_path_is_flushed_ineffective() {
    ineffective_fn_root("fnroot_mixed");
}

/// GC stress 1 / 2 over the P-E2 programs.
#[test]
fn pe2_programs_under_gc_stress() {
    let mut jobs = Vec::new();
    for p in PE2 {
        for stress in ["1", "2"] {
            jobs.push(Job::new(p, "always").env("RUSTYNAIL_GC_STRESS", stress));
            jobs.push(
                Job::new(p, "on2")
                    .opts("+verify")
                    .env("RUSTYNAIL_GC_STRESS", stress),
            );
        }
        jobs.push(
            Job::new(p, "always")
                .env("RUSTYNAIL_GC_STRESS", "2")
                .env("RUSTYNAIL_GC_VERIFY", "1"),
        );
        for mode in ["gen", "inc"] {
            jobs.push(
                Job::new(p, "always")
                    .opts("+verify")
                    .env("TR_CORE_GCMODE", mode),
            );
        }
    }
    // (function-entry roots are off by default: the jobs without limits turn them on)
    for j in jobs.iter_mut().filter(|j| j.limits.is_empty()) {
        j.limits = "fnroot=1".into();
    }
    compare(jobs);
}

/// `table.pack` is recorded (no stitching exit at it) and a function-entry root is installed and entered for the recursion
/// programs; the counters say what the recorder did.
#[test]
fn pe2_programs_install_and_enter_traces() {
    let mut jobs = Vec::new();
    for p in ["pack_basic", "fnroot_fib", "fnroot_mutual"] {
        let mut j = Job::new(p, "always").opts("+verify");
        j.limits = "fnroot=1,unroll=4,maxdepth=6,fnmin=4".into();
        jobs.push(j);
    }
    let res = compare(jobs);
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
            "{}: no trace ran: {}",
            j.prog,
            o.stats.line()
        );
        eprintln!("{:<22} {}", j.prog, o.stats.line());
    }
}

/// R2: native recursion for methods / globals / loops and `RETURN0` (`recany=1`, on top of `recnat=1`): the program `r2_rec`
/// (permute, hanoi, call sites with 0 / 1 / 2 / all wanted results, errors, a coroutine, GC and a hook inside the recursion) in the trace
/// modes with lockstep, exit storms, budgets, GC stress and the stack-move stress; the control limits turn the pieces off one by one.
/// Mutants `rec_ret_wanted_unchecked`, `rec_ret_top_off`, `rec_cont_unroll_off` and `rec_side_call_skip`.
#[test]
fn r2_recursion_programs() {
    let on = "recnat=1,recany=1";
    let mut jobs = Vec::new();
    for p in ["r2_rec", "r2_rec_deep"] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 3),
                ("", 17),
                ("-loop", 0),
            ] {
                let mut j = Job::new(p, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                j.limits = on.into();
                jobs.push(j);
            }
            for lim in [
                "recnat=1",
                "recnat=1,recany=1",
                "recnat=1,recany=1,unroll=1",
                "recnat=1,recany=1,unroll=4,maxdepth=6",
                "recnat=1,recany=1,loopunroll=2",
                "recnat=1,recany=1,maxside=0",
                "recnat=1,recany=1,lazyci=0",
                "recnat=0",
            ] {
                let mut j = Job::new(p, trace);
                j.limits = lim.into();
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                let mut j = Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", gc);
                j.limits = on.into();
                jobs.push(j);
            }
            if p == "r2_rec" {
                let mut j = Job::new(p, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
                j.limits = on.into();
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.limits == on
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.budget.is_none()
            && j.prog == "r2_rec"
        {
            assert!(
                o.stats.installed >= 3,
                "{}: traces installed: {}",
                j.prog,
                o.stats.line()
            );
            assert!(
                o.stats.entered >= 1,
                "{}: no trace entered: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// BUNDLE-E: the native-return guards of a frameful side trace (`rec_ret_guards`) keep the registers that hold the frames' function
/// slots (root cause of the old queens SEGV: they wrote `ci.previous` into a function slot through the start snapshot). The `contok`
/// test knob records continuation heads / native returns for the loop recursion of `be_queens` (the shape of awfy `queens`), with the
/// deterministic work gate off (`warm=0`, the failing configuration), in trace modes with lockstep, exit storms, budgets and GC
/// stress. Mutant `rec_ret_regs_unsaved`. The guards are in front of the first charge only with `t4=0` (docs/JIT_TRACE.md section 46: T4 moves
/// them to the end of the trace, where the function slots are no longer what the registers hold): the configurations run with `t4=0`, the first
/// one also with `t4=3`.
#[test]
fn be_native_return_guards_keep_registers() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        jobs.push(Job::new("be_queens", trace).limits_s(
            "recnat=1,recany=1,siderooms=1,nilstore=1,siderooms=1,typesides=1,ineffcover=1,maxside=16,contok=1,t4=3",
        ));
        for lim in [
            "recnat=1,recany=1,siderooms=1,nilstore=1,siderooms=1,typesides=1,ineffcover=1,maxside=16,contok=1",
            "recnat=1,recany=1,siderooms=1,nilstore=1,siderooms=1,typesides=1,ineffcover=1,maxside=16,contok=2",
            "recnat=1,recany=1,siderooms=1,nilstore=1,siderooms=1,typesides=1,ineffcover=1,maxside=16,sidemin=4,contok=1",
            "recnat=1,recany=1,siderooms=1,nilstore=1,siderooms=1,contok=1",
            // controls: without `contok`, and without the side-trace room checks that the failing shapes need
            "recnat=1,recany=1,siderooms=1,nilstore=1,siderooms=1,typesides=1,ineffcover=1,maxside=16",
            "recnat=1,recany=1,siderooms=0,nilstore=1,siderooms=1,typesides=1,ineffcover=1,maxside=16,contok=1",
        ] {
            for (opts, budget) in [("", 0), ("+verify", 0), ("+exitstorm=3 +verify", 0), ("+exitstorm=7 +verify +randra=5", 0), ("", 17), ("-loop", 0)] {
                let mut j = Job::new("be_queens", trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                j.limits = format!("{lim},t4=0");
                jobs.push(j);
            }
        }
        for gc in ["1", "2"] {
            let mut j = Job::new("be_queens", trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = "recnat=1,recany=1,siderooms=1,nilstore=1,siderooms=1,typesides=1,ineffcover=1,maxside=16,contok=1,t4=0".into();
            jobs.push(j);
        }
    }
    compare(jobs);
}

/// R2: side traces entered with virtual frames that need more stack / `CallInfo` room than the parent guarantees check it themselves
/// (`siderooms=1`; `siderooms=0` is the control that aborts them `Compile(side-room)`), in the trace modes with lockstep, exit storms,
/// budgets, GC stress and the stack-move stress. Mutant `side_room_check_skip`.
#[test]
fn r2_side_room_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
            ("+emurun +verify", 0),
        ] {
            let mut j = Job::new("r2_side_room", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = "siderooms=1".into();
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            let mut j = Job::new("r2_side_room", trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = "siderooms=1".into();
            jobs.push(j);
        }
        let mut j = Job::new("r2_side_room", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = "siderooms=1".into();
        jobs.push(j);
        let mut j = Job::new("r2_side_room", trace);
        j.limits = "siderooms=0".into();
        jobs.push(j);
    }
    for trace in ["always", "on2"] {
        jobs.push(Job::new("r2_side_room_coro", trace).limits_s("siderooms=1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        // a room check that fails is an exit, which gets side traces of its own: without the check (`side_room_check_skip`), or with exits that
        // promise their children more room than was checked (`side_room_meta_full`), about 6 / 10 are installed instead of 22
        if j.prog == "r2_side_room_coro" {
            assert!(
                o.stats.side_installed >= 16,
                "[{}] the start room check fails in fresh coroutines: {}",
                j.trace,
                o.stats.line()
            );
        }
        if j.limits == "siderooms=1"
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.budget.is_none()
        {
            assert!(
                o.stats.side_installed >= 2,
                "{}: side traces installed: {}",
                j.prog,
                o.stats.line()
            );
            assert!(
                !o.stats.aborts.contains_key("Compile(side-room)"),
                "{}: side-room aborts: {}",
                j.prog,
                o.stats.line()
            );
        }
        // Y4: the control without room checks at the start of a side trace refuses a frameful side trace that needs more room than its parent
        // checked (`Compile(side-room)`); that refusal is the install-time check the mutant `fside_room_ignored` removes (deterministic detector,
        // no reliance on the heap corruption the missing check causes at run time)
        if j.limits == "siderooms=0"
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.budget.is_none()
        {
            assert!(
                o.stats.side_aborts.contains_key("Compile(side-room)"),
                "{}: siderooms=0 refused no oversize frameful side trace: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// R2: stores into hash nodes that hold nil and nil stores to absent keys (`nilstore=1,siderooms=1`; `nilstore=0` is the control that aborts them
/// `Insert`) in the trace modes with lockstep, exit storms, budgets, GC stress and the stack-move stress. Mutants
/// `nilstore_newindex_skip`, `nilstore_meta_name_ok`.
#[test]
fn r2_nilstore_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
            ("+emurun +verify", 0),
        ] {
            let mut j = Job::new("r2_nilstore", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = "nilstore=1,siderooms=1".into();
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            let mut j = Job::new("r2_nilstore", trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = "nilstore=1,siderooms=1".into();
            jobs.push(j);
        }
        let mut j = Job::new("r2_nilstore", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = "nilstore=1,siderooms=1".into();
        jobs.push(j);
        let mut j = Job::new("r2_nilstore", trace);
        j.limits = "nilstore=0".into();
        jobs.push(j);
    }
    let res = compare(jobs);
    let (mut with, mut without) = (None, None);
    for (j, o) in &res {
        if j.trace == "always" && j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() {
            if j.limits == "nilstore=1,siderooms=1" {
                with = Some(o.stats.aborts.get("Insert").copied().unwrap_or(0));
            } else {
                without = Some(o.stats.aborts.get("Insert").copied().unwrap_or(0));
            }
        }
    }
    assert!(with < without, "nilstore=1,siderooms=1 must abort `Insert` less often than nilstore=0: {with:?} vs {without:?}");
}

/// B2: scaled array addressing (`b2arr`), the metatable-free read of a non-nil array element (`b2mt`) and the known-tag store skip
/// (`b2tag`) in the trace modes with lockstep, exit storms, budgets, GC stress and the stack-move stress (K3b: `b2*` are hard-wired on).
/// Mutants `b2arr_no_not`, `b2arr_off8`, `b2mt_store`, `b2tag_alias_keep`.
#[test]
fn b2_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
            ("+emurun +verify", 0),
            ("-fwd -cse -loop -sink", 0),
            ("+membudget +verify", 0),
        ] {
            let mut j = Job::new("b2_backend", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = String::new();
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            let mut j = Job::new("b2_backend", trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = String::new();
            jobs.push(j);
        }
        let mut j = Job::new("b2_backend", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = String::new();
        jobs.push(j);
        // `hkaddr=0`: the `HREFK` address is a value of its own (`lea d, [node + idx * 24]`, mutant `b2hk_lea_off`); with the default the
        // address is folded into the `HLOAD` / `HSTORE` users and that `lea` is not generated.
        for opts in ["+verify", "+exitstorm=3 +verify"] {
            jobs.push(
                Job::new("b2_backend", trace)
                    .opts(opts)
                    .limits_s("hkaddr=0"),
            );
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.limits.is_empty() {
            assert!(
                o.stats.installed >= 3 && o.stats.entered >= 1,
                "b2_backend: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// Q1: the in-place update of the last `ADD` of a body that feeds a back-edge swap (`prev = k; k = k + 1`), with genuine swaps and
/// rotations beside it, in the trace modes with lockstep, exit storms, budgets, GC stress and the stack-move stress.
/// Mutant `phi_inplace_nocopy`.
#[test]
fn q_phi_inplace_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("+randra=11 +verify", 0),
            ("+randra=23 +verify", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
            ("+emurun +verify", 0),
            ("-fwd -cse -loop -sink", 0),
        ] {
            let mut j = Job::new("q_phi_inplace", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            jobs.push(Job::new("q_phi_inplace", trace).env("RUSTYNAIL_GC_STRESS", gc));
        }
        jobs.push(Job::new("q_phi_inplace", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.installed >= 3 && o.stats.entered >= 1,
                "q_phi_inplace: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// B4-1: tag-only stores of nil / false / true (`nopay`) in the trace modes with lockstep, exit storms, budgets, GC stress and the
/// stack-move stress (K3b: `nopay` is hard-wired on). Mutant `nopay_all_types`.
#[test]
fn b4_programs() {
    const ON: &str = "";
    let mut jobs = Vec::new();
    for name in ["b4_backend", "b4_boolstore_ix"] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 3),
                ("", 17),
                ("-loop", 0),
                ("+emurun +verify", 0),
                ("-fwd -cse -loop -sink", 0),
                ("+membudget +verify", 0),
            ] {
                let mut j = Job::new(name, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                j.limits = ON.into();
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                let mut j = Job::new(name, trace).env("RUSTYNAIL_GC_STRESS", gc);
                j.limits = ON.into();
                jobs.push(j);
            }
            let mut j = Job::new(name, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
            j.limits = ON.into();
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.limits == ON {
            assert!(
                o.stats.installed >= 3 && o.stats.entered >= 1,
                "b4_backend: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// B4-4: magic-number `//` and `%` by constants (`divmagic`) in the trace modes with lockstep, exit storms, budgets, GC stress and the
/// stack-move stress (K3b: `divmagic` is hard-wired on). Mutants `divmagic_no_sign`, `divmagic_shift_off`.
#[test]
fn b4_div_programs() {
    const ON: &str = "";
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
            ("+emurun +verify", 0),
            ("-fwd -cse -loop -sink", 0),
            ("+membudget +verify", 0),
        ] {
            let mut j = Job::new("b4_div", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = ON.into();
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            let mut j = Job::new("b4_div", trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = ON.into();
            jobs.push(j);
        }
        let mut j = Job::new("b4_div", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = ON.into();
        jobs.push(j);
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.limits == ON {
            assert!(
                o.stats.installed >= 3 && o.stats.entered >= 1,
                "b4_div: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// B5-1: allocation sinking of tables with a metatable (`sinkmt`) and in side / stitched traces (`sinkside`) in the trace modes with
/// lockstep, exit storms, budgets, GC stress and the stack-move stress; the knobs off are the controls. Mutants `sinkmt_gc_guard_skip`,
/// `sinkmt_no_mt_materialise`, `sinkside_dead_all`, `sinkmt_never` (its detector asserts that tables were sunk).
#[test]
fn b5_sink_programs() {
    const ON: &str = "sinkmt=1,sinkside=1";
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
            ("+emurun +verify", 0),
            ("-fwd -cse -loop -sink", 0),
            ("+membudget +verify", 0),
        ] {
            let mut j = Job::new("b5_sink", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = ON.into();
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            for gm in ["gen", "inc"] {
                let mut j = Job::new("b5_sink", trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .env("TR_CORE_GCMODE", gm);
                j.limits = ON.into();
                jobs.push(j);
            }
        }
        let mut j = Job::new("b5_sink", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = ON.into();
        jobs.push(j);
        for l in ["sinkmt=0,sinkside=0", "sinkmt=1", "sinkside=1"] {
            let mut j = Job::new("b5_sink", trace);
            j.limits = l.into();
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.limits == ON {
            assert!(
                o.stats.installed >= 3 && o.stats.entered >= 1,
                "b5_sink: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// B5-1: the knobs do what they say: with `sinkmt` the `setmetatable({...}, V)` temporaries of `b5_sink` are sunk (more tables than without),
/// `sinkside` adds the tables of side traces. Detector of the mutant `sinkmt_never`.
#[test]
fn b5_sink_counts() {
    let mk = |l: &str| {
        let mut j = Job::new("b5_sink", "always").opts("+verify");
        j.limits = l.into();
        j
    };
    let res = compare(vec![
        mk("sinkmt=0,sinkside=0"),
        mk("sinkmt=1,sinkside=0"),
        mk("sinkmt=1,sinkside=1"),
    ]);
    let n: Vec<u64> = res.iter().map(|(_, o)| o.stats.sunk).collect();
    assert!(n[1] > n[0], "sinkmt sank nothing: {n:?}");
    assert!(n[2] >= n[1], "sinkside sank fewer tables: {n:?}");
}

/// B4-3: `HREFK` + `HLOAD` with one 16-bit tag compare (`hkfuse`, needs `b2hk`) in the trace modes with lockstep, exit storms, budgets,
/// GC stress and the stack-move stress (K3b: `hkfuse` is hard-wired on). Mutant `hkfuse_tag_skip` (a `hkfuse_snap_any` mutant would be equivalent: the guards of one field read share their snapshot).
#[test]
fn b4_hk_programs() {
    const ON: &str = "";
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
            ("+emurun +verify", 0),
            ("-fwd -cse -loop -sink", 0),
            ("+membudget +verify", 0),
        ] {
            let mut j = Job::new("b4_hk", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = ON.into();
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            let mut j = Job::new("b4_hk", trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = ON.into();
            jobs.push(j);
        }
        let mut j = Job::new("b4_hk", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = ON.into();
        jobs.push(j);
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.limits == ON {
            assert!(
                o.stats.installed >= 3 && o.stats.entered >= 1,
                "b4_hk: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// J1-1: the `HREFK`+`HLOAD` tag fusion fires (it stopped silently once, when the type guard got its own snapshot): the installed traces of
/// field-reading programs contain fused pairs (stat line `fused HREFK+HLOAD tag checks`), also with two exits (`j1_hk`: the type guard of
/// the `HLOAD` has a snapshot of its own). Detector of the mutant `hkfuse_split_never`.
#[test]
fn j1_hkfuse_fires() {
    let mut jobs = Vec::new();
    for prog in ["b4_hk", "j1_hk", "be_queens"] {
        for l in [""] {
            let mut j = Job::new(prog, "on");
            j.limits = l.into();
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog != "be_queens" {
            assert!(
                o.stats.hk_fused >= 3,
                "{}: the fusion does not fire: {} (fused {})",
                j.prog,
                o.stats.line(),
                o.stats.hk_fused
            );
            assert!(
                o.stats.hk_split >= 1,
                "{}: no fused pair with two exits (the typesides split): {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// The modes every BUNDLE-J2 program runs in: lockstep, exit storms, small budgets, the stack-move stress and both GC stress modes.
fn j2_jobs(prog: &str, limits: &str, traces: &[&str]) -> Vec<Job> {
    let mut jobs = Vec::new();
    for &trace in traces {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 17),
            ("-loop -fwd -cse -sink", 0),
        ] {
            let mut j = Job::new(prog, trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = limits.into();
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            let mut j = Job::new(prog, trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = limits.into();
            jobs.push(j);
        }
        let mut j = Job::new(prog, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = limits.into();
        jobs.push(j);
    }
    jobs
}

/// J2-2: per-site deeper inlining. A loop recording that stops at the recursion limit is re-recorded once with `unroll`/`maxdepth` raised
/// to `deep` (and its side recordings with it); a site whose deep recording stops at the limit again keeps the normal penalties (no
/// re-record loop); the IR bound `deepins` stops a deep recording of a big call tree (`TooLong`). Detectors of the mutants `deep_never`,
/// `deep_every_time`, `deep_limits_ignored`, `deep_ins_unbounded`.
#[test]
fn j2_deep_programs() {
    const ON: &str = "deep=8,deepins=300";
    let mut jobs = Vec::new();
    jobs.extend(j2_jobs("j2_deep", ON, &["always", "on2"]));
    jobs.extend(j2_jobs("j2_deep", "deep=0", &["always"]));
    jobs.extend(j2_jobs(
        "j2_deep",
        "deep=8,deepins=300,recnat=1,recany=1",
        &["always"],
    ));
    let res = compare(jobs);
    let pick = |trace: &str, limits: &str| -> TStats {
        res.iter()
            .find(|(j, _)| {
                j.prog == "j2_deep"
                    && j.trace == trace
                    && j.opts.is_empty()
                    && j.budget.is_none()
                    && j.env.is_empty()
                    && j.limits == limits
            })
            .unwrap_or_else(|| panic!("no result for {trace} {limits}"))
            .1
            .stats
            .clone()
    };
    let on = pick("always", ON);
    let off = pick("always", "deep=0");
    assert_eq!(
        (off.deep_sites, off.deep_recs),
        (0, 0),
        "deep stats without the knob: {}",
        off.line()
    );
    assert!(
        on.deep_sites >= 1 && on.deep_recs >= 2,
        "no site is re-recorded deeper: {}",
        on.line()
    );
    // once per site: the program has six loop heads, so at most six re-records (one each), never a chain of them (the third loop recurses
    // deeper than any limit: its deep recording stops at the limit again and keeps the normal penalties)
    assert!(
        on.deep_sites <= 6,
        "a site is re-recorded more than once: {}",
        on.line()
    );
    // the deep recording is installed (the loop trace of the first loop) and the program runs on traces
    assert!(
        on.installed >= off.installed,
        "fewer traces with the deep limits: {} vs {}",
        on.line(),
        off.line()
    );
    // the IR bound: with a tiny bound no deep recording completes (TooLong), with the default bound one does
    let mut j = Job::new("j2_deep", "always");
    j.limits = "deep=8,deepins=40".into();
    let tiny = compare(vec![j]).remove(0).1.stats;
    assert!(
        tiny.aborts.get("TooLong").copied().unwrap_or(0) >= 1,
        "the IR bound of a deep recording does not fire: {}",
        tiny.line()
    );
    assert!(tiny.deep_sites <= 6, "{}", tiny.line());
}

/// P2 bundle 3: the loop-top diet (`budsub`: `sub r, n; jl` with a refunding stub, `pollr15`: the poll word addressed from `r15`, `fpool`: double constants from
/// the per-state pool and `x * 2.0` as `x + x`) in the trace modes with lockstep, exit storms, budgets (3 and 17), GC stress, the stack-move stress and the emulator;
/// `pollr15=0` and the shipped value are the controls (K3b: `budsub` and `fpool` are hard-wired on). Mutants `budget_refund_skip`, `budget_refund_short`, `poll_r15_disp_off`, `fpool_bits_off`, `mul2_any_const`,
/// `loopdiet_default_ignored` (the hand tests of `tr_asm` and `tr_poll` also catch them).
#[test]
fn p2_loopdiet_programs() {
    const ON: &str = "pollr15=1";
    let mut jobs = Vec::new();
    for prog in ["p2_fconst", "float_poly", "special_floats", "b4_poll"] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 3),
                ("", 17),
                ("-loop", 0),
                ("+emurun +verify", 0),
                ("-fwd -cse -loop -sink", 0),
                ("+membudget +verify", 0),
            ] {
                let mut j = Job::new(prog, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                j.limits = ON.into();
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                let mut j = Job::new(prog, trace).env("RUSTYNAIL_GC_STRESS", gc);
                j.limits = ON.into();
                jobs.push(j);
            }
            let mut j = Job::new(prog, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
            j.limits = ON.into();
            jobs.push(j);
            for l in ["pollr15=0", ""] {
                let mut j = Job::new(prog, trace);
                j.limits = l.into();
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "p2_fconst"
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits == ON
        {
            assert!(
                o.stats.installed >= 2 && o.stats.entered >= 1,
                "p2_fconst: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// P2 bundle 2: upvalue / closure specialisation (`uvsep`: upvalue cells recorded as different `UpVal`s are disjoint for forwarding under run-time `NE` guards)
/// in the trace modes with lockstep, exit storms, budgets (3 and 17),
/// GC stress, the stack-move stress and the emulator (K3b: `uvsep` is hard-wired on). Mutants `uvsep_no_guard`, `uvsep_first_guard_only`,
/// (the hand tests of `tr_loop` and `tr_policy` also catch them).
#[test]
fn p2_uvsep_programs() {
    const ON: &str = "";
    let mut jobs = Vec::new();
    for prog in ["p2_uvsep", "p2_uvroll", "upval_acc", "be_queens"] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 3),
                ("", 17),
                ("-loop", 0),
                ("+emurun +verify", 0),
                ("-fwd -cse -loop -sink", 0),
            ] {
                let mut j = Job::new(prog, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                j.limits = ON.into();
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                let mut j = Job::new(prog, trace).env("RUSTYNAIL_GC_STRESS", gc);
                j.limits = ON.into();
                jobs.push(j);
            }
            let mut j = Job::new(prog, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
            j.limits = ON.into();
            jobs.push(j);
            for l in ["maxside=0", "nest=0"] {
                let mut j = Job::new(prog, trace);
                j.limits = l.into();
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if (j.prog == "p2_uvsep" || j.prog == "p2_uvroll")
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits == ON
        {
            assert!(
                o.stats.installed >= 2 && o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// P2 bundle 1: `rbp` / `r14` as allocatable trace registers (`xregs`) in the trace modes with lockstep, exit storms, budgets (3 and 17), GC stress, the stack-move stress,
/// the emulator and randomised register allocation; `xregs=0` is the control, each bit is also run alone. Mutants `xregs_default_ignored`, `xregs_no_reloadk`,
/// `xregs_reloadk_partial`, `xregs_rec_r14` (the hand tests of `tr_asm` / `tr_ra` also catch them).
#[test]
fn p2_xregs_programs() {
    const ON: &str = "xregs=3";
    let mut jobs = Vec::new();
    for prog in [
        "p2_xregs",
        "int_rec2",
        "be_queens",
        "b4_div",
        "rec_fib",
        "field_rw",
        "lib_str",
    ] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("+verify +randra=11", 0),
                ("+verify +randra=23", 0),
                ("", 3),
                ("", 17),
                ("-loop", 0),
                ("+emurun +verify", 0),
                ("-fwd -cse -loop -sink", 0),
                ("+membudget +verify", 0),
            ] {
                let mut j = Job::new(prog, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                j.limits = ON.into();
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                let mut j = Job::new(prog, trace).env("RUSTYNAIL_GC_STRESS", gc);
                j.limits = ON.into();
                jobs.push(j);
            }
            let mut j = Job::new(prog, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
            j.limits = ON.into();
            jobs.push(j);
            // every exit restored by its stub (no side traces): the frame-rebuilding stubs jump into tier 1 through `JmpR` registers other than `V7`
            for l in ["xregs=0", "xregs=1", "xregs=2", "xregs=3,maxside=0"] {
                let mut j = Job::new(prog, trace);
                j.limits = l.into();
                jobs.push(j);
            }
            for opts in [
                "+exitstorm=3 +verify",
                "+exitstorm=5 +verify +randra=9",
                "+verify +randra=31",
            ] {
                let mut j = Job::new(prog, trace).opts(opts);
                j.limits = "xregs=3,maxside=0".into();
                jobs.push(j);
            }
        }
    }
    // native recursion (function-entry traces with a native frame push, which must not allocate `r14`)
    const XREC: &str = "recnat=1,recany=1,fnroot=1,fnmin=4,unroll=4,maxdepth=6,siderooms=1";
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("+verify +randra=11", 0),
            ("", 3),
            ("", 17),
            ("+emurun +verify", 0),
        ] {
            for xr in ["xregs=3", "xregs=0"] {
                let mut j = Job::new("p2_xregs_rec", trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                j.limits = format!("{xr},{XREC}");
                jobs.push(j);
            }
        }
        for gc in ["1", "2"] {
            let mut j = Job::new("p2_xregs_rec", trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = format!("xregs=3,{XREC}");
            jobs.push(j);
        }
        let mut j = Job::new("p2_xregs_rec", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = format!("xregs=3,{XREC}");
        jobs.push(j);
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "p2_xregs"
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits == ON
        {
            assert!(
                o.stats.installed >= 2 && o.stats.entered >= 1,
                "p2_xregs: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// Section 73 (`landfix`): the typed tier-1 landing labels rewrite the tag of a *dead* known register (a pruned snapshot entry holds a stale tag) instead of
/// leaving to the interpreter, and still verify every live one: the nest of `s73_landfix_nest` and the two P-X float-landing programs (a live register
/// whose tag differs from tier 1's static type: a rewrite there would corrupt it), with the knob on and `opencall` 0 / 1, in the trace modes with `+verify`
/// and small budgets. Mutant `landfix_live_rewrite`.
#[test]
fn s73_landfix_programs() {
    let mut jobs = Vec::new();
    for prog in ["px_typed_landing", "px_rec_landing", "s73_landfix_nest"] {
        for trace in ["always", "on2"] {
            for limits in [
                "landfix=1,opencall=1,recnat=1",
                "landfix=1,opencall=0,recnat=1",
            ] {
                for (opts, budget) in [("", 0), ("+verify", 0), ("", 17)] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(limits);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
            }
        }
    }
    let res = compare(jobs);
    assert!(
        res.iter()
            .any(|(j, o)| j.prog == "px_typed_landing" && o.stats.side_recorded >= 1),
        "px_typed_landing: no side trace recorded"
    );
}

/// Section 75 (`oframe`): snapshots and the writeback of a native self-call leave out the slots above the innermost frame's top: an exit inside an
/// inlined callee whose live registers lie above its caller's top, the permute shape, collectables in a returned frame with collections in between,
/// with the knob on and off, in the trace modes with `+verify`, exit storms, small budgets and GC stress. Mutant `oframe_root_top`.
#[test]
fn s75_oframe_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "oframe=1,retfuse=1",
            "oframe=0,retfuse=0",
            "oframe=1,retfuse=1,recnat=1",
            "oframe=1,retfuse=1,t4=0",
            "oframe=1,retfuse=3",
            "oframe=1,retfuse=3,recinl=3,sidepush=1",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s75_oframe", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s75_oframe", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    compare(jobs);
}

/// Section 75.7 (`dynunroll`): inlined `for` loops with run-time bounds unrolled up to a trip-count bound (counts that change between calls,
/// 0 / 1 / many / beyond the bound, negative and non-unit steps, nested loops, bounds from a table, early returns), knob 16 / 2 / 0, in the trace
/// modes with `+verify`, exit storms, budget 17 and GC stress 2. Mutants `dynunroll_count_const`, `dynunroll_skip_unguarded`.
#[test]
fn s75_dynunroll_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "dynunroll=16",
            "dynunroll=2",
            "dynunroll=0",
            "dynunroll=16,loopunroll=4",
            "dynunroll=80",
            // section 79.7: the adaptive ban (every hot exit at an unrolled loop's guards bans the site and re-records) and the policy bits
            "dynunroll=72,dynmiss=1",
            "dynunroll=72,dynmiss=3,dynpol=31",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s75_dynunroll", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s75_dynunroll", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
        // a bound that changes after the loop was recorded as skipped. Detector of `dynunroll_skip_unguarded` on 5.4
        jobs.push(Job::new("s75_dyn_skip", trace).limits_s("dynunroll=16"));
    }
    compare(jobs);
}

/// Section 75.9 (`recinl`): continuation and loop recordings inline root-frame self-calls as an unroll chain whose last self-call is the native push
/// that materialises it: method recursion with loops (permute, a tree walk, a recursion called with fewer arguments, a callee replaced mid-run, errors
/// from depth), `recinl` 2 / 3 / 4 / 0, with `dynunroll`, in the trace modes with `+verify`, exit storms, budget 17 and GC stress 2; also the h7 / e1
/// recursion programs with `recinl=3`. Detector of the chain mutants `h9_inl_savedpc_off`, `h9_inl_push_skip`, `h9_inl_bump_off` in this setting.
#[test]
fn s75_recinl_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "recinl=2",
            "recinl=3",
            "recinl=4,dynunroll=16",
            "recinl=0",
            "recinl=2,sidepush=1",
            "recinl=3,sidepush=1",
            "recinl=4,sidepush=1,dynunroll=80",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s75_recinl", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s75_recinl", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
        for p in [
            "s75_oframe",
            "h7_02_rec_shapes",
            "h7_03_rec_closures_varargs",
            "e1_01_unroll_shapes",
        ] {
            jobs.push(Job::new(p, trace).opts("+verify").limits_s("recinl=3"));
            jobs.push(
                Job::new(p, trace)
                    .opts("+verify")
                    .limits_s("recinl=3,sidepush=1"),
            );
        }
    }
    compare(jobs);
}

/// Section 77.14 (`t1g` bit 2): generic `for` over Lua closure iterators pushed as flat frames by tier 1: results nil-filled and cut,
/// iterators with three parameters and varargs, errors with levels and tracebacks, `debug.getinfo` of the caller, coroutine yields from inside
/// the iterator, hooks installed mid-loop, deep recursion inside the iterator, callable tables / C functions as iterators, a closure pipeline;
/// `t1g` 7 / 3 (also with `retf` bit 9, section 77.15) in the trace modes (and traces off), `+verify`, exit storms, budget 17, GC stress 2.
/// Mutants `t1g_tflat_params_skip`, `t1g_tflat_top_short`.
#[test]
fn s77_tflat_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on", "t1x"] {
        for limits in ["t1g=7", "t1g=3", "t1g=7,retf=695", "t1g=3,retf=695"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s77_tflat", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s77_tflat", trace)
                .limits_s("t1g=7")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    compare(jobs);
}

/// Section 77.17 (`polyhead`): one generic-`for` head serving many pipelines (nested, with data-dependent inner loops) under the polymorphic-head
/// rule, `t1g` 7 / 3, in the trace modes, with `+verify` and exit storms.
#[test]
fn s77_polyhead_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["t1g=7,polyhead=52", "t1g=3,polyhead=52", "t1g=7,polyhead=2"] {
            for opts in ["", "+verify", "+exitstorm=3 +verify"] {
                jobs.push(Job::new("s77_polyhead", trace).opts(opts).limits_s(limits));
            }
        }
    }
    compare(jobs);
}

/// Section 82.1 (`pfam`): per-iterator trace families: one generic-`for` head serving many pipelines (same prototype over different upvalue
/// closures, nested), C-function iterators and a callable table through one head, fresh closures under collections, the iterator replaced by
/// `debug.setlocal`, a yield and an error inside the iterator; families on demand / from the start (bit 5), with and without upvalue keys
/// (bit 4), two members (slots recycled and refused), `t1g` 7 / 3, the trace modes, `+verify`, exit storms, budget 17, GC stress 2; and the
/// pipeline programs of 77.14 / 77.17 with families. Mutants `pfam_member_cell_stub`, `pfam_guard_free_entry`.
#[test]
fn s82_pfam_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "t1g=7,pfam=24",
            "t1g=3,pfam=56",
            "t1g=7,pfam=34",
            "t1g=7,pfam=36",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s82_pfam", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s82_pfam", trace)
                .limits_s("t1g=7,pfam=56")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
        for name in ["s77_polyhead", "s77_tflat"] {
            for limits in ["t1g=7,pfam=24", "t1g=7,pfam=36"] {
                jobs.push(Job::new(name, trace).opts("+verify").limits_s(limits));
            }
        }
    }
    compare(jobs);
}

/// Section 127B.1 (`pfam` bit 6): function-entry families of closure pipeline stages (`s127b_fnfam`: one `filter` prototype over several predicate
/// and source prototypes, nested filters, a recursive local function, an upvalue replaced under a running root, an error in a predicate, a
/// coroutine source) with the families off (`pfam=24`) and on (88), the trace modes, `+verify`, exit storms, budget 17, GC stress 2.
#[test]
fn s127b_fnfam_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["pfam=88", "pfam=24", "pfam=82", "pfam=88,closrec=1"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s127b_fnfam", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        for limits in ["pfam=88", "pfam=88,closrec=1"] {
            for stress in ["1", "2"] {
                jobs.push(
                    Job::new("s127b_fnfam", trace)
                        .limits_s(limits)
                        .env("RUSTYNAIL_GC_STRESS", stress),
                );
            }
        }
        jobs.push(
            Job::new("s82_pfam", trace)
                .opts("+verify")
                .limits_s("t1g=7,pfam=88"),
        );
    }
    compare(jobs);
}

/// Section 127B.1: the counters of the function-entry families: with bit 6 the `filter` closures switch their family on and record members, the
/// recursive `walk` does not, and the nested filters hit the four-entry dispatch cache (few misses); without bit 6 no function family exists.
/// Mutants `fnfam_key_shallow`, `fnfam_any_fn`, `fnfam_recursive`, `fam_cache_one`.
#[test]
fn s129b_closrec_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["closrec=0", "closrec=1", "closrec=3"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s129b_closrec", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        for stress in ["1", "2"] {
            jobs.push(
                Job::new("s129b_closrec", trace)
                    .limits_s("closrec=3")
                    .env("RUSTYNAIL_GC_STRESS", stress),
            );
        }
    }
    let outs = compare(jobs);
    // the closure path is reached: with `closrec` fewer `Nyi(Closure)` aborts, and no recording diverges from the interpreter (the lockstep
    // runs in every debug child: before 129B.1 every recorded `CLOSURE` diverged there, so none was ever compiled by a test)
    let nyi = |o: &Out| o.stats.aborts.get("Nyi(Closure)").copied().unwrap_or(0);
    for trace in ["always", "on2"] {
        let pick = |l: &str| {
            outs.iter()
                .find(|(j, _)| j.trace == trace && j.limits == l && j.opts == "+verify")
                .map(|(_, o)| o)
                .expect("job")
        };
        let (off, on, ext) = (pick("closrec=0"), pick("closrec=1"), pick("closrec=3"));
        assert!(
            nyi(on) + 4 <= nyi(off) && !on.stats.aborts.contains_key("Diverge"),
            "{trace}: closrec=1 {} / closrec=0 {}",
            on.stats.line(),
            off.stats.line()
        );
        // (bit 1: inherited upvalues, three and four upvalues, main-chunk closures without captures)
        assert!(
            nyi(ext) + 2 <= nyi(on) && !ext.stats.aborts.contains_key("Diverge"),
            "{trace}: closrec=3 {} / closrec=1 {}",
            ext.stats.line(),
            on.stats.line()
        );
    }
}

/// Section 129B.1 (`sidefnh`, `fnineff`): loops that start a function (`flatmap`, `filter` over closure sources), left by a `return` at every
/// call. The side traces of the function-entry family members jump back to the function-entry head and link there (with `sidefnh=0` they
/// record around the loop again and fail): the knobs on / off, the trace modes, `+verify`, exit storms, budget 17, GC stress 1 / 2, and the
/// side-failure count of the `on2` run. Mutant `sidefnh_no_member`.
#[test]
fn s129b_fnloop_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "",
            "sidefnh=0",
            "fnineff=0",
            "sidefnh=0,fnineff=0,closrec=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s129b_fnloop", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        for stress in ["1", "2"] {
            jobs.push(Job::new("s129b_fnloop", trace).env("RUSTYNAIL_GC_STRESS", stress));
        }
    }
    let outs = compare(jobs);
    // (5.4 bytecode: under `on2` the function-entry root is entered too rarely there for its exits to matter; `on` shows the effect)
    let mode = if cfg!(rustynail_lua54) { "on" } else { "on2" };
    let pick = |l: &str| {
        outs.iter()
            .find(|(j, _)| {
                j.trace == mode
                    && j.limits == l
                    && j.opts.is_empty()
                    && j.budget.is_none()
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    let (on, off) = (pick(""), pick("sidefnh=0"));
    assert!(
        on.side_failed < off.side_failed,
        "side recordings at the function-entry head do not link: {} (sidefnh=0: {})",
        on.line(),
        off.line()
    );
}

#[test]
fn s127b_fnfam_counters() {
    let outs = compare(vec![
        Job::new("s127b_fnfam", "on2").limits_s("pfam=88"),
        Job::new("s127b_fnfam", "on2").limits_s("pfam=24"),
    ]);
    let on = &outs[0].1.stats.pfam;
    let off = &outs[1].1.stats.pfam;
    // (the only function family that qualifies is `filter`'s closure: `map`'s is loop-free, `walk` is recursive, `records` / `range` call nothing)
    assert_eq!(
        on[0],
        off[0] + 1,
        "function families switched on: {on:?} (off: {off:?})"
    );
    assert!(
        on[2] >= off[2] + 4,
        "too few member recordings: {on:?} (off: {off:?})"
    );
    assert!(
        on[1] < 400,
        "the dispatch cache misses at every nested element: {on:?}"
    );
}

/// Section 124B.1: a lazy-aware side trace whose parent is not lazy-aware (an eager side trace of `map`'s closure that pushed the frame of a
/// loop-free callee natively and left at its entry) starts its own region. Before, it completed a region nobody had started: `lazy_root` was what
/// an earlier region had left (a frame of the finished coroutine of part 6), the completion walk passed the base frame (SIGSEGV, found as the
/// crash of `s82_pfam` under GC stress 1 once spare `CallInfo`s were kept; with them freed the stale node's address was usually reused by a
/// frame of the walk). The process configuration (`TR_CORE_PROCESS=1`) under GC stress 1 and 2, generational, with exit storms (the formation of
/// these jobs does not reach the case: `rnlua`'s does, and `vm_corpus` runs `s82_pfam` / `s124b_lazyside` under GC stress 1; the entry store is
/// `tr_asm::hand_lazy_side_region_stores_the_region_root`, mutant `lazy_side_region_unset`).
#[test]
fn s124b_lazy_side_region_programs() {
    let mut jobs = Vec::new();
    for (p, trace) in ["on", "always", "on2"]
        .iter()
        .flat_map(|t| [("s82_pfam", *t), ("s124b_lazyside", *t)])
    {
        for stress in ["1", "2"] {
            jobs.push(
                Job::new(p, trace)
                    .env("TR_CORE_PROCESS", "1")
                    .env("RUSTYNAIL_GC_STRESS", stress),
            );
        }
        jobs.push(Job::new(p, trace).env("TR_CORE_PROCESS", "1"));
        jobs.push(
            Job::new(p, trace)
                .env("TR_CORE_PROCESS", "1")
                .env("TR_CORE_GCMODE", "gen"),
        );
        jobs.push(
            Job::new(p, trace)
                .opts("+exitstorm=3 +verify")
                .env("TR_CORE_PROCESS", "1"),
        );
    }
    compare(jobs);
}

/// Section 124B.3 (`hdrbar` default 9): the peels across barriers whose body reuses less than a tenth of the trace are declined (the recorded
/// rolled trace runs); `hdrbar=1` keeps every one. `s111_hdrbar` in the trace modes, with `+verify`. Mutant `hdrbar_worth_any`.
#[test]
fn s124b_hdrbar_worth() {
    let mut jobs = Vec::new();
    for trace in ["on2", "always"] {
        jobs.push(Job::new("s111_hdrbar", trace));
        jobs.push(Job::new("s111_hdrbar", trace).opts("+verify"));
        jobs.push(Job::new("s111_hdrbar", trace).limits_s("hdrbar=1"));
    }
    let outs = compare(jobs);
    for (j, o) in &outs {
        if j.limits.is_empty() {
            assert!(o.stats.hdrbar_declined > 0, "{}: no peel declined", j.tag());
        } else {
            assert_eq!(
                o.stats.hdrbar_declined,
                0,
                "{}: hdrbar=1 declined a peel",
                j.tag()
            );
        }
    }
}

/// Section 221 (`hdrbar` bit 5, default 57): a small loop keeps its peel across barriers (`s221_small`), which `hdrbar=25` declines; a small
/// `gmatch` loop is declined as before (`s221_gmatch`), and so is the re-recording of a head that was flushed (`s221_reflush`). The trace
/// modes, `+verify`, exit storms. Mutants `hdrbar_small_never`, `hdrbar_small_gmatch`, `hdrbar_small_reflush`.
#[test]
fn s221_hdrbar_smallpeel() {
    let mut jobs = Vec::new();
    for p in ["s221_small", "s221_gmatch", "s221_reflush"] {
        for trace in ["on2", "always"] {
            jobs.push(Job::new(p, trace));
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3"));
        }
        jobs.push(Job::new(p, "on2").limits_s("hdrbar=25"));
    }
    let outs = compare(jobs);
    for (j, o) in &outs {
        if !j.opts.is_empty() {
            continue;
        }
        let kept = j.prog == "s221_small";
        if kept && j.limits.is_empty() {
            assert_eq!(o.stats.hdrbar_declined, 0, "{}: a peel declined", j.tag());
            assert!(o.stats.peeled > 0, "{}: nothing peeled", j.tag());
        } else {
            assert!(o.stats.hdrbar_declined > 0, "{}: no peel declined", j.tag());
        }
    }
}

/// Section 131B.2 (`hdrbar` bit 4, default 25): peels across barriers that the prediction declines are not built, and a head whose peel was
/// declined does not build it again when it records again (`s131b_hdrbar`: two loops re-recorded after a type change, a long body, a peel that
/// is worth it); `hdrbar=9` builds every one. The trace modes, `+verify`, exit storms, GC stress 2. Mutants `hdrbar_predict_never`,
/// `hdrbar_nopeel_forgotten`.
#[test]
fn s131b_hdrbar_predict() {
    let mut jobs = Vec::new();
    for trace in ["on2", "always"] {
        jobs.push(Job::new("s131b_hdrbar", trace));
        // (section 221: the default keeps the peel of the small loops; the counters are those of the rule without bit 5)
        jobs.push(Job::new("s131b_hdrbar", trace).limits_s("hdrbar=25"));
        jobs.push(Job::new("s131b_hdrbar", trace).opts("+verify"));
        jobs.push(Job::new("s131b_hdrbar", trace).opts("+exitstorm=3"));
        jobs.push(Job::new("s131b_hdrbar", trace).limits_s("hdrbar=9"));
    }
    jobs.push(Job::new("s131b_hdrbar", "on2").env("RUSTYNAIL_GC_STRESS", "2"));
    let outs = compare(jobs);
    for (j, o) in &outs {
        if j.limits == "hdrbar=25" {
            assert!(
                o.stats.hdrbar_notbuilt > 0,
                "{}: no peel declined before it was built",
                j.tag()
            );
            assert!(
                o.stats.hdrbar_remembered > 0,
                "{}: no declined peel remembered",
                j.tag()
            );
        } else if j.limits == "hdrbar=9" {
            assert_eq!(
                o.stats.hdrbar_notbuilt,
                0,
                "{}: hdrbar=9 did not build a peel",
                j.tag()
            );
        }
    }
}

/// Section 131B.1 (`retf` bits 13 / 14): side traces of function-entry roots that pop into the caller (`retf=25271`: bits 2 + 9 + 13 + 14 on
/// the default): nbody's shape (the popping side trace stops in front of the main loop's back edge), havlak's (a long loop-free continuation
/// refuses the pop), a type change and an error behind the pops; the trace modes, `+verify`, exit storms, budget 17, GC stress 1 / 2, against the
/// interpreter. Asserts the caller-loop stops with the bits and none with `retf=695`. Mutants `retf_caller_unroll`, `retf_popcont_any`.
#[test]
fn s131b_retf_programs() {
    let on = "retf=25271";
    let mut jobs = Vec::new();
    for trace in ["on", "on2", "always"] {
        jobs.push(Job::new("s131b_retf", trace).limits_s(on));
        jobs.push(Job::new("s131b_retf", trace).limits_s("retf=695"));
        jobs.push(Job::new("s131b_retf", trace).limits_s(on).opts("+verify"));
        jobs.push(
            Job::new("s131b_retf", trace)
                .limits_s(on)
                .opts("+exitstorm=3"),
        );
    }
    jobs.push(Job::new("s131b_retf", "on2").limits_s(on).budget(17));
    for stress in ["1", "2"] {
        jobs.push(
            Job::new("s131b_retf", "on")
                .limits_s(on)
                .env("RUSTYNAIL_GC_STRESS", stress),
        );
    }
    let outs = compare(jobs);
    let mut stops = 0;
    let mut refused = 0;
    for (j, o) in &outs {
        if j.limits == "retf=695" {
            assert_eq!(o.stats.retf131, [0, 0], "{}: bits 13 / 14 off", j.tag());
        } else if j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() {
            stops += o.stats.retf131[0];
            refused += o.stats.retf131[1];
        }
    }
    // (5.4 pops only where `inner_ret` allows, section C63: no caller-loop stop there)
    assert!(stops > 0 || cfg!(rustynail_lua54), "no caller-loop stop");
    assert!(refused > 0, "no long continuation refused");
}

/// Section 101.1 (`tailf0`): TAILF on the entry frame of a side trace (before any pop) and the root native tail call followed by its pop: the
/// raytrace sky-path shape from two call sites, type changes after the TAILF, arity mismatches, errors with levels, tracebacks and `istailcall`
/// inside the tail-called function, `__gc` / `__metatable` metatables; the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2.
/// Asserts that both shapes form with the knob and none without. Mutants `tailf0_*`, `tailnat0_*`.
#[test]
fn s101_tailf0_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "tailf0=1",
            "tailf0=3",
            "tailf0=7",
            "tailf0=1,innerlink=15",
            "tailf0=1,retf=1203",
            "tailf0=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s101_tailf0", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s101_tailf0", trace)
                .limits_s("tailf0=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().tailf0, 0);
    assert_eq!(TrLimits::parse("tailf0=1").0.tailf0, 1);
    assert_eq!(TrLimits::parse("tailf0=3").0.tailf0, 3);
    let plain = |j: &Job| j.opts.is_empty() && j.budget.is_none() && j.env.is_empty();
    let (mut tf, mut tn) = (0u64, 0u64);
    for (j, o) in &res {
        if j.limits == "tailf0=0" {
            assert_eq!(o.stats.stitch_use[6..8], [0, 0], "{}: tailf0=0", j.tag());
        }
        if j.limits == "tailf0=1" && plain(j) {
            tf += o.stats.stitch_use[6];
            tn += o.stats.stitch_use[7];
        }
    }
    // (5.4: TAILF and `RETF` are inert, C63)
    if !cfg!(rustynail_lua54) {
        assert!(
            tf > 0 && tn > 0,
            "tailf0=1 forms TAILF {tf} and native tail pops {tn}"
        );
    }
}

/// Section 111B.8 (`budhoist` bit 1): counted loops whose only helper calls are write barriers (tests/vm/s111_bhtbar.lua: strings and
/// tables stored into tables across collections, trip counts 0 / 1 / many, a guard leaving the loop, nested loops, a count hook); `budhoist`
/// 3 / 1 / 0, the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2. Asserts such loops are admitted with the bit and
/// never without. Mutant `bhtbar_never`.
#[test]
fn s111_bhtbar_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "budhoist=3,pollk=64,bhmin=0",
            "budhoist=3",
            "budhoist=1,pollk=64,bhmin=0",
            "budhoist=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s111_bhtbar", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s111_bhtbar", trace)
                .limits_s("budhoist=3,pollk=64,bhmin=0")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::parse("budhoist=3").0.budhoist, 3);
    let mut n = 0u64;
    for (j, o) in &res {
        if !j.limits.starts_with("budhoist=3") {
            assert_eq!(o.stats.bhtbar, 0, "{}: bit 1 off", j.tag());
        } else if j.opts.is_empty() && j.budget.is_none() && j.env.is_empty() {
            n += o.stats.bhtbar;
        }
    }
    assert!(n > 0, "budhoist=3 admits loops with barrier calls: {n}");
}

/// Section 111B.6 / 111B.7 (`recx`, `topstub`): the tree-walking evaluator shapes of tests/vm/s111_recx.lua (long returns of a function with
/// a generic `for`, root tail calls of pure and impure functions, `RETURN0` into sites that want one result, continuation heads that consume
/// all results, native returns into callers of another function with one / two / no / all results wanted, exits at consumers, errors and
/// metamethods inside the tail-called body, a pending closing value at a long return); `recx` 61 / 63 / 0 with and without `topstub`, single
/// bits, the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2. Asserts every rule is taken with its bit and none without.
/// Mutants `recx_*`, `topstub_*`.
#[test]
fn s111_recx_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "recx=61,topstub=1",
            "recx=63,topstub=1",
            "recx=63,topstub=0",
            "recx=1,topstub=1",
            "recx=2,topstub=1",
            "recx=45,topstub=1",
            "recx=0,topstub=1",
            "recx=0,topstub=0",
            // (section 117: bit 4 alone: the entry tops' wrong results of section 111-I came under the storms)
            "recx=16,topstub=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=5", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s111_recx", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s111_recx", trace)
                .limits_s("recx=63,topstub=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().recx, 0);
    assert_eq!(TrLimits::default().topstub, 0);
    assert_eq!(TrLimits::parse("recx=61").0.recx, 61);
    assert_eq!(TrLimits::parse("topstub=1").0.topstub, 1);
    let plain = |j: &Job| j.opts.is_empty() && j.budget.is_none() && j.env.is_empty();
    let mut sum = [0u64; 7];
    for (j, o) in &res {
        if j.limits == "recx=0,topstub=0" {
            assert_eq!(o.stats.recx, [0; 7], "{}: recx=0,topstub=0", j.tag());
        }
        if j.limits == "recx=0,topstub=1" {
            assert_eq!(o.stats.recx[..6], [0; 6], "{}: recx=0", j.tag());
        }
        if j.limits == "recx=63,topstub=0" {
            assert_eq!(o.stats.recx[6], 0, "{}: topstub=0", j.tag());
        }
        if j.limits == "recx=63,topstub=1" && plain(j) {
            for (s, x) in sum.iter_mut().zip(o.stats.recx) {
                *s += x;
            }
        }
    }
    // (5.4: the native recursion protocol records the same shapes; the long returns come from the same compiler rule)
    assert!(
        sum.iter().all(|&x| x > 0),
        "recx=63,topstub=1: long returns, tail stitches, tail inlines, nil fills, entry tops, foreign returns, top stubs {sum:?}"
    );
}

/// Section 102.3 (`cloop` bit 1): counted loops with back-edge moves assembled with the moves in front of the counted tail (tests/vm/s102_cloopmv.lua:
/// shifted locals read after the loop, swaps, float and table carries, guard exits mid-loop, nested loops, trip counts 0 / 1 / many); `cloop` 3 / 1,
/// with `budhoist=1,pollk=64,bhmin=0`, the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2. Asserts the form is taken with bit 1 and
/// never without. Mutant `cloopmv_snap_ignored`.
#[test]
fn s102_cloopmv_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["cloop=3", "cloop=1", "cloop=3,budhoist=1,pollk=64,bhmin=0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s102_cloopmv", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s102_cloopmv", trace)
                .limits_s("cloop=3")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().cloop, 11);
    let mut used = 0u64;
    for (j, o) in &res {
        if j.limits == "cloop=1" {
            assert_eq!(o.stats.cloopmv, 0, "{}: cloop=1", j.tag());
        }
        if j.limits == "cloop=3" && j.opts.is_empty() && j.budget.is_none() && j.env.is_empty() {
            used += o.stats.cloopmv;
        }
    }
    assert!(
        used > 0,
        "cloop=3 assembles counted tails with back-edge moves"
    );
}

/// Section 111B-R (R4, `tlpred`): side recordings that start at one code position and run into the length limit (tests/vm/r111_tlpred.lua: a
/// rare branch with a long body in a function called from three loops); `tlpred` 0 / 2 (blacklist) / 10 (short leash), the trace modes,
/// `+verify`, exit storms, budgets 3 and 17, GC stress 2. Asserts predictions with the knob and none without. Mutant `recd_tlpred_never`.
#[test]
fn r111_tlpred_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["tlpred=0", "tlpred=2", "tlpred=10"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("r111_tlpred", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("r111_tlpred", trace)
                .limits_s("tlpred=2")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let (mut with, mut without) = (0u64, 0u64);
    for (j, o) in &res {
        if j.opts.is_empty() && j.budget.is_none() && j.env.is_empty() {
            if j.limits == "tlpred=0" {
                without += o.stats.tlpred_side;
            } else {
                with += o.stats.tlpred_side;
            }
        }
    }
    assert!(with > 0, "tlpred predicts no side recording");
    assert_eq!(without, 0, "tlpred=0 predicts");
}

/// Section 111B-R: the recorder and tier-1 compile-speed levers (`RMODEL`, `RPOOL`, `RSTEP`, `RFOLD`, `T1LOW`; since section 137K the only
/// paths): programs with metamethods, closures, recursion and table shapes run with and without the lockstep (`lockstep=0` is what a process
/// runs), `+verify`, exit storms and GC stress 2, give the reference results and install traces. Mutants `recd_model_light_always`,
/// `recd_pool_dirty`, `t1c_peephole_keep_jmp`, `t1c_types_drop_last`.
#[test]
fn r111_recorder_levers() {
    let progs = ["s102_gmtid", "s104_abpred", "s110_cloopsp", "s102_cloopmv"];
    let mut jobs = Vec::new();
    for prog in progs {
        for trace in ["always", "on2"] {
            for limits in ["", "lockstep=0"] {
                jobs.push(Job::new(prog, trace).limits_s(limits));
                jobs.push(Job::new(prog, trace).opts("+verify").limits_s(limits));
            }
            jobs.push(
                Job::new(prog, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s("lockstep=0"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .limits_s("lockstep=0")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let count = |prog: &str, trace: &str, limits: &str| -> (u64, u64) {
        res.iter()
            .find(|(j, _)| {
                j.prog == prog
                    && j.trace == trace
                    && j.limits == limits
                    && j.opts.is_empty()
                    && j.env.is_empty()
            })
            .map(|(_, o)| (o.stats.recorded, o.stats.installed))
            .expect("job ran")
    };
    for prog in progs {
        for trace in ["always", "on2"] {
            assert!(count(prog, trace, "").1 > 0, "{prog} [{trace}]: no trace");
            assert!(
                count(prog, trace, "lockstep=0").1 > 0,
                "{prog} [{trace}] lockstep=0: no trace"
            );
        }
    }
}

/// Section 110.4 (`cloop` bit 3): counted loops whose carried values live in spill slots (tests/vm/s110_cloopsp.lua and the s102 program): `cloop`
/// 11 / 3, with the hoisted budget, the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2. Asserts more counted tails with moves with
/// bit 3 than without. Mutant `cloopsp_never`.
#[test]
fn s110_cloopsp_programs() {
    let mut jobs = Vec::new();
    for prog in ["s110_cloopsp", "s102_cloopmv"] {
        for trace in ["always", "on2", "on"] {
            for limits in [
                "cloop=11",
                "cloop=3",
                "cloop=11,budhoist=1,pollk=64,bhmin=0",
            ] {
                for (opts, budget) in [
                    ("", 0),
                    ("+verify", 0),
                    ("+exitstorm=3 +verify", 0),
                    ("", 3),
                    ("", 17),
                ] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(limits);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
            }
            jobs.push(
                Job::new(prog, trace)
                    .limits_s("cloop=11")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let (mut with, mut without) = (0u64, 0u64);
    for (j, o) in &res {
        if j.prog == "s110_cloopsp" && j.opts.is_empty() && j.budget.is_none() && j.env.is_empty() {
            if j.limits == "cloop=11" {
                with += o.stats.cloopmv;
            } else if j.limits == "cloop=3" {
                without += o.stats.cloopmv;
            }
        }
    }
    // (5.4: the loops of the program carry no value in a spill slot there (2 tails with moves either way): the form is checked on 5.5)
    assert!(
        with > without || (cfg!(rustynail_lua54) && with == without),
        "cloop=11 assembles more counted tails with moves than cloop=3: {with} vs {without}"
    );
}

/// Section 111A.3 (`sinkdead`): sunk tables that only dead slots name at an exit are not built (tests/vm/s111_sinkdead.lua: tables made by an inlined
/// source and rejected by a predicate, a table live in the caller while its callee exits, a table live in a local with a dead copy in a returned
/// callee's slots); `sinkdead` 0 / 1 with sinking on every trace kind, the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2. Asserts
/// tables left unbuilt with the knob and none without. Mutants `sinkdead_never`, `sinkdead_any_slot`, `sinkdead_caller_pc`.
#[test]
fn s111_sinkdead_programs() {
    // (section 184AS: `snaplive` renames the dead collectable entries to nil before the sinking sees them; the test pins it off to keep the pass under test busy)
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "sinkdead=1,snaplive=0",
            "sinkdead=0,snaplive=0",
            "sinkdead=1,sinkside=1,sinkseg=1,snaplive=0",
            "sinkdead=0,sinkside=1,sinkseg=1,snaplive=0",
            "sinkdead=1,sinkside=1,sinkseg=1,hdrbar=2,snaplive=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s111_sinkdead", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s111_sinkdead", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
        // (section 185AT: `s185_sinkdead_live`, tables a live slot and a dead one name at the same exit, with `snaplive` pinned off (sinkdead decides
        // alone) and left at its default 7 (the dead copy is renamed to nil before the sinking sees it: the output must be the same))
        for limits in [
            "sinkdead=1,snaplive=0",
            "sinkdead=1,snaplive=7",
            "sinkdead=1,sinkside=1,sinkseg=1,hdrbar=2,snaplive=0",
            "sinkdead=1,sinkside=1,sinkseg=1,hdrbar=2,snaplive=7",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
            ] {
                let mut j = Job::new("s185_sinkdead_live", trace)
                    .opts(opts)
                    .limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s185_sinkdead_live", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let (mut with, mut without) = (0u64, 0u64);
    for (j, o) in &res {
        if j.limits.starts_with("sinkdead=1") {
            with += o.stats.sinkdead;
        } else {
            without += o.stats.sinkdead;
        }
    }
    assert!(with > 0, "sinkdead=1 leaves no sunk table unbuilt");
    assert_eq!(without, 0, "sinkdead=0 leaves sunk tables unbuilt");
}

/// Section 111A.5 (`sinkphi`): tables carried by a peeled loop are sunk with `PHI`s of their fields (tests/vm/s111_sinkphi.lua: an accumulator
/// with a metatable, exits in the middle of the loop that read the table behind them, a field the next iteration does not read, two carried
/// tables exchanged, a string field, a second local naming the carried table, an error raised with the table live, a field changing type);
/// `sinkphi` 0 / 1 (with `hdrbar=1`), also with sinking on every trace kind, the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress
/// 2. Asserts tables sunk with the knob and none without. Mutants `sinkphi_never`, `sinkphi_stale_field`.
#[test]
fn s111_sinkphi_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "hdrbar=1,sinkphi=1",
            "hdrbar=1,sinkphi=0",
            "hdrbar=2,sinkphi=1,sinkside=1,sinkseg=1,sinkdead=1",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s111_sinkphi", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s111_sinkphi", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let (mut with, mut without) = (0u64, 0u64);
    for (j, o) in &res {
        if j.limits.contains("sinkphi=1") {
            with += o.stats.sinkphi;
        } else {
            without += o.stats.sinkphi;
        }
    }
    assert!(with > 0, "sinkphi=1 sinks no loop-carried table");
    assert_eq!(without, 0, "sinkphi=0 sinks loop-carried tables");
}

/// Section 111A.4 (`hdrbar`): traces with allocations, insertions and `TSET`s go through the forward / loop pass with those ops as barriers
/// (tests/vm/s111_hdrbar.lua: constructors read back and passed on, tables growing by insertion while their fields are read through a second
/// reference, arrays growing in the loop that reads them, `setmetatable` of fresh and of shared tables, string building); `hdrbar` 0 / 1 / 2, the trace
/// modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2. Asserts optimised traces with the knob, none without, and that the knob does not
/// multiply the exits (a stale header load fails its guard at every iteration). Mutants `hdrbar_never`, `hdrbar_no_cut`, `hdrbar_tab_no_cut`,
/// `hdrbar_fresh_any`, `hdrbar_newref_any_table`.
#[test]
fn s111_hdrbar_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "hdrbar=2",
            "hdrbar=1",
            "hdrbar=0",
            "hdrbar=2,sinkside=1,sinkseg=1,sinkdead=1",
            // (section 117: with forwarding while recording (`nofwd=1`, section 113C) the side / stitched traces no longer pass the copy, so
            // level 2 reaches them only on the copy's path)
            "hdrbar=2,nofwd=0",
            "hdrbar=1,nofwd=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s111_hdrbar", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s111_hdrbar", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let (mut with, mut without) = (0u64, 0u64);
    let (mut ex1, mut ex0) = (0u64, 0u64);
    let mut peeled_only = 0u64;
    let (mut with_copy, mut peeled_copy) = (0u64, 0u64);
    for (j, o) in &res {
        let plain = j.opts.is_empty() && j.budget.is_none() && j.env.is_empty();
        if j.limits == "hdrbar=2,nofwd=0" {
            with_copy += o.stats.hdrbar;
        } else if j.limits == "hdrbar=1,nofwd=0" {
            peeled_copy += o.stats.hdrbar;
        } else if j.limits == "hdrbar=2" {
            with += o.stats.hdrbar;
            if plain {
                ex1 += o.stats.exits;
            }
        } else if j.limits == "hdrbar=1" {
            peeled_only += o.stats.hdrbar;
        } else if j.limits == "hdrbar=0" {
            without += o.stats.hdrbar;
            if plain {
                ex0 += o.stats.exits;
            }
        }
    }
    assert!(with > 0, "hdrbar=2 optimises no trace across a barrier");
    assert!(
        peeled_only > 0 && peeled_only <= with,
        "hdrbar=1 takes the peeled loops only: {peeled_only} against {with} traces"
    );
    assert!(
        peeled_copy > 0 && peeled_copy < with_copy,
        "nofwd=0: hdrbar=1 takes the peeled loops only: {peeled_copy} against {with_copy} traces"
    );
    assert_eq!(without, 0, "hdrbar=0 optimises traces across barriers");
    // (a header load that survives the insertion that changes it fails its guard in every iteration of the 6000 of part 3: three plain jobs)
    assert!(
        ex1 <= ex0 + 2000,
        "hdrbar=2 multiplies the exits: {ex1} against {ex0}"
    );
}

/// Section 111A-L: the fused long-string `==` (`streqx`), the hoisted budget with barrier / string-compare call sites (`bhcall`), dead
/// collectable temporaries restored as nil (`prunenil`) and the `lower` / `upper` identity (`caseid`, `RUSTYNAIL_STR_FAST` bit 256):
/// tests/vm/s111_lib.lua with each knob on and off and all together, the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2.
/// Asserts fused compares / hoisted loops / nil entries with the knobs and none (or fewer) without. Mutants `streqx_*`, `bhcall_never`,
/// `prunenil_never`, `caseid_any`.
#[test]
fn s111_lib_programs() {
    const ALL: &str = "streqx=1,bhcall=1,prunenil=1,budhoist=1,pollk=64,bhmin=0";
    const NONE: &str = "streqx=0,bhcall=0,prunenil=0,budhoist=1,pollk=64,bhmin=0";
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            ALL,
            NONE,
            "streqx=1,bhcall=0,prunenil=0",
            "streqx=1,bhcall=0,prunenil=1",
            "streqx=0,bhcall=1,prunenil=0,budhoist=1,pollk=64,bhmin=0",
            "streqx=0,bhcall=0,prunenil=1",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                for sf in ["503", "247"] {
                    if sf == "247" && (limits != ALL || !opts.is_empty() || budget != 0) {
                        continue;
                    }
                    let mut j = Job::new("s111_lib", trace)
                        .opts(opts)
                        .limits_s(limits)
                        .env("RUSTYNAIL_STR_FAST", sf);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
            }
        }
        jobs.push(
            Job::new("s111_lib", trace)
                .limits_s(ALL)
                .env("RUSTYNAIL_STR_FAST", "503")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
        // (section 120D: without the long-string fingerprints the fused compare's own length / tail checks decide every pair)
        jobs.push(
            Job::new("s111_lib", trace)
                .limits_s(ALL)
                .env("RUSTYNAIL_STR_FAST", "503")
                .env("RUSTYNAIL_LFP", "0"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let (mut fused, mut nils, mut hoist_with, mut hoist_without) = (0u64, 0u64, 0u64, 0u64);
    for (j, o) in &res {
        let plain = j.opts.is_empty() && j.budget.is_none() && j.env.len() == 1;
        if j.limits.contains("streqx=1") {
            fused += o.stats.streq_fused;
        } else {
            assert_eq!(o.stats.streq_fused, 0, "{}: streqx=0", j.tag());
        }
        if j.limits.contains("prunenil=1") {
            nils += o.stats.prune_nils;
        } else {
            assert_eq!(o.stats.prune_nils, 0, "{}: prunenil=0", j.tag());
        }
        if plain && j.trace == "always" && j.env[0].1 == "503" {
            if j.limits == ALL {
                hoist_with += o.stats.bh_hoisted;
            } else if j.limits == NONE {
                hoist_without += o.stats.bh_hoisted;
            }
        }
    }
    assert!(fused > 0, "streqx=1 fuses long-string compares");
    assert!(
        nils > 0,
        "prunenil=1 restores dead collectable temporaries as nil"
    );
    assert!(
        hoist_with > hoist_without,
        "bhcall=1 hoists the budget of more loops: {hoist_with} vs {hoist_without}"
    );
}

/// Section 111A-L (`farr`): float arrays read without their tag bytes (tests/vm/s111_farr.lua: holes, nils, integers / strings / booleans stored
/// by the loop, by an alias and by helpers, NaNs, growth, the table library, weak values): the process switch on (`RUSTYNAIL_FARR=1`) with `farr` 1 / 0
/// and off, the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2. Asserts float-array loads with the switch and the knob and none
/// without either. 5.5 with the cargo feature `farr` only (`cargo test -p rn-jit --features tr_mutants,t15_oracle,farr`; bit 7 of the table
/// flags is `BITRAS` on 5.4). Mutants `farr_*`.
/// Section 116.4: `tests/vm/s116_farr.lua` (tables made float arrays by their growth, integers / strings stored around that moment, a growth by
/// a helper between a trace's clear of the bit and its next non-float store, a float load in front of an integer store, rounds whose reader
/// records its loads on a float array) in the trace modes, with `+verify`, exit storms, budgets and GC stress 2, the process switch on and off.
/// Asserts float-array loads with the switch on. Mutants `farr_grant_noscan`, `farrdup_across_call`, `farrdup_load_any`.
#[test]
fn s116_farr_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for sw in ["1", "0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s116_farr", trace)
                    .opts(opts)
                    .env("RUSTYNAIL_FARR", sw);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s116_farr", trace)
                .env("RUSTYNAIL_FARR", "1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let mut with = 0u64;
    for (j, o) in &res {
        if j.env.iter().any(|(k, v)| k == "RUSTYNAIL_FARR" && v == "1") {
            with += o.stats.farr_loads;
        } else {
            assert_eq!(o.stats.farr_loads, 0, "{}: no float-array loads", j.tag());
        }
    }
    if rn_core::table::BITFARR != 0 {
        assert!(with > 0, "float-array loads with the switch on");
    }
}

#[test]
fn s111_farr_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (limits, sw) in [("farr=1", "1"), ("farr=0", "1"), ("farr=1", "0")] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s111_farr", trace)
                    .opts(opts)
                    .limits_s(limits)
                    .env("RUSTYNAIL_FARR", sw);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s111_farr", trace)
                .limits_s("farr=1")
                .env("RUSTYNAIL_FARR", "1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let mut with = 0u64;
    for (j, o) in &res {
        let on =
            j.limits == "farr=1" && j.env.iter().any(|(k, v)| k == "RUSTYNAIL_FARR" && v == "1");
        if on {
            with += o.stats.farr_loads;
        } else {
            assert_eq!(o.stats.farr_loads, 0, "{}: no float-array loads", j.tag());
        }
    }
    // (the float-array bit is a build knob: without the cargo feature `farr`, and on 5.4, the runs above are plain differential runs)
    assert!(
        with > 0 || rn_core::table::BITFARR == 0,
        "farr=1 with the process switch records float-array loads"
    );
}

/// Section 102.2 (`gmtid`): `getmetatable(t) == r` recorded with the identity guard first (tests/vm/s102_gmtid.lua: other / no metatables, strings,
/// `__metatable` set and cleared mid-loop, the compared register changing, both operand orders, `~=`); `gmtid` 1 / 0, the trace modes, `+verify`, exit
/// storms, budgets 3 and 17, GC stress 2. Asserts the form is taken with the knob (the verbose counter) and never without. Mutants `gmtid_*`.
#[test]
fn s102_gmtid_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["gmtid=1", "gmtid=0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s102_gmtid", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s102_gmtid", trace)
                .limits_s("gmtid=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().gmtid, 1);
    assert_eq!(TrLimits::parse("gmtid=0").0.gmtid, 0);
    let mut used = 0u64;
    for (j, o) in &res {
        if j.limits == "gmtid=0" {
            assert_eq!(o.stats.gmtid, 0, "{}: gmtid=0", j.tag());
        }
        if j.limits == "gmtid=1" && j.opts.is_empty() && j.budget.is_none() && j.env.is_empty() {
            used += o.stats.gmtid;
        }
    }
    assert!(used > 0, "gmtid=1 takes the identity-first getmetatable");
}

/// Section 108.1 (`numwiden`): dynamic numbers (tests/vm/s108_numwiden.lua: records with integer and float fields at the same loads, integer wrap-around,
/// comparisons at 2^53, `//` / `%` / `for` / `%d` / table keys of mixed values, stores into fields, upvalues, calls, `-0.0`, a field changing subtype);
/// `numwiden` 0 / 1 / 6 / 14, the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2. Asserts widened loads with the knob (the verbose
/// counter), sites marked with bit 1, none at 0. Mutants `numw_*`.
#[test]
fn s108_numwiden_programs() {
    let mut jobs = Vec::new();
    for prog in ["s108_numwiden", "s108_numwiden_rt"] {
        for trace in ["always", "on2", "on"] {
            for limits in ["numwiden=0", "numwiden=1", "numwiden=6", "numwiden=14"] {
                for (opts, budget) in [
                    ("", 0),
                    ("+verify", 0),
                    ("+exitstorm=3 +verify", 0),
                    ("", 3),
                    ("", 17),
                ] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(limits);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
            }
            jobs.push(
                Job::new(prog, trace)
                    .limits_s("numwiden=1")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().numwiden, 0);
    assert_eq!(TrLimits::parse("numwiden=6").0.numwiden, 6);
    let (mut loads, mut sites) = (0u64, 0u64);
    for (j, o) in &res {
        if j.limits == "numwiden=0" {
            assert_eq!(
                o.stats.numw_loads + o.stats.numw_sites,
                0,
                "{}: numwiden=0",
                j.tag()
            );
        }
        if j.opts.is_empty() && j.budget.is_none() && j.env.is_empty() {
            loads += o.stats.numw_loads;
            if j.limits != "numwiden=1" {
                sites += o.stats.numw_sites;
            }
        }
    }
    assert!(loads > 0, "numwiden widens field loads");
    assert!(
        sites > 0,
        "numwiden bit 1 marks sites at integer / float exits"
    );
}

/// Section 104.1 (`abpred`): side recordings that abort `InnerLoop` at the loop a recursive callee enters first, function-entry probes that end
/// `FnShort` identically (tests/vm/s104_abpred.lua); `abpred` 0 / 5 / 13, the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2.
/// Asserts the predictions are made with the knob (the verbose counters) and never without; outputs equal everywhere. Mutants `abpred_*`.
#[test]
fn s104_abpred_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["abpred=0", "abpred=5", "abpred=13"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s104_abpred", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s104_abpred", trace)
                .limits_s("abpred=13")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().abpred, 5);
    assert_eq!(TrLimits::parse("abpred=13").0.abpred, 13);
    let (mut side, mut fnp) = (0u64, 0u64);
    for (j, o) in &res {
        if j.limits == "abpred=0" {
            assert_eq!(
                o.stats.abpred_side + o.stats.abpred_fn,
                0,
                "{}: abpred=0",
                j.tag()
            );
        }
        if j.limits == "abpred=5" {
            assert_eq!(o.stats.abpred_fn, 0, "{}: abpred=5 has no bit 3", j.tag());
        }
        if j.limits != "abpred=0" && j.opts.is_empty() && j.budget.is_none() && j.env.is_empty() {
            side += o.stats.abpred_side;
            if j.limits == "abpred=13" {
                fnp += o.stats.abpred_fn;
            }
        }
    }
    assert!(side > 0, "abpred bit 0 skips a side retry");
    assert!(fnp > 0, "abpred bit 3 counts identical leaf samples twice");
}

/// Section 104.2 (`tickjit`): the jittered sampling period (tests/vm/s104_tickjit.lua: loops interpreted under a count hook, then loops that tier 1
/// enters at a tick); `tickjit` 0 / 4 / 20 in every mode. Outputs equal; with `tickjit=4` the resets draw jittered countdowns, without the knob none.
/// Mutant `tickjit_ignored`.
#[test]
fn s104_tickjit_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["tickjit=0", "tickjit=4", "tickjit=20"] {
            jobs.push(Job::new("s104_tickjit", trace).limits_s(limits));
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().tickjit, 0);
    let mut drawn = 0u64;
    for (j, o) in &res {
        if j.limits == "tickjit=0" {
            assert_eq!(o.stats.tickjit, 0, "{}: no jittered countdowns", j.tag());
        }
        if j.limits == "tickjit=4" {
            drawn += o.stats.tickjit;
        }
    }
    assert!(drawn > 0, "tickjit=4 draws jittered countdowns");
}

/// Section 105.1 / 105.2 (`loopdebt`, `ldpol`, `dynpol` bits 5 / 7; tests/vm/s105_dynloop.lua: loop functions compiled by their own back-edges, loops
/// in coroutine bodies, `dynunroll` sites with a generic `for` or a loop and a table-loaded callee in their body, the nested numeric shape that
/// stays unrolled): every mode, `+verify`, exit storms, budgets 3 / 17, GC stress 2. Outputs equal; the debt compiles prototypes with
/// `loopdebt=50` and never without; the nested-loop rules refuse sites with `dynpol=160` and never with 0. Mutants `loopdebt_ignored`,
/// `dynpol_nested_ignored`.
#[test]
fn s105_dynloop_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "loopdebt=0",
            "loopdebt=50",
            "loopdebt=50,ldpol=1",
            "dynunroll=72,dynmiss=3,dynpol=0",
            "dynunroll=72,dynmiss=3,dynpol=160,loopdebt=50",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s105_dynloop", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s105_dynloop", trace)
                .limits_s("dynunroll=72,dynmiss=3,dynpol=160,loopdebt=50")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().loopdebt, 0);
    assert_eq!(TrLimits::default().dynpol, 0);
    let (mut debt, mut nested) = (0u64, 0u64);
    for (j, o) in &res {
        if j.limits == "loopdebt=0" {
            assert_eq!(o.stats.loopdebt, 0, "{}: no loop debt", j.tag());
        }
        if j.limits.contains("loopdebt=50") {
            debt += o.stats.loopdebt;
        }
        if j.limits.contains("dynpol=0") {
            assert_eq!(
                o.stats.dynpol_nested,
                0,
                "{}: no nested-loop refusal",
                j.tag()
            );
        }
        if j.limits.contains("dynpol=160") {
            nested += o.stats.dynpol_nested;
        }
    }
    assert!(debt > 0, "loopdebt=50 compiles prototypes by their debt");
    assert!(nested > 0, "dynpol=160 refuses nested-loop sites");
}

/// Section 105.4 (`t1cowrap`; tests/vm/s105_cowrap.lua: `coroutine.wrap` functions called from compiled loops with every wanted-result count,
/// errors inside and after the end, a dead coroutine, call sites that also see other native closures, light natives and Lua closures, wrap
/// inside wrap): `t1cowrap` 0 / 1 with `t1ccall` 0 / 1, every mode, `+verify`, exit storms, budgets 3 / 17, GC stress 2. Mutant `t1cowrap_nres_off`.
#[test]
fn s105_cowrap_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["t1cowrap=0", "t1cowrap=1", "t1cowrap=1,t1ccall=1"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s105_cowrap", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s105_cowrap", trace)
                .limits_s("t1cowrap=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().t1cowrap, 0);
}

/// Section 118 (`coent`; tests/vm/co_19_switch.lua: wrap functions and `coroutine.resume` called by hot loops, yields of hot bodies, every
/// wanted-result count, errors after switches, dead / running coroutines, yields across `pcall` and metamethods, tracebacks, collections, hooks
/// set while switching, the C-stack limit): `coent` 0 / 240 / 254 / 496 / 510 (section 120D: bit 8, the trusted yield-row frames), every mode, `+verify`, exit storms, budgets 3 / 17, GC stress 2. Mutants
/// `coyield_t1_nvals_off`, `cowsw_true_skip`, `cowsw_nil_pad_skip`, `cowsw_ncalls_skip`.
#[test]
fn s118_coent_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "coent=0",
            "coent=240",
            "coent=254",
            "coent=496",
            "coent=510",
            "coent=1008",
            // section 156J: the hot switch (`coswitch`) with the trusted yield frames (bit 8) and without
            "coent=510,coswitch=1",
            "coent=1008,coswitch=1",
            "coent=2032,coswitch=1,cobody=1",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("co_19_switch", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        for limits in [
            "coent=240",
            "coent=496",
            "coent=1008",
            "coent=1008,coswitch=1",
        ] {
            jobs.push(
                Job::new("co_19_switch", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    // section 156J: the hot switch (tests/vm/s156j_coswitch.lua)
    for trace in ["always", "on2", "on"] {
        for limits in [
            "coent=2032,coswitch=0",
            "coent=2032,coswitch=1",
            "coent=1008,coswitch=1",
            "coent=2032,coswitch=1,cobody=1",
            "coent=1008,coswitch=0,cobody=1",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
            ] {
                let mut j = Job::new("s156j_coswitch", trace)
                    .opts(opts)
                    .limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s156j_coswitch", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().coent, 0);
    assert_eq!(TrLimits::default().coswitch, 0);
    assert_eq!(TrLimits::default().cobody, 0);
}

/// Section 121D (`t1ic`; tests/vm/s121d_ic.lua: constant-key reads / stores / methods / globals on tables of one size with other key
/// layouts, tables that grow and shrink between visits, removed keys that come back in other nodes, absent keys with `__index` /
/// `__newindex`, integer keys equal to the address of the cached key, the same sites in a coroutine body): `t1ic` 0 / 3 / 4 / 7, the
/// trace modes and tier 1 alone at threshold 1, `+verify`, exit storms, budget 3, GC stress 2. Mutants `t1ic_tag_skip`, `t1ic_key_skip`.
#[test]
fn s121d_ic_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["t1ic=0", "t1ic=3", "t1ic=4", "t1ic=7"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
            ] {
                let mut j = Job::new("s121d_ic", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s121d_ic", trace)
                .limits_s("t1ic=7")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().t1ic, 7);
}

/// Section 121D (`coent` bits 10 / 11; tests/vm/s121d_cosw.lua: generator and ping-pong loops whose traces end before the switch and perform
/// it in their exit stub, result counts, callees that change at the switch site, errors after many switches, dead coroutines, hooks set
/// inside the coroutine, tracebacks, collected suspended coroutines, `coroutine.close`, yields across `pcall`): `coent` 1008 / 2032 / 3056 /
/// 4080, the trace modes, `+verify`, exit storms, budgets 3 / 17, GC stress 1 / 2. Mutants `coswitch_ident_skip`, `coswitch_hook_skip`.
#[test]
fn s121d_cosw_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "coent=1008",
            "coent=2032",
            "coent=3056",
            "coent=4080",
            "coent=2032,coswitch=1",
            "coent=4080,coswitch=1",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s121d_cosw", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            for stress in ["1", "2"] {
                jobs.push(
                    Job::new("s121d_cosw", trace)
                        .limits_s(limits)
                        .env("RUSTYNAIL_GC_STRESS", stress),
                );
            }
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// Section 121D (tests/vm/s121d_concat.lua: string / integer concatenations recorded with a short result, results that become long
/// without a branch, extreme integers, empty operands): the trace modes, `+verify`, exit storms, budget 3, GC stress 1, the fast path
/// off (`RUSTYNAIL_CONCATFAST=0`). Mutant `concat_fast_len`.
#[test]
fn s121d_concat_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 3),
        ] {
            let mut j = Job::new("s121d_concat", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        jobs.push(Job::new("s121d_concat", trace).env("RUSTYNAIL_GC_STRESS", "1"));
        jobs.push(Job::new("s121d_concat", trace).env("RUSTYNAIL_CONCATFAST", "0"));
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// `CONCAT` of constant strings, recorded as the constant result (tests/vm/jit_concat_const.lua): the pinned string across
/// collections, GC stress, and the fold off (`RUSTYNAIL_CONCATFOLD=0`). Mutant `concat_fold_no_pin`.
#[test]
fn concat_const_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        jobs.push(Job::new("jit_concat_const", trace));
        jobs.push(Job::new("jit_concat_const", trace).env("RUSTYNAIL_GC_STRESS", "2"));
        jobs.push(Job::new("jit_concat_const", trace).env("RUSTYNAIL_CONCATFOLD", "0"));
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// Section 123F (`t1exit` bit 3; tests/vm/s123f_cold.lua: integer / float arithmetic and comparisons with mixed operands in both
/// orders and with constants, accumulators that turn float midway, call sites whose callee switches between Lua functions, light C
/// functions, a `coroutine.wrap` function and `__call` tables): `t1exit` 7 (inline) / 15 (out of line), the trace modes, tier 1
/// alone, `+verify`, exit storms, budget 3, GC stress 2. Mutant `t1cold_mixed_type`.
#[test]
fn s123f_cold_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on", "t1"] {
        for limits in ["t1exit=7", "t1exit=15"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
            ] {
                let mut j = Job::new("s123f_cold", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s123f_cold", trace)
                .limits_s("t1exit=15")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
        // (section 132F: tier-1 branches relaxed to `rel8`, `RUSTYNAIL_JIT_ENC` bit 1; detector of `relax_disp_from_start`)
        for opts in ["", "+exitstorm=3 +verify"] {
            jobs.push(
                Job::new("s123f_cold", trace)
                    .opts(opts)
                    .limits_s("t1exit=15")
                    .env("RUSTYNAIL_JIT_ENC", "3"),
            );
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().t1exit, 15);
}

/// Section 120D (S3, `lfp`; tests/vm/s120d_lfp.lua: long strings with content fingerprints compared equal / different in hot loops and
/// in the interpreter, used as table keys after the hash is computed from the recovered seed, the `pairs` order of long keys with the seed
/// pinned): `streqx` on (the fused compare) and the struct default, the trace modes, `+verify`, exit storms, budget 3, fingerprints off. Mutants `lfp_any_differ`, `lfp_seed_raw`, `lfp_inline_eq`.
#[test]
fn s120d_lfp_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 3),
        ] {
            let mut j = Job::new("s120d_lfp", trace)
                .opts(opts)
                .limits_s("streqx=1,bhcall=1");
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        jobs.push(Job::new("s120d_lfp", trace));
        jobs.push(Job::new("s120d_lfp", trace).env("RUSTYNAIL_LFP", "0"));
    }
    let res = compare(
        jobs.into_iter()
            .map(|j| j.seed(0).env("RUSTYNAIL_SEED", "0"))
            .collect(),
    );
    assert!(!res.is_empty());
}

/// Section 120D (S4; tests/vm/s120d_shift.lua: variable shifts of every count sign and size, i64::MIN, many live values around the shift,
/// counts loaded from a table): BMI2 `shlx` / `shrx` on and off (`RUSTYNAIL_JIT_BMI2`), the trace modes, `+verify`, exit storms, budget 3.
/// Mutant `bmi2_shift_dir`.
#[test]
fn s120d_shift_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for bmi2 in ["1", "0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
            ] {
                let mut j = Job::new("s120d_shift", trace)
                    .opts(opts)
                    .env("RUSTYNAIL_JIT_BMI2", bmi2);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// Section 86.1 (TAILF, `retf` bit 10): side traces that pop into a caller and record its `TAILCALL` as a frame replacement: closure pipelines,
/// arity mismatches, several results, upvalues of both sides, a larger callee frame, errors with levels and tracebacks, `istailcall`, hooks installed
/// mid-loop, deep tail recursion, callees that change identity or are not Lua closures, allocation; `retf` 1975 (with `retfmax` 3 and `lazyci=0`,
/// the shapes that need them) / 951 (bit 10 off), the trace modes, `+verify`, exit storms, budgets 3 and 17, GC stress 2. Mutants `tailf_*`.
#[test]
fn s86_tailf_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "t1g=7,retf=1975,retfmax=3,lazyci=0",
            "t1g=7,retf=1975",
            "t1g=3,retf=1975,retfmax=3,lazyci=0",
            "t1g=7,retf=951,retfmax=3,lazyci=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("s86_tailf", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s86_tailf", trace)
                .limits_s("t1g=7,retf=1975,retfmax=3,lazyci=0")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
        // section 86.2 (`retf` bit 11, `lazydec`): eager popping sides of never-recursive lazy-aware families; the recursion programs (lazy frames
        // below their side traces) must keep their sides lazy-aware
        for limits in [
            "t1g=7,retf=4023,retfmax=3",
            "t1g=7,retf=4023,retfmax=3,lazydec=1",
            // section 86.3 / 86.4: backward-edge links (dead tables nil at the link) and sinking in segmented side traces
            "t1g=7,retf=1975,retfmax=3,lazyci=0,innerlink=48",
            "t1g=7,retf=1975,retfmax=3,lazyci=0,sinkseg=1",
            "t1g=7,retf=4023,retfmax=3,lazydec=1,innerlink=48,sinkseg=1",
            // section 86.5 (`retf` bit 12): function-entry families do not pop into untraced caller loops
            "t1g=7,retf=6071,retfmax=3,lazydec=1,sinkseg=1",
            "t1g=7,retf=5047,retfmax=3",
        ] {
            for opts in ["", "+verify", "+exitstorm=3 +verify"] {
                jobs.push(Job::new("s86_tailf", trace).opts(opts).limits_s(limits));
            }
        }
        for name in ["deep_recursion", "s77_rself"] {
            for limits in [
                "retf=2231",
                "retf=2231,retfmax=3",
                "retf=4023,retfmax=3,lazydec=1",
            ] {
                jobs.push(Job::new(name, trace).opts("+verify").limits_s(limits));
            }
        }
        for name in ["s82_pfam", "s77_tflat", "s77_polyhead"] {
            for limits in [
                "t1g=7,retf=4023,retfmax=3,lazydec=1,innerlink=48,sinkseg=1",
                "t1g=7,retf=1975,retfmax=3,lazyci=0,innerlink=48,sinkseg=1",
            ] {
                for opts in ["", "+verify", "+exitstorm=3 +verify"] {
                    jobs.push(Job::new(name, trace).opts(opts).limits_s(limits));
                }
            }
        }
    }
    compare(jobs);
}

/// Section 77.15 (`retf` bit 9): `RETF` pops into loop-free (maybe lazy-aware) callers that never recursed; the recursion programs (whose callers
/// are lazy-aware and recursive, and must stay refused) with the bit on, in the trace modes. Mutant `retf_demote_recursive`.
#[test]
fn s77_retf_demote_programs() {
    let mut jobs = Vec::new();
    for name in ["deep_recursion", "s77_rself", "s77_tflat"] {
        for trace in ["always", "on2", "on"] {
            for limits in ["retf=695", "retf=695,lazyci=2", "t1g=7,retf=695,retfmax=4"] {
                jobs.push(Job::new(name, trace).limits_s(limits));
            }
        }
    }
    compare(jobs);
}

/// Section 77.7 (`retf` bits 4-7): function-entry side traces that pop their root frame into a frame of the same closure (a recursion returning into
/// the caller's loop) and go on in the caller: trees of varying shape, early returns, an error below the pop under `pcall`, a method recursion called
/// from another function's loop; `retf` 179 (the default) / 51 / 19 / 3 / 7, the trace modes with `+verify`, exit storms, budget 17 and GC stress 2.
/// No mutant: the bits only choose where the existing `RETF` (N2c, its own mutants and detectors) is used.
#[test]
fn s77_rself_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["retf=179", "retf=51", "retf=19", "retf=3", "retf=7"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s77_rself", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s77_rself", trace)
                .limits_s("retf=179")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    compare(jobs);
}

/// Section 77.6 (`sloadhome`): `SLOAD`s that live in their own stack slot (no spill store, reloads and exit restores read the stack): moves and swaps
/// restored from them at exits, sunk tables built from them, link writebacks, loop-carried slots, XMM homes, a towers-shaped recursion with
/// register-carrying links; `sloadhome` 3 / 1 / 0, the trace modes with `+verify`, `+wb` (TR3b `SSTORE`s), `+randra`, exit storms, budget 17 and
/// GC stress 2. Mutants `sloadhome_snap_named`, `sloadhome_slot_reused` and `sloadhome_carry_src` (a parent spill slot of a carry entry collides with a home here only).
#[test]
fn s77_home_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["sloadhome=3", "sloadhome=1", "sloadhome=0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+wb", 0),
                ("+wb +verify", 0),
                ("+randra=3 +verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=1", 0),
                ("-fwd -cse -sink", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s77_home", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s77_home", trace)
                .limits_s("sloadhome=3")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
        // (random allocations: the loop-invariant home of case (5) shares the free-slot list with other spills only under some of them)
        for seed in 1..=8 {
            for storm in [3, 7] {
                jobs.push(
                    Job::new("s77_home", trace)
                        .opts(&format!("+exitstorm={storm} +verify +randra={seed}"))
                        .limits_s("sloadhome=3"),
                );
            }
        }
    }
    // (section 100.1: the reuse of case (5) shows only with some `pairs` orders, i.e. string-hash seeds: with the seed inherited the mutant
    // `sloadhome_slot_reused` was caught in about one run of four. These seeds catch it on every run.)
    for (trace, seed) in [
        ("always", 3),
        ("on2", 3),
        ("on2", 4),
        ("on2", 5),
        ("on2", 8),
    ] {
        jobs.push(
            Job::new("s77_home", trace)
                .opts("+exitstorm=7 +verify +randra=5")
                .limits_s("sloadhome=3")
                .seed(seed),
        );
    }
    compare(jobs);
}

/// Section 79.11 (`selfst`): array stores of the value the element holds are dropped: swaps with equal indices, stores between that may alias
/// (another table / index that is the same at run time), changed values, collectables, nil elements under `__newindex`, collections and weak
/// values; `selfst` 1 / 0, with `-loop` and `-sink`, the trace modes with `+verify`, exit storms, budget 17 and GC stress 2, plus permute
/// (`s79_push`). Mutant `selfst_any_value`.
#[test]
fn s79_selfst_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["selfst=1", "selfst=0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("-loop +verify", 0),
                ("-sink", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s79_selfst", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s79_selfst", trace)
                .limits_s("selfst=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
        jobs.push(
            Job::new("s79_push", trace)
                .opts("+verify")
                .limits_s("selfst=1"),
        );
    }
    compare(jobs);
}

/// Section 151A.1 (`fwdnil`): a nil stored to a table location is forwarded to the later load of it (the towers path, typed loads that
/// must exit, `__index` / `__newindex` appearing later, aliases); `fwdnil` 1 / 0, with `-loop`, the trace modes with `+verify`, exit storms,
/// budget 17 and GC stress 2. Mutant `fwdnil_any_type`.
#[test]
fn s151_fwdnil_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["fwdnil=1", "fwdnil=0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("-loop +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s151_fwdnil", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s151_fwdnil", trace)
                .limits_s("fwdnil=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    compare(jobs);
}

/// Section 151A.2 (`dse`): a store overwritten by a later store to the same address with nothing between that can observe it is dropped
/// (stores with an exit between, aliasing loads, calls / allocations between, the towers path); `dse` 1 / 0, with `-loop`, the trace modes
/// with `+verify`, exit storms, budget 17 and GC stress 2. Mutants `dse_guard_ignored`, `dse_load_alias_ignored`, `dse_may_as_must`,
/// `dse_guarded_store_kills`.
#[test]
fn s151_dse_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["dse=1,fwdnil=1", "dse=0", "dse=1,fwdnil=0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("-loop +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s151_dse", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s151_dse", trace)
                .limits_s("dse=1,fwdnil=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    compare(jobs);
}

/// Section 83 (subtree recording): `recinl` chains whose frames return and call again with their loops unrolled (`chainloop`), loop traces of
/// lazy-aware families entered by native returns (`lzinner`), pre-roll exits linked directly (`predl`): permute at varying sizes, errors and
/// tracebacks from the leaves, `getinfo` at the leaves, yields, a count hook installed from inside, stack overflow, collections and finalizers,
/// varying trip counts; the defaults, each knob off, `recinl` 2 / 4 / 5, `sidesub` 0 / 1 (section 83.3), in the trace modes with `+verify`, exit storms, budgets 3 / 17 and GC
/// stress 2; plus the recursion programs of sections 75 / 79 with the defaults. Mutant `lzinner_root_store`.
#[test]
fn s83_subtree_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "recinl=3",
            "lzinner=0,predl=0,chainloop=0",
            "lzinner=1,predl=0",
            "chainloop=0",
            "recinl=2",
            "recinl=4,chainloop=4",
            "sidesub=0",
            "recinl=4,sidesub=1",
            "recinl=5,sidesub=1,dynunroll=16",
            // (section 117: with forwarding while recording the program forms no `lzinner` trace whose inner entry the region-root store
            // breaks; the copy's path still does: `lzinner_root_store`)
            "recinl=3,nofwd=0",
            "lzinner=1,predl=0,nofwd=0",
            // the inner entry of an `lzinner` trace is reached inside a running region (`lazy_root` behind the running frame) and an exit
            // behind it must complete the frames below: visible when lazy pushes clear `kcache` / `callstatus` (`lzinner_root_store`)
            "sidesub=0,lazypoison=1",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
                ("", 3),
            ] {
                let mut j = Job::new("s83_subtree", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s83_subtree", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
        for p in ["s75_recinl", "s75_oframe", "s79_push", "s79_mfside"] {
            jobs.push(Job::new(p, trace).opts("+verify").limits_s("recinl=3"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3").limits_s("recinl=3"));
            jobs.push(
                Job::new(p, trace)
                    .opts("+verify")
                    .limits_s("recinl=4,sidesub=1"),
            );
        }
    }
    compare(jobs);
}

/// Section 89.1 (`lzretf`): side traces of lazy-aware recursion families pop their root frame into the caller (a frame of the same closure in the
/// lazy region) and go on recording in it; the region root exits at the `LROOT` test (its exit is `noretf`): towers / fib / multiple results,
/// errors and tracebacks raised in the caller after the pop, `getinfo` there, yields at the leaves and in the continuation, a count hook installed
/// from inside, stack overflow, collections and finalizers at the leaves, the callee and the method replaced mid-run, closures of one prototype
/// calling each other, `pcall` between levels; `lzretf` 29 / 0 / 1 / 5 (with `lzretfmax` 32) / 7 (with `retfmax` 2), in the trace modes with `+verify`, exit storms, budgets 3 / 17 and
/// GC stress 2; plus the recursion programs of sections 75 / 77 / 79 / 83 with `lzretf` 5 / 29. Mutants `lzretf_root_pops`,
/// `lzretf_alt_refund_off`.
#[test]
fn s89_lzretf_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "lzretf=61",
            "lzretf=29",
            "lzretf=0",
            "lzretf=1",
            "lzretf=5,lzretfmax=32",
            "lzretf=7,retfmax=2",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
                ("", 3),
            ] {
                let mut j = Job::new("s89_lzretf", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s89_lzretf", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
        // (the instruction-count identity, TR5: the refunds of the lazy RETF's native returns at other sites; `s89_lzretf` itself installs hooks
        // and yields, which the identity does not cover)
        #[cfg(feature = "t15_oracle")]
        for p in ["s75_oframe", "s79_push", "s83_subtree"] {
            for lim in ["lzretf=29", "lzretf=5", "lzretf=0", "lzretf=1"] {
                for b in [None, Some(3), Some(17)] {
                    let mut j = Job::new(p, trace).limits_s(lim);
                    j.budget = b;
                    j.ident = true;
                    jobs.push(j);
                }
            }
        }
        for p in [
            "s75_recinl",
            "s75_oframe",
            "s77_rself",
            "s79_push",
            "s79_mfside",
            "s83_subtree",
        ] {
            jobs.push(Job::new(p, trace).opts("+verify").limits_s("lzretf=5"));
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3")
                    .limits_s("lzretf=29"),
            );
        }
    }
    compare(jobs);
}

/// Section 98.1: the out-of-line native return of a lazy `RETF` at another site (`lzretf` bit 2) refunds exactly the steps after the `RETURN`
/// (`TraceIr::seg_refund`). `bc_sbump` at budget 200 pops into the other site of `add` where the first snapshot behind the pop lies several
/// steps after it: that snapshot's refund over-counted 60887 instructions (`always`) / 13409 (`on2`) in `instruction_count_identity`.
/// Mutants `lzretf_alt_snap_refund`, `lzretf_alt_refund_off`. Also `s98_err_refund` (section 98.4, tier 1 alone and with traces): errors
/// raised by tier 1's table helpers mid-block; mutant `t1_err_refund_skip`.
#[cfg(feature = "t15_oracle")]
#[test]
fn s98_lzretf_alt_refund_identity() {
    let mut jobs = Vec::new();
    for (t, o) in [
        ("always", ""),
        ("on2", ""),
        ("always", "-fold -cse +exitstorm=7"),
    ] {
        for lim in ["", "lzretf=29", "lzretf=5", "nest=2,stitchmin=4"] {
            for b in [None, Some(17), Some(200)] {
                let mut j = Job::new("bc_sbump", t).opts(o).limits_s(lim);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
        // section 98.4: errors raised by tier 1's table helpers mid-block refund the pre-paid rest of the block (mutant `t1_err_refund_skip`)
        for b in [None, Some(3), Some(17), Some(200)] {
            for tr in [t, "t1"] {
                let mut j = Job::new("s98_err_refund", tr).opts(o);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let n = jobs.len();
    let res = run_all(jobs);
    let mut bad = Vec::new();
    for (j, o) in &res {
        if let Err(e) = ident_check(o) {
            bad.push(format!("{}: {e}", j.tag()));
        }
    }
    assert!(
        bad.is_empty(),
        "{} of {n} identity failures:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Section 93.1 (`peep`): fused field compares, the `TBAR` test form and its out-of-line slow path, `HMISS` without the key-tag compare:
/// `tests/vm/s93_peep.lua` (barriers of fresh objects into old tables under both collector modes, node vectors and array parts that change size
/// under a reading loop, method keys and keys of other types added to receivers) with every bit alone, all and none, the trace modes with
/// `+verify`, exit storms, budgets 17 / 3 and GC stress 2; plus the method-recursion programs with all bits. Mutant `peep_tbar_white_skip`.
#[test]
fn s93_peep_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "peep=31", "peep=0", "peep=1", "peep=2", "peep=6", "peep=8", "peep=16",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
                ("", 3),
            ] {
                let mut j = Job::new("s93_peep", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s93_peep", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
        for p in ["s79_mfside", "s89_lzretf", "s83_subtree", "s75_mfkeys"] {
            jobs.push(Job::new(p, trace).opts("+verify").limits_s("peep=31"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3").limits_s("peep=31"));
        }
    }
    compare(jobs);
}

/// Section 93.2 (`smallkeys`): the absent-key proof of small receivers by the keys of every node: `tests/vm/s93_smallkeys.lua` (a deleted
/// field's node reused by the method key, receivers that grow, one-node receivers, keys of other types, fields set to nil and back, many
/// receivers of one class) and the method-recursion programs, `smallkeys` 2 / 3 / 1 / 0, the trace modes with `+verify`, exit storms, budgets
/// 17 / 3 and GC stress 2. Mutant `smallkeys_last_skip`.
#[test]
fn s93_smallkeys_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "smallkeys=6",
            "smallkeys=2",
            "smallkeys=7",
            "smallkeys=3",
            "smallkeys=1",
            "smallkeys=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
                ("", 3),
            ] {
                let mut j = Job::new("s93_smallkeys", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s93_smallkeys", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
        for p in ["s79_mfside", "s89_lzretf", "s93_peep", "s75_mfkeys"] {
            jobs.push(Job::new(p, trace).opts("+verify").limits_s("smallkeys=3"));
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3")
                    .limits_s("smallkeys=2"),
            );
        }
    }
    compare(jobs);
}

/// Sections 93.1 / 97.1: the stale-slot crash found by the 93.1 gate. Root cause (97.1): under `+verify` the segment oracle of a side trace with
/// `RETF` segments stored the frame's `CallInfo` address into a spill slot past the side trace's own allocation at the top of its `dlink` entry,
/// before that entry's stores of the parent's exit map, which read the parent's spill slots: when the parent kept a table there, the stack slot got
/// the `CallInfo` address with a table tag; a later side recording inside inlined frames modelled that slot (misaligned pointer in a debug build).
/// `+verify` only (release code has no oracle). The two configurations that met it; mutant `dlink_oracle_first`.
#[test]
fn s93_latent_stale_slot() {
    let jobs = vec![
        Job::new("s83_subtree", "always")
            .opts("+verify -fwd +randra=9")
            .limits_s("peep=0"),
        Job::new("s83_subtree", "always").opts("+verify -fwd +randra=6"),
        // (later allocations no longer meet it in the two above: this one does, the address printed as an integer; hash seed pinned)
        Job::new("s83_subtree", "on2")
            .opts("+verify +randra=14 +exitstorm=3")
            .limits_s("peep=0")
            .seed(0),
    ];
    compare(jobs);
}

/// Sections 79.5 / 79.6 (`siteord`, `retremat`): the site chains of native returns and pushes in self-call-first order, and the fused `RETURN0`
/// guards rematerialising pointer constants and unmodified `SLOAD`s on their failure path: the recursion programs of section 75 / 77 / 79 with
/// both knobs on / off (and `retpad=0`, section 79.12), the trace modes with `+verify`, exit storms (the failure paths) and budget 17.
#[test]
fn s79_ret_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for prog in [
            "s75_oframe",
            "s75_recinl",
            "s77_rself",
            "s79_push",
            "s79_mfside",
        ] {
            for limits in [
                "siteord=1,retremat=1",
                "siteord=0,retremat=0",
                "siteord=1,retremat=1,recinl=3,sidepush=1",
                "retpad=0",
            ] {
                for (opts, budget) in [("+verify", 0), ("+exitstorm=3 +verify", 0), ("", 17)] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(limits);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
            }
        }
    }
    compare(jobs);
}

/// Sections 79.3 / 79.4 (`rootproto`, `mfside`): calls of the root frame's own closure without a prototype guard, and E5's fold in frames that
/// `mfdeep` does not cover under a receiver guard: permute (side traces inside chain frames), an inlined frame on another receiver whose class
/// wraps the method, the method replaced between runs and from inside the recursion, a callee from a field that changes, the receiver's class
/// swapped; both knobs on / off, with `recinl=3,sidepush=1` and `sidepush=0`, the trace modes with `+verify`, exit storms, budget 17 and GC
/// stress 2, plus `s75_mfkeys` / `s75_recinl` with the knobs; section 79.10 (`mfconst`, case (6): the extra method rebound between runs, collected).
/// Mutants `rootproto_any_ref`, `mfconst_check_skip`.
#[test]
fn s79_mfside_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "rootproto=1,mfside=1",
            "rootproto=0,mfside=0",
            "rootproto=1,mfside=1,recinl=3,sidepush=1",
            "rootproto=1,mfside=1,sidepush=0",
            "rootproto=1,mfside=1,unroll=3,dynunroll=16",
            "mfconst=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s79_mfside", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s79_mfside", trace)
                .limits_s("rootproto=1,mfside=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
        for l in [
            "rootproto=1,mfside=1",
            "rootproto=1,mfside=1,recinl=3,sidepush=1",
        ] {
            jobs.push(Job::new("s75_mfkeys", trace).opts("+verify").limits_s(l));
            jobs.push(Job::new("s75_recinl", trace).opts("+verify").limits_s(l));
        }
    }
    compare(jobs);
}

/// Sections 79.1 / 79.2 (`chainlive`, `pushtag`): the writeback of a native push without the pushed frame's dead numeric temporaries and with
/// the tag stores its `SLOAD`s prove left out: permute, arguments of every type computed in the trace, a local that changes type before the
/// push, fewer arguments than parameters, collectables beside the pruned slots with full collections, a vararg recursion; both knobs on / off,
/// with `recinl=3,sidepush=1` and `regcarry=0`, the trace modes with `+verify`, exit storms, budget 17 and GC stress 2. Mutant
/// `chainlive_args`.
#[test]
fn s79_push_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "chainlive=1,pushtag=1",
            "chainlive=0,pushtag=0",
            "chainlive=1,pushtag=1,recinl=3,sidepush=1",
            "chainlive=1,pushtag=1,regcarry=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s79_push", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s79_push", trace)
                .limits_s("chainlive=1,pushtag=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
        for l in [
            "chainlive=1,pushtag=1",
            "chainlive=1,pushtag=1,recinl=3,sidepush=1",
        ] {
            jobs.push(Job::new("s75_recinl", trace).opts("+verify").limits_s(l));
            jobs.push(Job::new("s75_oframe", trace).opts("+verify").limits_s(l));
        }
    }
    compare(jobs);
}

/// Section 77.2 (`flink`): frameful side traces linking back to the loop root through its guard-free second entry, with the root's slots
/// changing type behind the links and a callee that needs more stack than the root; `flink` 1 / 0 (and with `guarddiet=0`, `regcarry=0`),
/// the trace modes with `+verify`, exit storms, budget 17 and GC stress 2. Mutant `flink_no_proof`.
#[test]
fn s77_flink_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "flink=1",
            "flink=0",
            "flink=1,guarddiet=0",
            "flink=1,regcarry=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s77_flink", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("s77_flink", trace)
                .limits_s("flink=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    compare(jobs);
}

/// Section 77.3 (`uvk`): read-only upvalues read as constants by traces that hold the closure by identity, with every way the value seen through
/// a closure can change made mid-run (another closure of the prototype, `debug.setupvalue`, `debug.setlocal`, `debug.upvaluejoin`, collected
/// closures whose addresses are reused, variables assigned in a nested function, captured loop variables); `uvk` 1 / 0, the trace modes with
/// `+verify`, exit storms, budget 17 and GC stress 1 / 2. Mutants `uvk_flush_skip`, `uvk_ident_skip`, `uvk_any_upvalue`, `uvk_dep_skip`.
#[test]
fn s77_uvk_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in ["uvk=11", "uvk=1", "uvk=0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s77_uvk", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        for gc in ["1", "2"] {
            jobs.push(
                Job::new("s77_uvk", trace)
                    .limits_s("uvk=1")
                    .env("RUSTYNAIL_GC_STRESS", gc),
            );
        }
    }
    compare(jobs);
}

/// Section 75.12 (`mfkeys`): the other method keys of an E5 method family are verified by the region check and kept by the family rule, with every
/// mutation that can change their lookup made mid-run (method replaced in the class, a key assigned into the `__index` table from inside the
/// recursion, `setmetatable` swapping the class inside the recursion, `__index` replaced by a function, a shadowing instance field, a chain level
/// added), `mfkeys` 1 / 0, with `recinl` / `sidepush`, in the trace modes with `+verify`, exit storms, budget 17 and GC stress 2. Mutants
/// `mfkeys_check_skip`.
#[test]
fn s75_mfkeys_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "mfkeys=1",
            "mfkeys=0",
            "mfkeys=1,recinl=3,sidepush=1",
            "mfkeys=1,sidepush=0",
            "mfdeep=1",
            "mfdeep=1,recinl=3",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
            ] {
                let mut j = Job::new("s75_mfkeys", trace).opts(opts).limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("s75_mfkeys", trace)
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
        jobs.push(
            Job::new("s75_recinl", trace)
                .opts("+verify")
                .limits_s("mfkeys=1"),
        );
        for l in [
            "mfdeep=1",
            "mfdeep=1,recinl=3,sidepush=1",
            "mfshare=1",
            "mfshare=1,recinl=3",
        ] {
            jobs.push(Job::new("s75_recinl", trace).opts("+verify").limits_s(l));
        }
    }
    compare(jobs);
}

/// Section 59: B1 (`pureb`: `string.byte` ranges with one `j <= #s` guard and DCE-able loads) and B2 (`opencall`: open-result `CALL`s define
/// the registers from `A` up in the `snapprune` liveness), with the knobs on (shipped) and off, in the trace modes with lockstep, exit storms,
/// budgets, GC stress and the stack-move stress. Mutants `pureb_len_guard_skip`, `opencall_defs_low`.
#[test]
fn s59_byte_opencall_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for limits in [
            "opencall=1",
            "pureb=0,opencall=0",
            "lockstep=1,opencall=1",
            "pureb=0,opencall=1",
            // (section 110.3: the checked inline load with its helper; the shipped default is the unchecked load, mutant `purebx_off_by_one`)
            "purebx=0,opencall=1",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
                ("-loop", 0),
                ("+emurun +verify", 0),
            ] {
                let mut j = Job::new("s59_byte_opencall", trace)
                    .opts(opts)
                    .limits_s(limits);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        for gc in ["1", "2"] {
            jobs.push(
                Job::new("s59_byte_opencall", trace)
                    .limits_s("opencall=1")
                    .env("RUSTYNAIL_GC_STRESS", gc),
            );
        }
        jobs.push(
            Job::new("s59_byte_opencall", trace)
                .limits_s("opencall=1")
                .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
        );
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits.contains("opencall=1")
        {
            assert!(
                o.stats.installed >= 3 && o.stats.entered >= 1,
                "s59: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// F2: library calls recorded as trace constructs (string comparisons, getmetatable, rawget / rawset, assert, string.byte, integer math.random)
/// in the trace modes with lockstep, exit storms, budgets, GC stress and the stack-move stress (K3b: the `f2*` knobs are hard-wired on; the jobs run the shipped configuration).
/// Mutants `strcmp_lt_as_le`, `strcmp_guard_skip`, `getmt_null_skip`, `getmt_protected_skip`, `assert_extra_dropped`, `rawset_tbar_skip`,
/// `rawset_result_nil`; L1 (`l1_byte_ext`: long strings with external bytes and library-buffer strings): `bytext_inline_read`.
#[test]
fn f2_programs() {
    const ON: &str = "";
    let mut jobs = Vec::new();
    for (prog, trace) in ["f2_lib", "f2_byte", "l1_byte_ext"]
        .into_iter()
        .flat_map(|p| ["always", "on2", "on"].map(move |t| (p, t)))
    {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
            ("+emurun +verify", 0),
            ("-fwd -cse -loop -sink", 0),
            ("+membudget +verify", 0),
        ] {
            let mut j = Job::new(prog, trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = ON.into();
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            let mut j = Job::new(prog, trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = ON.into();
            jobs.push(j);
        }
        let mut j = Job::new(prog, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = ON.into();
        jobs.push(j);
    }
    // the checks of two inline forms that the shipped configuration does not reach: `string.byte`'s upper bound is proven by the recorder's
    // `i <= #s` guard under `pureb` (`byte_inline_len_skip` needs `pureb=0`), and `<` / `<=` of two short strings have a register entry of
    // their own under `regcall` bit 1 (`strcmpfast_le_as_lt` is in the shared core: `regcall=1`)
    for trace in ["always", "on2"] {
        for opts in ["", "+verify"] {
            jobs.push(Job::new("f2_byte", trace).opts(opts).limits_s("pureb=0"));
            jobs.push(Job::new("f2_lib", trace).opts(opts).limits_s("regcall=1"));
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.limits == ON {
            assert!(
                o.stats.installed >= 1 && o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
    // the recorders replace aborts: the programs have (almost) no `CFunc` / `Nyi` aborts (K3b: the knob-off control is gone; the figure is printed)
    let mut on = 0u64;
    for (j, o) in &res {
        if j.trace == "always" && j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() {
            on += o
                .stats
                .aborts
                .iter()
                .filter(|(k, _)| k.starts_with("CFunc") || k.starts_with("Nyi"))
                .map(|(_, v)| *v)
                .sum::<u64>();
        }
    }
    eprintln!("f2_programs: CFunc / Nyi aborts {on}");
    assert!(
        on <= 100,
        "the f2 recorders must remove CFunc / Nyi aborts: {on}"
    );
}

/// Section 167Z (`libnopush`, and `prunenil` in the lazy loop snapshots): `z167_libpush` with the knobs on and off in the trace modes with lockstep, exit storms, budgets,
/// GC stress and the stack-move stress. Mutants `libnopush_lose_res`, `prunenil_lazy_live`.
#[test]
fn z167_libpush_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for lim in [
            "libnopush=1,prunenil=1",
            "libnopush=1,prunenil=0",
            "libnopush=0,prunenil=1",
            "libnopush=0,prunenil=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 17),
                ("+emurun +verify", 0),
                ("-fwd -cse -loop -sink", 0),
            ] {
                let mut j = Job::new("z167_libpush", trace).opts(opts).limits_s(lim);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                jobs.push(
                    Job::new("z167_libpush", trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_GC_STRESS", gc),
                );
            }
            jobs.push(
                Job::new("z167_libpush", trace)
                    .limits_s(lim)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
            );
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.limits.contains("prunenil=0") {
            assert_eq!(o.stats.prune_nils, 0, "{}: prunenil=0", j.tag());
        }
        // (the dead strings of the loop state are renamed to nil in the lazy snapshots of the loop body: mutant `prunenil_lazy_skip`)
        if j.trace == "always"
            && j.opts.is_empty()
            && j.budget.is_none()
            && j.env.is_empty()
            && j.limits == "libnopush=1,prunenil=1"
        {
            // (23 nils; 6 of them are made in the lazy loop snapshots, so 17 without that site, which the old floor of 8 let through)
            assert!(
                o.stats.prune_nils >= 21,
                "z167: dead collectable temporaries of the loop state are restored as nil: {}",
                o.stats.prune_nils
            );
        }
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.installed >= 2 && o.stats.entered >= 1,
                "z167: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// Section 171AF (`modk`): `z171_modk` (`%` / `//` by a loop-invariant local specialised under a guard, the float `% 2^k` without `fmod`) with the knob at 3, 2, 1 and 0
/// in the trace modes with lockstep, exit storms, budgets, GC stress and the stack-move stress. Mutants `modk_*`.
#[test]
fn z171_modk_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for lim in ["modk=3", "modk=2", "modk=1", "modk=0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 17),
                ("+emurun +verify", 0),
                ("-fwd -cse -loop -sink", 0),
            ] {
                let mut j = Job::new("z171_modk", trace).opts(opts).limits_s(lim);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                jobs.push(
                    Job::new("z171_modk", trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_GC_STRESS", gc),
                );
            }
            jobs.push(
                Job::new("z171_modk", trace)
                    .limits_s(lim)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
            );
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.installed >= 2 && o.stats.entered >= 1,
                "z171: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// Section 173AH (`modk`): `z173_modk_variant` (a divisor that is the loop index or written by the loop, one invariant for 300 iterations, a power of two on some
/// iterations only) against the interpreter in the trace modes with the knob at 3 and 0, and the side exits of the default knob bounded by those of `modk=0`
/// (the specialisation guard of a loop-variant divisor failed at every iteration: exits proportional to the iterations). Mutant `modk_variant_ok`.
#[test]
fn z173_modk_variant_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for lim in ["modk=3", "modk=0"] {
            for opts in [
                "",
                "+verify",
                "+exitstorm=3 +verify",
                "-fwd -cse -loop -sink",
            ] {
                jobs.push(
                    Job::new("z173_modk_variant", trace)
                        .opts(opts)
                        .limits_s(lim),
                );
            }
            jobs.push(
                Job::new("z173_modk_variant", trace)
                    .limits_s(lim)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    let res = compare(jobs);
    let stats = |lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.trace == "always" && j.opts.is_empty() && j.env.is_empty() && j.limits == lim
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    let (on, off) = (stats("modk=3"), stats("modk=0"));
    // a divisor the recorded path writes is refused at once, before any guard of it can become hot
    assert!(
        on.aborts.contains_key("ModkVariant") && !off.aborts.contains_key("ModkVariant"),
        "z173: no `ModkVariant` abort: {} vs {}",
        on.line(),
        off.line()
    );
    assert!(
        on.exits <= off.exits + off.exits / 4 + 50,
        "z173: a varying divisor kept its specialisation: {} exits with modk=3, {} with modk=0",
        on.exits,
        off.exits
    );
}

/// Section 179AN (`entrytrim`): `z179_entrytrim` (hoisted counted loops entered with trip counts around the chunk size, early exits, nested loops, a count
/// hook) against the interpreter in the trace modes with the knob at 3, 1, 2 and 0, with budgets 3 and 17, exit storms and GC stress 2. Mutant
/// `entrytrim_direct_with_bias` (the direct loop exit also at the end of a chunk with a nonzero bias).
#[test]
fn z179_entrytrim_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for lim in ["entrytrim=3", "entrytrim=1", "entrytrim=2", "entrytrim=0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("z179_entrytrim", trace)
                    .opts(opts)
                    .limits_s(&format!("{lim},budhoist=1,pollk=64,bhmin=0"));
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        jobs.push(
            Job::new("z179_entrytrim", trace)
                .limits_s("entrytrim=3,budhoist=1,pollk=64,bhmin=0")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    assert!(!compare(jobs).is_empty());
}

/// Section 184AS (`snaplive`): `z184_snaplive` (exits inside inlined frames with dead temporaries left out of the snapshots: pending operands, collectables in
/// returned frames, late type changes, error messages with variable names, a count hook reading named locals, coroutines, a vararg callee, a
/// to-be-closed variable) against the interpreter in the trace modes with the knob at 7, 3, 5, 1 and 0, with `+verify`, exit storms, budgets and GC stress 1 / 2.
/// Asserts the census of `ir::LIVE_DROPS` per knob bit. Mutants `snaplive_never`, `snaplive_step_oframe_off`, `snaplive_all_dead` (every plain entry of an
/// inlined frame is dropped), `snaplive_nil_all` (every collectable one is restored as nil).
#[test]
fn z184_snaplive_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for lim in [
            "snaplive=7",
            "snaplive=3",
            "snaplive=5",
            "snaplive=1",
            "snaplive=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("-fwd -cse -loop -sink", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new("z184_snaplive", trace).opts(opts).limits_s(lim);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
        for stress in ["1", "2"] {
            jobs.push(
                Job::new("z184_snaplive", trace)
                    .limits_s("snaplive=7")
                    .env("RUSTYNAIL_GC_STRESS", stress),
            );
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let mut tot = [0u64; 5];
    for (j, o) in &res {
        let m: u32 = j
            .limits
            .strip_prefix("snaplive=")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let d = o.stats.live_drops;
        if m & 2 == 0 {
            assert_eq!(
                (d[0], d[2]),
                (0, 0),
                "{}: no root liveness without bit 1",
                j.tag()
            );
        }
        if m & 4 == 0 {
            assert_eq!(
                (d[1], d[3]),
                (0, 0),
                "{}: no frame liveness without bit 2",
                j.tag()
            );
        }
        if m & 1 == 0 {
            assert_eq!(d[4], 0, "{}: no step cut without bit 0", j.tag());
        }
        if m == 7 && j.opts.is_empty() && j.budget.is_none() && j.env.is_empty() {
            for k in 0..5 {
                tot[k] += d[k];
            }
        }
    }
    assert!(
        tot[1] > 0,
        "snaplive=7 leaves dead numbers of inlined frames out: {tot:?}"
    );
    assert!(
        tot[3] > 0,
        "snaplive=7 restores dead collectables of inlined frames as nil: {tot:?}"
    );
    assert!(
        tot[0] > 0,
        "snaplive=7 leaves dead numbers of the root frame out: {tot:?}"
    );
    assert!(tot[4] > 0, "snaplive=7 cuts the step snapshots: {tot:?}");
}

/// Section 174AI (`regcall` bit 1): `z174_strord` (string `<` / `<=` / `>` / `>=` of short strings, a long one among them) against the interpreter in the trace
/// modes with the knob at 3 (dedicated entries) and 1 (generic register entry). Mutant `strord_le_as_lt`.
#[test]
fn z174_strord_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for lim in ["regcall=3", "regcall=1", "regcall=0"] {
            for opts in [
                "",
                "+verify",
                "+exitstorm=3 +verify",
                "-fwd -cse -loop -sink",
            ] {
                jobs.push(Job::new("z174_strord", trace).opts(opts).limits_s(lim));
            }
            jobs.push(
                Job::new("z174_strord", trace)
                    .limits_s(lim)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    compare(jobs);
}

/// Section 187AV (`dj`): the proven link of a side trace as a patched direct jump to the root's second entry (`z187_dj`, the programs of the guard-diet and
/// stack-tag tests) against the interpreter with the knob on and off, in the trace modes with `+verify`, exit storms, budgets, GC stress and the stack-move
/// stress. Detector of the mutants `dj_sig_ignored`, `dj_room_ignored`, `dj_unpatch_skip`.
#[test]
fn z187_dj_programs() {
    let mut jobs = Vec::new();
    for p in ["z187_dj", "g1_nested_types", "g1_mid_store", "g1_room_deep"] {
        for trace in ["always", "on2"] {
            for lim in ["dj=1", "dj=0"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).limits_s(lim).opts("+verify"));
                jobs.push(
                    Job::new(p, trace)
                        .limits_s(lim)
                        .opts("+exitstorm=3 +verify"),
                );
                jobs.push(Job::new(p, trace).limits_s(lim).budget(17));
            }
            jobs.push(
                Job::new(p, trace)
                    .limits_s("dj=1")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("dj=1")
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
            );
        }
    }
    compare(jobs);
}

/// Section 201BJ (`nfroot`): `z201_nfroot` (native self-calls whose pushing trace proves the tags of the new frame, a float where the other call site passes an
/// integer, roots flushed by collected closures, pcall / error, coroutines, a count hook, recursion past the native push depth) against the interpreter with
/// the knob on and off, in the trace modes with `+verify`, exit storms, budgets, GC stress and the stack-move stress. Detector of the `nfroot_*` mutants.
#[test]
fn z201_nfroot_programs() {
    let mut jobs = Vec::new();
    for p in ["z201_nfroot", "z187_dj"] {
        for trace in ["always", "on2", "on", "on16"] {
            for lim in [format!("nfroot=1,{H1_PROC}"), format!("nfroot=0,{H1_PROC}")] {
                jobs.push(Job::new(p, trace).limits_s(&lim));
                jobs.push(Job::new(p, trace).limits_s(&lim).opts("+verify"));
                jobs.push(
                    Job::new(p, trace)
                        .limits_s(&lim)
                        .opts("+exitstorm=3 +verify"),
                );
                jobs.push(Job::new(p, trace).limits_s(&lim).budget(17));
            }
            jobs.push(
                Job::new(p, trace)
                    .limits_s(&format!("nfroot=1,{H1_PROC}"))
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s(&format!("nfroot=1,{H1_PROC}"))
                    .env("RUSTYNAIL_GC_STRESS", "1"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s(&format!("nfroot=1,{H1_PROC}"))
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
            );
        }
    }
    compare(jobs);
}

/// Section 181AP (`convzero`): `z181_convzero` (`i + 0.0` of converted integers, `x + 0.0` of floats including `-0.0`, NaN-free infinities, rounding of
/// huge integers) against the interpreter with the knob on and off, in the trace modes with `+verify`, exit storms and GC stress. Mutant `convzero_any`.
#[test]
fn z181_convzero_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for lim in ["convzero=1", "convzero=0"] {
            for opts in [
                "",
                "+verify",
                "+exitstorm=3 +verify",
                "-fwd -cse -loop -sink",
            ] {
                jobs.push(Job::new("z181_convzero", trace).opts(opts).limits_s(lim));
            }
            jobs.push(
                Job::new("z181_convzero", trace)
                    .limits_s(lim)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    compare(jobs);
}

/// Section 186AU (`innerlink` bit 6): the prep link of bit 0 only into the loop of a recursive prototype. `z186_recursive_link` (`walk` calls itself) links
/// with bits 1 and 65, `z186_flat_link` (a loop of a non-recursive function) links with 1 and not with 65; both against the interpreter, `+verify`, exit storms
/// and GC stress. Mutant `innerlink_rec_ignored`.
#[test]
fn z186_reclink_programs() {
    let mut jobs = Vec::new();
    for p in ["z186_recursive_link", "z186_flat_link"] {
        for trace in ["always", "on2"] {
            for lim in ["innerlink=1", "innerlink=65", "innerlink=0"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s("innerlink=65"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("innerlink=65")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        let plain = j.opts.is_empty() && j.env.is_empty() && j.trace == "always";
        if !plain {
            continue;
        }
        let links = o.stats.inner_links;
        match (j.prog.as_str(), j.limits.as_str()) {
            (_, "innerlink=0") => assert_eq!(links, 0, "{}: links without the knob", j.tag()),
            ("z186_recursive_link", _) => {
                assert!(links >= 1, "{} {}: links {links}", j.tag(), j.limits);
            }
            ("z186_flat_link", "innerlink=1") => {
                assert!(links >= 1, "{} {}: links {links}", j.tag(), j.limits);
            }
            ("z186_flat_link", "innerlink=65") => {
                assert_eq!(links, 0, "{}: a link into a non-recursive loop", j.tag());
            }
            _ => {}
        }
    }
}

/// Section 163V (`bytenopush`): `string.byte(s, i, j)` ranges with the native's copies above the arguments left undefined, the knob on and off, in
/// the trace modes with lockstep, exit storms, GC stress and the stack-move stress, the knob at 7 (default), 3, 1 and 0. Mutants `bytenopush_lose_last`, `byteunb_lib_only`.
#[test]
fn v163_byte_programs() {
    let mut jobs = Vec::new();
    for (prog, trace) in ["v163_byte"]
        .into_iter()
        .flat_map(|p| ["always", "on2", "on"].map(move |t| (p, t)))
    {
        for lim in [
            "bytenopush=7",
            "bytenopush=3",
            "bytenopush=1",
            "bytenopush=0",
        ] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 17),
                ("+emurun +verify", 0),
                ("-fwd -cse -loop -sink", 0),
            ] {
                let mut j = Job::new(prog, trace).opts(opts).limits_s(lim);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_GC_STRESS", gc),
                );
            }
            jobs.push(
                Job::new(prog, trace)
                    .limits_s(lim)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
            );
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.installed >= 2 && o.stats.entered >= 1,
                "v163: traces did not run: {}",
                o.stats.line()
            );
        }
    }
}

/// BUNDLE-G1 items 4 and 5: `string.format("%s", s)` folded to `s` (K3b: `g1fmt`, hard-wired on) and the inline long-string equality (`asm::streq_fast`) in every trace mode with lockstep, exit storms, budgets, GC stress and the stack-move stress. Mutants `g1fmt_fmt_guard_skip`, `g1fmt_result_fmt`, `streq_inline_len_diff_eq`, `streq_inline_tail_ne_eq`, `streq_inline_tail_eq`.
#[test]
fn g1_programs() {
    const ON: &str = "";
    let mut jobs = Vec::new();
    for (prog, trace) in ["g1_fmt", "g1_streq"]
        .into_iter()
        .flat_map(|p| ["always", "on2", "on"].map(move |t| (p, t)))
    {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
            ("+emurun +verify", 0),
        ] {
            let mut j = Job::new(prog, trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = ON.into();
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            let mut j = Job::new(prog, trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = ON.into();
            jobs.push(j);
        }
        let mut j = Job::new(prog, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = ON.into();
        jobs.push(j);
        // (section 111-I: `streqx` (default 1) fuses the long-string `==` with its guard, so the unfused inline compare runs only without
        // it: mutants `streq_inline_*`)
        for opts in ["", "+verify", "+exitstorm=3 +verify"] {
            jobs.push(Job::new(prog, trace).opts(opts).limits_s("streqx=0"));
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.limits == ON {
            assert!(
                o.stats.installed >= 1 && o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// C2: tier-1 comparisons of non-numbers / `SETUPVAL` of collectable values (`jit_cmp`, `jit_setupval`; no knob: the controls are the
/// jit-off twin and the trace modes) in every trace mode, with exit storms, budgets, GC stress and the stack-move stress.
/// Mutants `c2cmp_swap`, `c2cmp_exit_skip`, `c2cmp_eq_mm_skip`, `c2setupval_barrier_skip`.
#[test]
fn c2_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("c2_tier1", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            jobs.push(Job::new("c2_tier1", trace).env("RUSTYNAIL_GC_STRESS", gc));
        }
        jobs.push(Job::new("c2_tier1", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// BUNDLE-B: tier-1 comparisons whose `__lt` / `__le` / `__eq` is a Lua function (the metamethod frame is pushed by `jit_cmp`, its `RETURN`
/// finishes the comparison by `jit_mm_ret` and a resume entry at the `JMP`): program `bb_cmpmm` against the jit-off run in every trace mode,
/// with exit storms, budgets, GC stress and the stack-move stress. Mutants `mmret_nc_skip`, `mmret_flag_false`, `mmcmp_savedpc_skip`
/// (and `c2cmp_swap`, which also swaps the continuation).
#[test]
fn bb_cmpmm_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("bb_cmpmm", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            jobs.push(Job::new("bb_cmpmm", trace).env("RUSTYNAIL_GC_STRESS", gc));
        }
        jobs.push(Job::new("bb_cmpmm", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// BUNDLE-B item 2 (`tset`, bit 2 = the nil-slot stores): the tier-1 stores into nil-valued nodes and empty array slots of tables with a metatable (limit `nilset`, struct default
/// 0): programs `ba_nilset` and `r2_nilstore` against the interpreter run, in every trace mode, with exit storms, budgets, GC stress and the
/// stack-move stress, with the knob on and (for the control) off. Programs `bb_tset` (string and integer-hash keys) too. Mutants `nilset_flags_skip`,
/// `nilset_mt_skip`, `nilset_barrier_skip`, `nilset_arr_mt_skip`, `tset_str_tag_skip`, `tset_int_key_unchecked`.
#[test]
fn bb_tset_programs() {
    let mut jobs = Vec::new();
    for p in [
        "ba_nilset",
        "r2_nilstore",
        "bb_tset",
        "bb_tset_tkey",
        "g1_tget",
    ] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 3),
                ("", 17),
                ("-loop", 0),
            ] {
                let mut j = Job::new(p, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", gc));
            }
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
        }
    }
    for j in jobs.iter_mut() {
        j.limits = "tset=15".into();
    }
    for p in [
        "ba_nilset",
        "r2_nilstore",
        "bb_tset",
        "bb_tset_tkey",
        "g1_tget",
    ] {
        let mut off = Job::new(p, "always").opts("+verify");
        off.limits = "tset=0".into();
        jobs.push(off);
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// T3: the inline first `__index` level of the tier-1 `GETFIELD` / `SELF` / `GETTABUP` templates (limit `t3idx`, struct default 0): every
/// receiver-miss shape of program `t3_index` against the interpreter run, in every trace mode, with exit storms, budgets, GC stress and
/// the stack-move stress, with the knob on and (for the control) off. Mutants `t3idx_nil_hit`, `t3idx_use_mt`.
#[test]
fn t3_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("t3_index", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            jobs.push(Job::new("t3_index", trace).env("RUSTYNAIL_GC_STRESS", gc));
        }
        jobs.push(Job::new("t3_index", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    for j in jobs.iter_mut() {
        j.limits = "t3idx=1".into();
    }
    let mut off = Job::new("t3_index", "always").opts("+verify");
    off.limits = "t3idx=0".into();
    jobs.push(off);
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// BUNDLE-T1I: the inline built-ins of the tier-1 `CALL` template (`type`, `math.floor/abs/max/min/sqrt`, `string.byte/len`, `select('#')`,
/// `rawlen`): normal and abnormal arguments, replaced globals / fields / aliases in the middle of hot loops, hooks, other argument counts,
/// multiple results and the argument errors against the interpreter run, in every trace mode (the knob is on with traces only), with exit
/// storms, budgets, GC stress in both modes and the stack-move stress; the knob off and single bits are the controls.
/// Mutants `t1i_type_ident_skip`, `t1i_lcf_ident_skip`, `t1i_floor_inexact`, `t1i_minmax_le`, `t1i_byte_lo_skip`, `t1i_abs_float_sign`,
/// `t1i_select_count`, `t1i_rawlen_next_skip`, `t1i_sqrt_int_bits`, `t1i_type_index`.
#[test]
fn t1i_inline_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("t1i_inline", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            jobs.push(Job::new("t1i_inline", trace).env("RUSTYNAIL_GC_STRESS", gc));
            jobs.push(
                Job::new("t1i_inline", trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .env("RUSTYNAIL_GC_MODE", "inc"),
            );
        }
        jobs.push(Job::new("t1i_inline", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    for j in jobs.iter_mut() {
        j.limits = "t1inline=1023".into();
    }
    // (BUNDLE-M: floats whose floor is not an integer: mutant `t1i_floor_inexact`)
    for trace in ["always", "on2"] {
        for opts in ["", "+verify"] {
            let mut j = Job::new("t1i_floor2", trace).opts(opts);
            j.limits = "t1inline=1023".into();
            jobs.push(j);
        }
    }
    // controls: the knob off, and every bit alone
    for l in [
        "t1inline=0",
        "t1inline=1",
        "t1inline=2",
        "t1inline=4",
        "t1inline=8",
        "t1inline=16",
        "t1inline=32",
        "t1inline=64",
        "t1inline=128",
        "t1inline=256",
        "t1inline=512",
    ] {
        let mut off = Job::new("t1i_inline", "always").opts("+verify");
        off.limits = l.into();
        jobs.push(off);
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// H2a: `setmetatable` inline in the tier-1 `CALL` / `TAILCALL` templates and the inline tail call of the built-in rows (`h2_setmt`): normal and
/// abnormal arguments, a protected / old / `__gc` metatable, old and black tables, metamethod frames, a replaced function, hooks, coroutines. In every
/// trace mode with `+verify`, exit storms, count budgets, GC stress 1 and 2 in both collector modes (with the heap verifier), the stack-move stress and
/// the limit off / on. Mutants `t1i_setmt_gc_skip`, `t1i_setmt_black_skip`, `t1i_setmt_old_skip`, `t1i_setmt_arg_skip`, `t1i_tail_count_skip`,
/// `t1i_tail_mm_skip`.
#[test]
fn h2_setmt_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("h2_setmt", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            jobs.push(Job::new("h2_setmt", trace).env("RUSTYNAIL_GC_STRESS", gc));
            jobs.push(
                Job::new("h2_setmt", trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .env("RUSTYNAIL_GC_MODE", "inc"),
            );
            jobs.push(
                Job::new("h2_setmt", trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .env("RUSTYNAIL_GC_VERIFY", "1"),
            );
        }
        jobs.push(Job::new("h2_setmt", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    for j in jobs.iter_mut() {
        j.limits = "t1inline=2047".into();
    }
    // controls: the knob off, and the setmetatable row alone
    for l in ["t1inline=0", "t1inline=1024", "t1inline=1023"] {
        let mut j = Job::new("h2_setmt", "always").opts("+verify");
        j.limits = l.into();
        jobs.push(j);
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// H2b: `SETFIELD` of a new key inline in tier 1 (`h2_newkey`): generated insertion sequences read back in `pairs` order, metamethod-absence flags, `__newindex`,
/// nil values, old (black) tables in both collector modes, layout ids of 8+ node parts under shape guards. In every trace mode with `+verify`, exit storms, count
/// budgets, GC stress 1 and 2 (with the heap verifier), the stack-move stress and the limit off / on. Mutants `newkey_black_skip`, `newkey_nil_value`,
/// `newkey_nonempty_skip`, `newkey_mt_skip`, `newkey_flags_skip`, `newkey_layout_skip`, `newkey_mainpos_off`, `newkey_dummy_skip`.
#[test]
fn h2_newkey_programs() {
    // (the program prints keys in `pairs` order, which follows the string-hash seed: random per process unless pinned; every job pins it below)
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("h2_newkey", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            jobs.push(Job::new("h2_newkey", trace).env("RUSTYNAIL_GC_STRESS", gc));
            jobs.push(
                Job::new("h2_newkey", trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .env("RUSTYNAIL_GC_MODE", "inc"),
            );
            jobs.push(
                Job::new("h2_newkey", trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .env("RUSTYNAIL_GC_VERIFY", "1"),
            );
        }
        // the heap verifier without GC stress: the program's own collections then leave the old tables black when a young value is stored into them
        jobs.push(Job::new("h2_newkey", trace).env("RUSTYNAIL_GC_VERIFY", "1"));
        // (5.4 has no black table at an insertion there: the generational collector stepped at every safepoint does)
        jobs.push(
            Job::new("h2_newkey", trace)
                .env("RUSTYNAIL_GC_STRESS", "2")
                .env("RUSTYNAIL_GC_VERIFY", "1")
                .env("TR_CORE_GCMODE", "gen"),
        );
        jobs.push(Job::new("h2_newkey", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    // controls: the knob off (the old tier 1), on
    for l in ["tset=15", "tset=31", "tset=0"] {
        for trace in ["always", "on"] {
            let mut j = Job::new("h2_newkey", trace).opts("+verify");
            j.limits = l.into();
            jobs.push(j);
        }
    }
    // (the seed pinned per job: `set_var` leaked it into the children of the tests running at the same time)
    let res = compare(jobs.into_iter().map(|j| j.seed(0)).collect());
    assert!(!res.is_empty());
}

/// H2c: `TAILCALL` with `B` = 0 of a Lua closure inline in tier 1 (`h2_tail`): argument counts 0 / 1 / 3 of the last call against callees with fewer, equal and
/// more parameters, vararg and native callees, `__call`, closures capturing locals, errors, hooks, tracebacks, coroutines, deep recursion. In every trace mode with
/// `+verify`, exit storms, count budgets, GC stress and the stack-move stress. Mutants `tailfast_dyn_count_short`, `tailfast_dyn_top_high` (and the R1 rows).
#[test]
fn h2_tail_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("h2_tail", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            jobs.push(Job::new("h2_tail", trace).env("RUSTYNAIL_GC_STRESS", gc));
            jobs.push(
                Job::new("h2_tail", trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .env("RUSTYNAIL_GC_MODE", "inc"),
            );
        }
        jobs.push(Job::new("h2_tail", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// K4 (`innerside`): a recursive evaluator whose `call` nodes loop over their arguments. Side recordings that end in the loop of an inlined callee frame
/// (`InnerLoop`) stop after `innerside` of them per family: the default stops at 4 (`InnerLoop` aborts of the run: at most `innerside` plus the ones in flight),
/// `innerside=0` is the old unlimited behaviour; the output is the interpreter's in every mode. Mutant `innerside_ignored`.
#[test]
fn k4_innerside_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "innerside=0,dynunroll=0",
            "innerside=2,dynunroll=0",
            "dynunroll=0",
        ] {
            jobs.push(
                Job::new("k4_eval_loop", trace)
                    .opts("+verify")
                    .limits_s(lim),
            );
        }
        jobs.push(Job::new("k4_eval_loop", trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new("k4_eval_loop", trace).budget(17));
        jobs.push(Job::new("k4_eval_loop", trace).env("RUSTYNAIL_GC_STRESS", "2"));
        jobs.push(Job::new("k4_eval_loop", trace).opts("+emurun +verify"));
    }
    jobs.push(Job::new("k4_eval_loop", "t1"));
    let res = compare(jobs);
    for trace in ["always", "on2"] {
        let find = |lim: &str| {
            res.iter()
                .find(|(j, _)| {
                    j.prog == "k4_eval_loop"
                        && j.trace == trace
                        && j.limits == lim
                        && j.opts == "+verify"
                        && j.env.is_empty()
                })
                .map(|(_, o)| o.stats.clone())
                .expect("job")
        };
        // (section 75.7: `dynunroll=0`: the `InnerLoop` side aborts this test counts are what `dynunroll` removes)
        let (off, two, def) = (
            find("innerside=0,dynunroll=0"),
            find("innerside=2,dynunroll=0"),
            find("dynunroll=0"),
        );
        let inner = |s: &TStats| s.side_aborts.get("InnerLoop").copied().unwrap_or(0);
        eprintln!(
            "k4_eval_loop [{trace}] InnerLoop side aborts: off {} two {} default {}",
            inner(&off),
            inner(&two),
            inner(&def)
        );
        assert!(
            inner(&off) >= 8,
            "[{trace}] the program fails side recordings with InnerLoop: {}",
            off.line()
        );
        assert!(
            inner(&def) < inner(&off) && inner(&two) < inner(&off) && inner(&def) <= inner(&two),
            "[{trace}] the guard stops them: off {} two {} default {}",
            inner(&off),
            inner(&two),
            inner(&def)
        );
    }
}

/// H5: sunk tables that a trace exit materialises (`h5_sink_next`): the node layout (`pairs` order, the string-hash seed is pinned), sizes, repeated keys, nil values,
/// tables past their presized hash part, sunk metatables and their metamethod flags equal the interpreter's. In every trace mode with `+verify`, exit storms (nearly
/// every exit materialises), the writeback layout, count budgets, GC stress and with sinking off. Mutants `sinkfast_order_reversed`, `sinkfast_flags_skip`,
/// (the other checks of the fast path are defences against states the recorder never produces).
#[test]
fn h5_sink_next_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(Job::new("h5_sink_next", trace).opts("+verify"));
        jobs.push(Job::new("h5_sink_next", trace).opts("+exitstorm=3"));
        jobs.push(Job::new("h5_sink_next", trace).opts("+wb +exitstorm=5 +verify"));
        jobs.push(Job::new("h5_sink_next", trace).opts("+exitstorm=7 +verify +randra=3"));
        jobs.push(Job::new("h5_sink_next", trace).budget(17));
        jobs.push(Job::new("h5_sink_next", trace).opts("+wb"));
        for gc in ["1", "2"] {
            jobs.push(Job::new("h5_sink_next", trace).env("RUSTYNAIL_GC_STRESS", gc));
            jobs.push(
                Job::new("h5_sink_next", trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .env("RUSTYNAIL_GC_MODE", "inc"),
            );
        }
    }
    jobs.push(Job::new("h5_sink_next", "always").opts("-loop -fwd"));
    jobs.push(Job::new("h5_sink_next", "always").opts("-sink"));
    // (section 111-I: `mattpl` (default 1) stamps the fast tables from templates, so the insertion path of H5 and its flags reset run only
    // without it: mutant `sinkfast_flags_skip`)
    for trace in ["always", "on2"] {
        for opts in ["+verify", "+exitstorm=3", "+exitstorm=7 +verify +randra=3"] {
            jobs.push(
                Job::new("h5_sink_next", trace)
                    .opts(opts)
                    .limits_s("mattpl=0"),
            );
        }
    }
    // (the seed pinned per job: `set_var` leaked it into the children of the tests running at the same time)
    let res = compare(jobs.into_iter().map(|j| j.seed(0)).collect());
    let sunk = res
        .iter()
        .filter(|(j, _)| j.trace == "always" && j.opts == "+verify")
        .map(|(_, o)| o.stats.sunk)
        .max()
        .unwrap_or(0);
    assert!(sunk >= 1, "h5_sink_next: no table was sunk");
}

/// BUNDLE-K (B): the tier-1 `SELF` on a string receiver (`strself`): every change of the string library / metatable between calls of a hot
/// loop against the interpreter run, in every trace mode, with exit storms, budgets, GC stress and the stack-move stress (K3b: `strself` is hard-wired on; `t3idx=0` is the control without the string metatable address).
/// Mutants `strself_tag_skip`, `strself_mt_skip`, `strself_nil_hit`.
#[test]
fn k_strself_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("k_strself", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            jobs.push(Job::new("k_strself", trace).env("RUSTYNAIL_GC_STRESS", gc));
        }
        jobs.push(Job::new("k_strself", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    for j in jobs.iter_mut() {
        j.limits = "t3idx=2".into();
    }
    // (BUNDLE-M: the receiver of a hot `SELF` site that is sometimes not a string: mutant `strself_tag_skip`)
    for trace in ["always", "on2", "on"] {
        for (opts, lim) in [
            ("", "t3idx=2"),
            ("+verify", "t3idx=2"),
            ("+verify", ""),
            ("+exitstorm=3 +verify", ""),
        ] {
            jobs.push(Job::new("k_strself2", trace).opts(opts).limits_s(lim));
        }
    }
    for l in ["t3idx=0"] {
        let mut off = Job::new("k_strself", "always").opts("+verify");
        off.limits = l.into();
        jobs.push(off);
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// BUNDLE-L (D1): collectable stores into closed upvalues (aborted: the upvalue-barrier recording was removed in K1), absent-key loads (integer and string
/// keys, nil-valued nodes, metatables added in the middle, rehash) and CONCAT-built keys in every trace mode, with exit storms, budgets, GC stress (incremental
/// and generational, with the heap verifier) and the stack-move stress; `dynmask=1` (dynamic keys with the absence walk) and the control without it.
/// (The `HREF_ABS` walk is `dynmask`'s: the mutant `habs_found_ignored` is detected by `dm_programs`.)
#[test]
fn l_d1_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("l_d1", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            jobs.push(Job::new("l_d1", trace).env("RUSTYNAIL_GC_STRESS", gc));
            jobs.push(
                Job::new("l_d1", trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .env("TR_CORE_GCMODE", "gen"),
            );
        }
        jobs.push(
            Job::new("l_d1", trace)
                .env("RUSTYNAIL_GC_STRESS", "2")
                .env("RUSTYNAIL_GC_VERIFY", "1"),
        );
        jobs.push(Job::new("l_d1", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
    }
    for j in jobs.iter_mut() {
        j.limits = "dynmask=1".into();
    }
    for l in ["dynmask=0", "dynmask=1,lockstep=1"] {
        let mut off = Job::new("l_d1", "always").opts("+verify");
        off.limits = l.into();
        jobs.push(off);
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// DYNMASK: dynamic short-string keys with the node count and node vector read at run time (`HREFV` `HREF_DYN`), nil-miss loads (`HREF_NIL`)
/// and `NEWREF` for absent dynamic stores: a table that rehashes between lookups of one trace, tables of different sizes in one loop (the
/// empty table's dummy node included), `__index` / `__newindex` chains that change in the middle, `rawget`, long strings and non-string keys
/// in a dynamic-key loop, nil / NaN keys (the same errors), array parts, dead keys, concatenation-built keys, in every trace mode with
/// verification, exit storms, budgets, GC stress (incremental and generational, with the heap verifier) and the stack-move stress; the knob off
/// is the control. Mutants `dynmask_mask_off_by_one`, `dynmask_cse_merge`, `dynmask_nil_store`,
/// `dynmask_nil_meta_skip`.
#[test]
fn dm_programs() {
    let mut jobs = Vec::new();
    for p in ["dm_dynkey", "dm_growth"] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 3),
                ("", 17),
                ("-loop", 0),
                ("-fwd -cse -sink", 0),
            ] {
                let mut j = Job::new(p, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", gc));
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", gc)
                        .env("TR_CORE_GCMODE", "gen"),
                );
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_GC_VERIFY", "1"),
            );
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
        }
    }
    for j in jobs.iter_mut() {
        j.limits = "dynmask=1".into();
    }
    let mut more = Vec::new();
    for p in ["dm_dynkey", "dm_growth"] {
        for l in ["dynmask=1,lockstep=1", "dynmask=0"] {
            for opts in ["+verify", "+exitstorm=3 +verify"] {
                let mut j = Job::new(p, "always").opts(opts);
                j.limits = l.into();
                more.push(j);
            }
        }
    }
    jobs.extend(more);
    // the shipped process defaults of every other knob (nil-valued stores, header-safe library calls, 64-bit key compares, ...)
    for p in ["dm_dynkey", "dm_growth"] {
        for trace in ["always", "on2"] {
            for opts in [
                "",
                "+verify",
                "+exitstorm=3 +verify",
                "+exitstorm=7 +verify +randra=5",
            ] {
                let mut j = Job::new(p, trace).opts(opts).env("TR_CORE_PROCESS", "1");
                j.limits = "dynmask=1".into();
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                let mut j = Job::new(p, trace)
                    .env("TR_CORE_PROCESS", "1")
                    .env("RUSTYNAIL_GC_STRESS", gc);
                j.limits = "dynmask=1".into();
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "dm_dynkey"
            && j.trace == "always"
            && j.opts == "+verify"
            && j.limits == "dynmask=1"
            && j.env.is_empty()
        {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// DYNMASK: a table that grows between the lookups of a loop does not make the loop exit per rehash (the node-count guard of the older form
/// did: a side trace chain, then a blacklisted exit and an exit per iteration). Detector of `dynmask_mask_off_by_one` (a key at a main position
/// the wrong mask does not reach is a run-time miss).
#[test]
fn dm_growth_exits_are_bounded() {
    let mut off = Job::new("dm_growth", "always").opts("+verify");
    // `typesides=0`: the bound below is about the rehash exits; with the shipped `typesides` the value-type flips of the program (nil to number
    // at the first hit of each loop) get side traces whose hops are counted as exits as well
    off.limits = "dynmask=0,typesides=0".into();
    let mut on = Job::new("dm_growth", "always").opts("+verify");
    on.limits = "dynmask=1,typesides=0".into();
    let res = compare(vec![off, on]);
    let (e0, e1) = (res[0].1.stats.exits, res[1].1.stats.exits);
    assert!(
        res[1].1.stats.installed >= 1,
        "no trace: {}",
        res[1].1.stats.line()
    );
    assert!(
        e1 <= e0,
        "dynmask=1 exits more ({e1}) than dynmask=0 ({e0}): {}",
        res[1].1.stats.line()
    );
    assert!(
        e1 < 6000,
        "too many exits with dynmask=1: {}",
        res[1].1.stats.line()
    );
}

/// P2: the tree-aware ineffective-trace rule (`ineffcover`) and side traces on every hot type-guard exit (`typesides`): the scheduler
/// loop (many exit sites, each with a side trace), the type-flip phases of rolled loops and the exit storm that must terminate, against
/// the interpreter run in every trace mode, with exit storms, budgets, GC stress and the stack-move stress; the knobs off are the control.
/// Mutants `ineff_cover_ignored`, `ineff_persist_never`, `typesides_ignored`.
#[test]
fn p2_programs() {
    let mut jobs = Vec::new();
    for p in ["p2_scheduler", "p2_type_flip", "p2_storm"] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 3),
                ("", 17),
                ("-loop", 0),
            ] {
                let mut j = Job::new(p, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", gc));
            }
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
        }
    }
    for j in jobs.iter_mut() {
        j.limits = "ineffcover=1,typesides=1".into();
    }
    for p in ["p2_scheduler", "p2_type_flip", "p2_storm"] {
        for l in [
            "ineffcover=0,typesides=0",
            "ineffcover=1,typesides=0",
            "ineffcover=0,typesides=1",
        ] {
            let mut j = Job::new(p, "always").opts("+verify");
            j.limits = l.into();
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// P2: the scheduler loop keeps its tree: with `ineffcover` no root is flushed as ineffective and side traces are installed.
/// Mutant `ineff_cover_ignored`.
#[test]
fn p2_scheduler_tree_is_kept() {
    let mut on = Job::new("p2_scheduler", "always");
    on.limits = "ineffcover=1,typesides=1".into();
    let r = run_all(vec![on]).remove(0).1;
    assert!(r.ok, "{}", r.stderr);
    assert_eq!(r.stats.ineffective, 0, "p2_scheduler: {}", r.stats.line());
    assert!(
        r.stats.side_installed >= 2,
        "p2_scheduler: {}",
        r.stats.line()
    );
}

/// P2: a hot type-guard exit of a rolled root gets a side trace instead of flushing the family (`typesides`); the control flushes
/// (`Rerec`). Mutant `typesides_ignored`.
#[test]
fn p2_type_guard_exits_get_side_traces() {
    let mut on = Job::new("p2_type_flip", "always");
    on.limits = "ineffcover=1,typesides=1".into();
    let mut off = Job::new("p2_type_flip", "always");
    off.limits = "ineffcover=1,typesides=0".into();
    let mut res = run_all(vec![on, off]);
    let off = res.remove(1).1;
    let on = res.remove(0).1;
    assert!(on.ok && off.ok, "{} {}", on.stderr, off.stderr);
    assert!(
        on.stats.side_installed > off.stats.side_installed,
        "on: {} off: {}",
        on.stats.line(),
        off.stats.line()
    );
}

/// P2: a persistent type change at a peeled root's guard (the `ineff_marking` pattern) is still flushed as ineffective with
/// `ineffcover` on and the head ends Black: the coverage rule only spares trees whose exits are spread over several sites.
/// Mutant `ineff_persist_never`.
// needs the mutant `forloop_step_always_lit` (feature `tr_mutants`), see `ineffective_trace_rule`
#[cfg(feature = "tr_mutants")]
#[test]
fn p2_persistent_change_is_still_flushed() {
    for trace in ["always", "on2"] {
        let mut muts = std::env::var("RUSTYNAIL_JIT_MUT").unwrap_or_default();
        if !muts.is_empty() {
            muts.push(',');
        }
        muts.push_str("forloop_step_always_lit");
        let mut j = Job::new("ineff_marking", trace).env("RUSTYNAIL_JIT_MUT", &muts);
        j.limits = "ineffcover=1,typesides=1,hoptop=98".into();
        let r = run_all(vec![j]).remove(0).1;
        assert!(r.ok, "ineff_marking: {}", r.stderr);
        assert!(
            r.stats.ineffective >= 1,
            "ineff_marking [{trace}]: the rule did not fire: {}",
            r.stats.line()
        );
        assert!(
            r.stats.blacklisted >= 1,
            "ineff_marking [{trace}]: {}",
            r.stats.line()
        );
        assert!(
            r.stats.exits <= 64 * 1024,
            "ineff_marking [{trace}]: too many exits: {}",
            r.stats.line()
        );
    }
}

/// P-M3: the native self-recursion program in every mode with the lockstep, exit storms, small budgets, GC stress and the limits
/// that turn the feature off or change the unroll depth (`recnat` is off by default: the jobs turn it on).
#[test]
fn pm3_programs_run_on_traces() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(
            Job::new("pm3_rec2", trace)
                .opts("+verify")
                .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
        );
        jobs.push(Job::new("pm3_rec", trace).opts("+verify"));
        jobs.push(Job::new("pm3_rec", trace).opts("+exitstorm=3"));
        jobs.push(Job::new("pm3_rec", trace).opts("+exitstorm=1 +verify"));
        jobs.push(Job::new("pm3_rec", trace).opts("+exitstorm=7 +verify +randra=3"));
        jobs.push(Job::new("pm3_rec", trace).budget(17));
        jobs.push(Job::new("pm3_rec", trace).budget(1));
    }
    jobs.push(Job::new("pm3_rec", "always").opts("-loop -fwd"));
    // BUNDLE-M: the `CallInfo.top` of a natively pushed frame (`__citop`, mutant `rec_push_top_off`)
    for trace in ["always", "on2"] {
        jobs.push(Job::new("bm_rec_top", trace).opts("+verify"));
        jobs.push(Job::new("bm_rec_top", trace).opts("+exitstorm=3"));
    }
    // Eager frames (`lazyci=0`): the push stores `top`, `callstatus`, ... by hand (mutants `rec_push_top_off`, `rec_push_callstatus_off`). With the
    // process default (`lazyci=1`) every loop-free recursion here is lazy and the eager push is not generated: these jobs are its only detectors.
    for p in ["pm3_rec", "bm_rec_top", "r2_rec"] {
        for trace in ["always", "on2"] {
            for opts in ["+verify", "+exitstorm=3"] {
                let mut j = Job::new(p, trace).opts(opts);
                j.limits = "recnat=1,lazyci=0".into();
                jobs.push(j);
            }
        }
    }
    for gc in ["1", "2"] {
        let mut j = Job::new("pm3_rec", "always").opts("+verify");
        j.env.push(("RUSTYNAIL_GC_STRESS".into(), gc.into()));
        jobs.push(j);
    }
    for l in [
        "recnat=1,fnroot=1",
        "recnat=1,unroll=4,maxdepth=6",
        "recnat=0",
    ] {
        let mut j = Job::new("pm3_rec", "always").opts("+verify");
        j.limits = l.into();
        jobs.push(j);
    }
    // K4: with `cispare` bit 2 (the default) the entry of a root extends the `CallInfo` chain by the trace's depth, which hides the missing check at an
    // inner entry (mutant `rec_inner_room_skip`): every job without limits runs once more with the C36 behaviour (`cispare=1`), which keeps the chain as
    // short as a tier-1 frame leaves it
    let again: Vec<Job> = jobs
        .iter()
        .filter(|j| j.limits.is_empty())
        .cloned()
        .map(|mut j| {
            j.limits = "recnat=1,cispare=1".into();
            j
        })
        .collect();
    for j in jobs.iter_mut().filter(|j| j.limits.is_empty()) {
        j.limits = "recnat=1".into();
    }
    jobs.extend(again);
    compare(jobs);
}

/// BUNDLE-K L1 (`lazyci`): the recursion programs and the observers at depth (traceback, getinfo, getlocal, errors through pcall / xpcall, hooks,
/// collector, coroutine yields, stack overflow, roots entered from C) with lazy frames in every trace mode, with exit storms (every guard fails
/// every N-th time: a chain is completed at a different depth each time), small budgets, GC stress and the limits that change the unroll depth.
/// The mutants `lazy_*` break the completion of a chain, the region root or the native return; this family catches them.
#[test]
fn bk_lazy_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for p in [
            "pm3_rec", "bk_obs1", "bk_obs2", "bk_obs3", "bk_obs4", "r2_rec",
        ] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=1 +verify"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).budget(1));
        }
    }
    jobs.push(Job::new("px_rec_landing", "always").opts("+verify"));
    jobs.push(Job::new("px_rec_landing", "always").opts("+exitstorm=3"));
    jobs.push(
        Job::new("bk_obs1", "always")
            .opts("+verify")
            .env("RUSTYNAIL_GC_STRESS", "2"),
    );
    jobs.push(
        Job::new("bk_obs1", "always")
            .opts("+verify")
            .env("RUSTYNAIL_GC_STRESS", "1"),
    );
    // `bk_obs5`: a collector step inside the inlined callee, between the exit that rebuilt frames above the lazy chain and the next leave. The
    // heap verifier (`RUSTYNAIL_GC_VERIFY=1`) checks the CallInfo chain of every thread (a Lua frame has `top = func + 1 + maxstacksize` and the
    // `kcache` of its closure), which is what detects `lazy_mat_no_leave`: the frame the callee returns to keeps a stale `top` and `kcache`,
    // nothing a program prints depends on them. (A GC stress level does not reach that stub: those jobs run without it.)
    for trace in ["always", "on2"] {
        for opts in ["", "+exitstorm=3"] {
            jobs.push(
                Job::new("bk_obs5", trace)
                    .opts(opts)
                    .env("RUSTYNAIL_GC_VERIFY", "1"),
            );
        }
    }
    for l in ["unroll=4,maxdepth=6", "fnroot=1", "lazyci=0"] {
        let mut j = Job::new("bk_obs1", "always").opts("+verify");
        j.limits = format!("recnat=1,lazyci=2,{l}").replace("lazyci=2,lazyci=0", "lazyci=0");
        jobs.push(j);
    }
    for j in jobs.iter_mut().filter(|j| j.limits.is_empty()) {
        j.limits = "recnat=1,lazyci=2".into();
    }
    compare(jobs);
}

/// H7 (recursion protocol diet): recursion shapes (fib, ackermann, mutual, varargs, closures, upvalue callee replaced mid-run), depth near and at the
/// stack limit, errors / pcall / tracebacks at depth, coroutines yielding inside recursion, hooks, and an upvalue that aliases register 0 of a
/// loop frame (detector of `uvrel_frame_off`). Every trace mode, exit storms, small budgets, GC stress 2 (not on the deep / hook programs).
#[test]
fn h7_recursion_programs() {
    let progs = [
        "h7_01_upval_alias_frame",
        "h7_02_rec_shapes",
        "h7_03_rec_closures_varargs",
        "h7_04_rec_depth_limit",
        "h7_05_rec_errors",
        "h7_06_rec_coroutine",
        "h7_07_rec_hooks",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        let heavy = p.contains("depth") || p.contains("hooks");
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace));
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).limits_s("recnat=1"));
            if heavy {
                continue;
            }
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
        }
    }
    compare(jobs);
}

/// A lazy-aware root that ends with a frame link (`nest=2`: its inlined callee has a loop) stores the region root at entry (`lazy_root`): without it
/// a stale root from an earlier deeper descent made `lazy_leave` walk past the base frame (a null dereference in a release build, the
/// "lazy frames are of one prototype" assertion in a debug build). Detector of the mutant `lazy_root_link_root_unset`.
#[test]
fn bk_lazy_link_root_programs() {
    let mut jobs = Vec::new();
    for p in ["bk_lazy_link_root", "g1_room_deep"] {
        for trace in ["always", "on2"] {
            for b in [None, Some(3), Some(17), Some(200)] {
                for opts in ["", "+verify", "+exitstorm=3 +verify"] {
                    let mut j = Job::new(p, trace).opts(opts).limits_s("nest=2");
                    j.budget = b;
                    jobs.push(j);
                }
            }
            jobs.push(
                Job::new(p, trace)
                    .limits_s("nest=2")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            let mut j = Job::new(p, trace).limits_s("nest=2,stitchmin=4");
            // (the count identity needs the oracle build)
            j.ident = cfg!(feature = "t15_oracle");
            j.budget = Some(17);
            jobs.push(j);
        }
    }
    compare(jobs);
}

/// BUNDLE-L (`aidx`, `bhoist`): the array-loop programs (observers, boundaries, matrices) against the interpreter in every checking mode, with each
/// knob alone and both. The mutants `aidx_*` / `bhoist_*` break the complemented index, its displacement, the hoisted guards or their coverage.
#[test]
fn bl_programs() {
    let mut jobs = Vec::new();
    // (BUNDLE-M: `bhoist` is ON by default, so `aidx` alone needs the explicit `bhoist=0`)
    for lim in ["aidx=1,bhoist=0", "aidx=1", "bhoist=1", "aidx=1,bhoist=1"] {
        for trace in ["always", "on2"] {
            for p in ["bl_obs1", "bl_oob", "bl_mat", "bl_off"] {
                for opts in [
                    "",
                    "+verify",
                    "+exitstorm=3",
                    "+exitstorm=1 +verify",
                    "+randra=5 +verify",
                ] {
                    let mut j = Job::new(p, trace).opts(opts);
                    j.limits = lim.into();
                    jobs.push(j);
                }
            }
        }
        for p in ["bl_obs1", "bl_oob", "bl_mat", "bl_off"] {
            let mut j = Job::new(p, "always")
                .opts("+verify")
                .env("RUSTYNAIL_GC_STRESS", "2");
            j.limits = lim.into();
            jobs.push(j);
            let mut j = Job::new(p, "always").budget(17);
            j.limits = lim.into();
            jobs.push(j);
        }
    }
    compare(jobs);
}

/// 5.4: the control-variable alias of a numeric `for` loop in the peeled layout (`opt_loop::ctl_pairs`): recurrences through the previous
/// iteration's store, a control variable rewritten by the body. The mutant `ctl_alias_no_guard` drops the entry equality guard.
#[test]
fn ctl_alias_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for opts in ["", "+verify", "+exitstorm=3", "+randra=5 +verify"] {
            jobs.push(Job::new("ctl_alias", trace).opts(opts));
        }
    }
    let mut j = Job::new("ctl_alias", "always").budget(17);
    j.limits = "bhoist=1".into();
    jobs.push(j);
    compare(jobs);
}

/// BUNDLE-L: the traces of the array programs are installed and entered with both knobs on, and the hoisted guards exist (`ir.hoisted`).
#[test]
fn bl_programs_enter_traces() {
    let mut j = Job::new("bl_mat", "always").opts("+verify");
    j.limits = "aidx=1,bhoist=1".into();
    let res = compare(vec![j]);
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 2 && o.stats.entered >= 1,
            "{}: no trace ran: {}",
            j.prog,
            o.stats.line()
        );
        eprintln!("{:<22} {}", j.prog, o.stats.line());
    }
}

/// BUNDLE-K L1: the method / global recursion programs of R2 (`recany`: `SELF` and `GETTABUP` callees, `RETURN0`, call sites that want 0 / 1 / 2 / all results) with
/// lazy frames; `pm3_rec` has `pcall(fib, ...)` roots (a `CIST_FRESH` root frame must not return natively: the mutant `lazy_ret_root_unchecked`).
#[test]
fn bk_lazy_r2_programs() {
    let on = "recnat=1,recany=1,lazyci=2";
    let mut jobs = Vec::new();
    for p in ["r2_rec", "pm3_rec"] {
        for trace in ["always", "on2"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 3),
                ("", 17),
            ] {
                let mut j = Job::new(p, trace).opts(opts);
                if budget != 0 {
                    j = j.budget(budget);
                }
                j.limits = on.into();
                jobs.push(j);
            }
            for lim in [
                "recnat=1,recany=1,lazyci=2,unroll=4,maxdepth=6",
                "recnat=1,recany=1,lazyci=2,maxside=0",
                "recnat=1,recany=1,lazyci=2,unroll=1",
            ] {
                let mut j = Job::new(p, trace);
                j.limits = lim.into();
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                let mut j = Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", gc);
                j.limits = on.into();
                jobs.push(j);
            }
        }
    }
    compare(jobs);
}

/// BUNDLE-K L1: the lazy traces run (the recursion root is entered and the chain is completed at exits): the observer program installs traces and
/// reports exits at depth.
#[test]
fn bk_lazy_programs_enter_traces() {
    let mut j = Job::new("bk_obs1", "always").opts("+verify");
    j.limits = "recnat=1,lazyci=2".into();
    let res = compare(vec![j]);
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 4 && o.stats.entered >= 1 && o.stats.exits >= 1,
            "{}: no recursion trace ran: {}",
            j.prog,
            o.stats.line()
        );
        eprintln!("{:<22} {}", j.prog, o.stats.line());
    }
}

/// P-M3: the native recursion traces are installed and entered.
#[test]
fn pm3_programs_install_and_enter_traces() {
    let mut j = Job::new("pm3_rec", "always").opts("+verify");
    j.limits = "recnat=1".into();
    let res = compare(vec![j]);
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 2 && o.stats.entered >= 1,
            "{}: no recursion trace ran: {}",
            j.prog,
            o.stats.line()
        );
        eprintln!("{:<22} {}", j.prog, o.stats.line());
    }
}

/// The vararg programs install traces that run, and the counters say what the recorder did.
#[test]
fn pe_programs_install_and_enter_traces() {
    let must = ["vararg_fwd", "vararg_loop", "vararg_types"];
    let mut jobs = Vec::new();
    for p in must {
        jobs.push(Job::new(p, "always").opts("+verify"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
            "{}: no trace ran: {}",
            j.prog,
            o.stats.line()
        );
        eprintln!("{:<22} {}", j.prog, o.stats.line());
    }
}

/// GC stress 1 / 2 over the P-E programs (the exits materialise vararg frames above stale registers; the collector scans them).
#[test]
fn pe_programs_under_gc_stress() {
    let mut jobs = Vec::new();
    for p in PE {
        for stress in ["1", "2"] {
            jobs.push(Job::new(p, "always").env("RUSTYNAIL_GC_STRESS", stress));
            jobs.push(
                Job::new(p, "on2")
                    .opts("+verify")
                    .env("RUSTYNAIL_GC_STRESS", stress),
            );
        }
        jobs.push(
            Job::new(p, "always")
                .env("RUSTYNAIL_GC_STRESS", "2")
                .env("RUSTYNAIL_GC_VERIFY", "1"),
        );
        for mode in ["gen", "inc"] {
            jobs.push(
                Job::new(p, "always")
                    .opts("+verify")
                    .env("TR_CORE_GCMODE", mode),
            );
        }
    }
    compare(jobs);
}

/// Mutants of the pipeline (feature `tr_mutants`, `RUSTYNAIL_JIT_MUT`): each must make some job of the family diverge
/// from the interpreter or crash its child. The lower-level suites catch them as well; this checks that the live
/// programs do.
#[cfg(feature = "tr_mutants")]
#[test]
fn mutants_are_caught_by_live_programs() {
    // Not here: `poll_skip` (only an asynchronous INTERRUPT reaches a running trace), `tbar_skip`, `popped_frame_drop`,
    // `exit_top_off_by_one`, `exit_th_top_not_written`, `exit_kcache_wrong` (state no program reads: tr_asm / tr_exit / tr_record replay
    // tests compare the full state), `upval_range_skip`, `entry_no_extent`, `fcmp_negated` (differs from the correct compare
    // only for NaN operands; until F2b a live program caught it as a side effect, an unrestored temporary register on the
    // exit path of a compare with a constant operand; `tr_asm::emu_peeled_matches_interp` is its detector) and the
    // recorder-level mutants.
    const MUTANTS: &[&str] = &[
        "rolled_no_writeback",
        "snap_drop_last",
        "snap_prune_dead",
        "entry_no_typecheck",
        "callee_guard_skip",
        "entry_no_ci_spare",
        // F1: the hash part (the programs `field_*` of tests/tr_core/progs.rs)
        "hrefk_key_skip",
        "hload_typecheck_skip",
        "hstore_oldcheck_skip",
        "hstore_oldcheck_dropped",
        "meta_flag_skip",
        "hash_nil_meta_skip",
        "alias_hashtab_as_must",
        // P-A: the `__index` chain guards (the programs `oop_chain_*`)
        // (`hmiss_lsize_skip` is the recorder test's: a rehashed instance still fails the link checks)
        "hmiss_skip",
        "hmiss_next_skip",
        "hmiss_key_skip",
        "index_mt_null_skip",
        "index_tab_typecheck_skip",
        "index_nilnode_skip",
        "chain_end_skip",
        // budget accounting does not change a program's output: only the 9.5 identity sees these
        #[cfg(feature = "t15_oracle")]
        "budget_no_store",
        #[cfg(feature = "t15_oracle")]
        "refund_off_by_one",
        #[cfg(feature = "t15_oracle")]
        "land_pre_mid_swap",
        #[cfg(feature = "t15_oracle")]
        "exit_refund_sign_flipped",
    ];
    let family = |m: &str| -> Vec<Job> {
        // the rolled layout (the writeback) is only produced with `-loop` since P7 peels by default
        let lo = if m == "rolled_no_writeback" {
            "-loop"
        } else {
            ""
        };
        let mut jobs = Vec::new();
        for p in selected(false) {
            jobs.push(
                Job::new(p.name, "always")
                    .opts(lo)
                    .env("RUSTYNAIL_JIT_MUT", m),
            );
            jobs.push(
                Job::new(p.name, "always")
                    .opts(&format!("+exitstorm=3 {lo}"))
                    .env("RUSTYNAIL_JIT_MUT", m),
            );
            jobs.push(
                Job::new(p.name, "always")
                    .budget(17)
                    .opts(lo)
                    .env("RUSTYNAIL_JIT_MUT", m),
            );
        }
        #[cfg(feature = "t15_oracle")]
        for p in ["int_sum", "inline_exit", "float_forloop", "tc_acc"] {
            for b in [None, Some(3), Some(17)] {
                let mut j = Job::new(p, "always").opts(lo).env("RUSTYNAIL_JIT_MUT", m);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
        for p in [
            "collectable_stores",
            "gc_in_loop",
            "alias_arrays",
            "barrier_stress",
            "alloc_ctor_hash",
            "alloc_escape",
        ] {
            jobs.push(
                Job::new(p, "always")
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_JIT_MUT", m),
            );
        }
        jobs
    };
    // the unmutated family passes
    compare(family(""));
    let mut missed = Vec::new();
    let only = std::env::var("TR_CORE_MUTANT").ok();
    for m in MUTANTS {
        if only.as_ref().is_some_and(|o| !m.contains(o.as_str())) {
            continue;
        }
        let r = compare_try(family(m));
        eprintln!(
            "mutant {m}: {}",
            if r.is_ok() { "NOT CAUGHT" } else { "caught" }
        );
        if r.is_ok() {
            missed.push(*m);
        }
    }
    assert!(
        missed.is_empty(),
        "mutants not caught by the live programs: {missed:?}"
    );
}

// ---- P8a: the mutant probe of `tr_mutants.rs` ------------------------------------------------------------------------------

/// A small family of live jobs that passes without a mutant and diverges from the interpreter (or crashes / hangs its
/// child) under the pipeline mutants that corrupt program-visible state (`snap_drop_last`, `snap_prune_dead`,
/// `rolled_no_writeback`, ...; the same families as `mutants_are_caught_by_live_programs`, but driven by the environment:
/// the children inherit `RUSTYNAIL_JIT_MUT`, so `tr_mutants.rs` can run this one test with and without a mutant).
#[test]
fn mutant_probe_live_programs() {
    let mut jobs = Vec::new();
    for p in selected(false) {
        jobs.push(Job::new(p.name, "always"));
        jobs.push(Job::new(p.name, "always").opts("+exitstorm=3"));
        jobs.push(Job::new(p.name, "always").budget(17));
    }
    for p in [
        "collectable_stores",
        "gc_in_loop",
        "alias_arrays",
        "barrier_stress",
        "alloc_ctor_hash",
        "alloc_escape",
    ] {
        jobs.push(Job::new(p, "always").env("RUSTYNAIL_GC_STRESS", "2"));
    }
    compare(jobs);
}

/// A1: the programs that expose a wrong stack tag (an exit or writeback tag store skipped although the slot's type changed) or a side
/// trace's load that was wrongly left unchecked: they match the interpreter in the trace modes that exercise exits, and each installs
/// side traces. Mutants `side_known_unmod_all`, `tagskip_all`, `tagskip_nil`, `tagskip_entry_fail`.
#[test]
fn a1_stack_tag_programs() {
    let mut jobs = Vec::new();
    for p in A1_PROGS {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p.name, trace));
            jobs.push(Job::new(p.name, trace).opts("+verify"));
            jobs.push(Job::new(p.name, trace).opts("+exitstorm=3"));
            jobs.push(Job::new(p.name, trace).budget(17));
        }
        jobs.push(Job::new(p.name, "always").opts("-loop"));
        jobs.push(Job::new(p.name, "always").env("RUSTYNAIL_GC_STRESS", "2"));
    }
    let res = compare(jobs);
    for p in [
        "a1_poly_later_sload",
        "a1_type_change",
        "a1_nested_trips",
        "a1_prelude_known",
    ] {
        let side = res
            .iter()
            .filter(|(j, _)| j.prog == p && j.trace == "always" && j.opts.is_empty())
            .map(|(_, o)| o.stats.side_installed)
            .max()
            .unwrap_or(0);
        assert!(side >= 1, "{p}: no side trace was installed");
    }
}

// ---- S0: allocation sinking (docs/JIT_TRACE.md 6.8) ----------------------------------------------------------------------------------

/// The sinking programs install traces that sink tables (`sink: tables N`), run natively, and give the interpreter's output in
/// every mode: exits that materialise tables (`+exitstorm`, `+verify`, `+randra`), tiny budgets, the rolled layout, the `+wb`
/// writeback, and with sinking off.
#[test]
fn sink_programs_run_on_traces() {
    let mut jobs = Vec::new();
    for p in SINK {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3"));
            jobs.push(Job::new(p, trace).opts("+wb +exitstorm=5 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=3"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("+wb"));
        }
        jobs.push(Job::new(p, "always").opts("-loop -fwd"));
        jobs.push(Job::new(p, "always").opts("-sink"));
    }
    let res = compare(jobs);
    for p in [
        "sink_basic",
        "sink_exit_mid",
        "sink_alias_frames",
        "sink_hooks_getlocal",
    ] {
        let sunk = res
            .iter()
            .filter(|(j, _)| j.prog == p && j.trace == "always" && j.opts == "+verify")
            .map(|(_, o)| o.stats.sunk)
            .max()
            .unwrap_or(0);
        assert!(sunk >= 1, "{p}: no table was sunk");
    }
    for (j, o) in &res {
        if j.opts == "-sink" {
            assert_eq!(o.stats.sunk, 0, "{}: -sink sank a table", j.prog);
        }
    }
}

/// J1-2: the inline materialising exit stub (`sinkstub`): the sinking programs give the interpreter's output with the stub on, in every mode
/// of `sink_programs_run_on_traces` (exit storms make nearly every exit one that materialises), under GC stress, with the emulated trace
/// (`+emurun`: the stub's `CallH` runs the real helper) and with tiny budgets; the stub is really used (`stub-calls` in the sink line), and
/// is not with the knob off. Detector of the mutants `sinkstub_never`, `sinkstub_save_skip`.
#[test]
fn j1_sinkstub_programs() {
    const ON: &str = "sinkmt=1,sinkside=1,sinkstub=1,resink=0";
    let mut jobs = Vec::new();
    for p in SINK {
        for trace in ["always", "on2"] {
            for opts in [
                "+verify",
                "+exitstorm=3",
                "+wb +exitstorm=5 +verify",
                "+exitstorm=7 +verify +randra=3",
                "+exitstorm=3 +emurun",
            ] {
                let mut j = Job::new(p, trace).opts(opts);
                j.limits = ON.into();
                jobs.push(j);
            }
            let mut j = Job::new(p, trace).budget(17);
            j.limits = ON.into();
            jobs.push(j);
        }
        if *p != "sink_count"
            && *p != "sink_count_stopped"
            && *p != "sink_pacing"
            && *p != "sinkroot_pre"
        {
            for stress in ["1", "2"] {
                let mut j = Job::new(p, "always").env("RUSTYNAIL_GC_STRESS", stress);
                j.limits = ON.into();
                jobs.push(j);
            }
        }
        let mut j = Job::new(p, "always").opts("+exitstorm=3");
        j.limits = "sinkmt=1,sinkside=1,sinkstub=0".into();
        jobs.push(j);
        // no side traces: the frameful exits stay on their stubs
        for opts in ["+verify", "+exitstorm=7 +verify +randra=3"] {
            let mut j = Job::new(p, "always").opts(opts);
            j.limits = format!("{ON},maxside=0");
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    let mut used = 0;
    for (j, o) in &res {
        if j.limits.ends_with("sinkstub=0") {
            assert_eq!(
                o.stats.stub_calls, 0,
                "{}: the stub was used with sinkstub=0",
                j.prog
            );
        } else if j.opts == "+verify" && j.trace == "always" && !j.limits.contains("maxside") {
            used += o.stats.stub_calls;
        }
    }
    assert!(
        used >= 50,
        "the inline materialising stub was hardly used ({used} calls)"
    );
    let framed: u64 = res
        .iter()
        .filter(|(j, _)| {
            j.prog == "j1_sinkf" && j.opts == "+verify" && j.limits.contains("maxside")
        })
        .map(|(_, o)| o.stats.stub_frames)
        .sum();
    assert!(
        framed >= 1,
        "the frameful inline materialising stub was never used"
    );
}

/// J1-2: a host allocation that fails inside the helper of the inline stub raises the Lua memory error at the exit's pc, as the handler does
/// (`sink_materialise_alloc_failure_raises_memory_error`): exactly one call fails, the others are exact, whichever allocation fails.
/// Detector of the mutant `sinkstub_err_ignored`.
#[test]
fn j1_sinkstub_alloc_failure_raises_memory_error() {
    let mut jobs = Vec::new();
    for n in 1..=4 {
        for (trace, opts) in [("always", ""), ("on2", ""), ("always", "+emurun")] {
            let mut j = Job::new("sink_mem_error", trace)
                .opts(opts)
                .env("TR_CORE_MATFAULT", &n.to_string());
            j.limits = "sinkstub=1".into();
            jobs.push(j);
        }
    }
    let mut j = Job::new("sink_mem_error", "always")
        .env("TR_CORE_MATFAULT", "3")
        .env("RUSTYNAIL_GC_STRESS", "1");
    j.limits = "sinkstub=1,retf=2".into();
    jobs.push(j);
    // the frameful stub (no side traces: the exits stay on their stubs)
    for n in 1..=4 {
        for (trace, opts) in [("always", ""), ("on2", ""), ("always", "+emurun")] {
            let mut j = Job::new("j1_sinkf_mem_error", trace)
                .opts(opts)
                .env("TR_CORE_MATFAULT", &n.to_string());
            j.limits = "sinkstub=1,maxside=0".into();
            jobs.push(j);
        }
    }
    for (j, o) in run_all(jobs) {
        let tag = format!("{} {} {:?}", j.trace, j.opts, j.env);
        if verbose() {
            eprintln!("{:<20} {tag:<60} {}", j.prog, o.stats.line());
        }
        assert!(o.ok, "{tag}: child failed\n{}\n{}", o.result, o.stderr);
        assert!(
            o.result.contains("true\t1\t") && o.result.contains("not enough memory"),
            "{tag}: {}",
            o.result
        );
        assert!(o.result.contains("STATUS true nil"), "{tag}: {}", o.result);
    }
    for p in ["sink_mem_error", "j1_sinkf_mem_error"] {
        let mut j = Job::new(p, "always");
        j.limits = "sinkstub=1,maxside=0".into();
        let o = run_job(&j);
        assert!(o.result.contains("true\t0\tnil"), "{p}: {}", o.result);
    }
}

/// SINK-F: an exit inside inlined frames that names sunk tables gets a side trace (the frame stub materialises, then continues through the exit
/// cell with the frames virtual): `sinkf_side` / `sinkf_side_mem_error` give the interpreter's output in every mode (exit storms, budgets, GC stress,
/// the emulated trace, the stack-move stress, the stub on and off, `maxside=0` as the control) and side traces really are installed. Detector of
/// the mutant `sunkframe_cell_nomat`.
#[test]
fn sinkf_side_programs() {
    const ON: &str = "sinkmt=1,sinkside=1,sinkstub=1";
    let mut jobs = Vec::new();
    for p in [
        "sinkf_side",
        "sinkf_side_mem_error",
        "j1_sinkf",
        "sink_alias_frames",
    ] {
        for trace in ["always", "on2", "on16"] {
            for opts in [
                "",
                "+verify",
                "+exitstorm=3",
                "+wb +exitstorm=5 +verify",
                "+exitstorm=7 +verify +randra=3",
                "+exitstorm=3 +emurun",
                "-loop -fwd -cse -sink",
            ] {
                let mut j = Job::new(p, trace).opts(opts);
                j.limits = ON.into();
                jobs.push(j);
            }
            let mut j = Job::new(p, trace).budget(17);
            j.limits = ON.into();
            jobs.push(j);
            let mut j = Job::new(p, trace);
            j.limits = "sinkmt=1,sinkside=1,sinkstub=0".into();
            jobs.push(j);
            let mut j = Job::new(p, trace);
            j.limits = format!("{ON},maxside=0");
            jobs.push(j);
        }
        for stress in ["1", "2"] {
            for gm in ["gen", "inc"] {
                let mut j = Job::new(p, "always")
                    .env("RUSTYNAIL_GC_STRESS", stress)
                    .env("TR_CORE_GCMODE", gm);
                j.limits = ON.into();
                jobs.push(j);
            }
        }
        let mut j = Job::new(p, "always").env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = ON.into();
        jobs.push(j);
        // the sink policies on top (a demotion flushes the family from inside the stub's helper: the stub must rebuild its frames, not enter a stale cell)
        for pol in ["sinkroot=1", "sinkroot=2"] {
            for trace in ["always", "on2"] {
                let mut j = Job::new(p, trace);
                j.limits = format!("{ON},{pol}");
                jobs.push(j);
                let mut j = Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2");
                j.limits = format!("{ON},{pol}");
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    let (mut side, mut framed) = (0, 0);
    for (j, o) in &res {
        if j.prog == "sinkf_side" && j.trace == "always" && j.opts == "+verify" && j.limits == ON {
            side += o.stats.side_installed;
            framed += o.stats.stub_frames;
        }
    }
    assert!(side >= 1, "sinkf_side: no side trace was installed");
    assert!(
        framed >= 1,
        "sinkf_side: the frameful materialising stub was never used"
    );
}

/// SINK-F: a host allocation failure in the helper of the frame stub of an exit that HAS a side trace raises the memory error at the exit's pc
/// and leaves the frames rebuilt (`sinkf_side_mem_error`: exactly one call fails, the others are exact).
#[test]
fn sinkf_side_alloc_failure_raises_memory_error() {
    let mut jobs = Vec::new();
    for n in 1..=6 {
        for (trace, opts) in [
            ("always", ""),
            ("on2", ""),
            ("always", "+emurun"),
            ("on16", ""),
        ] {
            let mut j = Job::new("sinkf_side_mem_error", trace)
                .opts(opts)
                .env("TR_CORE_MATFAULT", &n.to_string());
            j.limits = "sinkmt=1,sinkside=1,sinkstub=1".into();
            jobs.push(j);
        }
    }
    for (j, o) in run_all(jobs) {
        let tag = format!("{} {} {:?}", j.trace, j.opts, j.env);
        assert!(o.ok, "{tag}: child failed\n{}\n{}", o.result, o.stderr);
        assert!(
            o.result.contains("true\t1\t") && o.result.contains("not enough memory"),
            "{tag}: {}",
            o.result
        );
    }
    let mut j = Job::new("sinkf_side_mem_error", "always");
    j.limits = "sinkmt=1,sinkside=1,sinkstub=1".into();
    let o = run_job(&j);
    assert!(o.result.contains("true\t0\tnil"), "no fault: {}", o.result);
}

/// SINK-R: the ineffective-root rule is sink-aware (`sinkroot`): the output is the interpreter's with the rule off, global and head-scoped, in
/// every mode, and the root that the rule used to flush and blacklist is re-recorded without sinking instead (fewer blacklisted heads, fewer sunk
/// tables). Detector of the mutants `sinkroot_never`, `sink_demote_ignored`.
#[test]
fn sinkroot_programs() {
    // (the shipped process defaults of the recorder that make the producer / consumer closures traceable; `second=0`: the shipped second chance
    // of a blacklisted head would also keep the head of the `sinkroot=0` run out of the blacklist, which is what this test counts)
    const BASE: &str =
        "recnat=1,recany=1,loopany=1,loopanymax=4,second=0,sinkside=0,fretry=0,fnineff=0";
    let mut jobs = Vec::new();
    for p in ["sinkroot_pre", "sinkf_side"] {
        for sr in ["sinkroot=0", "sinkroot=1", "sinkroot=2"] {
            for trace in ["always", "on2"] {
                for opts in ["", "+verify", "+exitstorm=7 +verify +randra=3"] {
                    let mut j = Job::new(p, trace).opts(opts);
                    j.limits = format!("{BASE},sinkmt=1,sinkside=1,sinkstub=1,{sr}");
                    jobs.push(j);
                }
            }
            let mut j = Job::new(p, "always");
            j.limits = format!("{BASE},{sr}");
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    let pick = |sr: &str| {
        let l = format!("{BASE},{sr}");
        res.iter()
            .find(|(j, _)| {
                j.prog == "sinkroot_pre"
                    && j.trace == "always"
                    && j.opts.is_empty()
                    && j.limits == l
            })
            .unwrap()
            .1
            .stats
            .clone()
    };
    let off = pick("sinkroot=0");
    assert!(
        off.ineffective >= 1,
        "the program does not reach the ineffective-root rule: {}",
        off.line()
    );
    for sr in ["sinkroot=1", "sinkroot=2"] {
        let on = pick(sr);
        assert!(
            off.blacklisted > on.blacklisted,
            "{sr}: the rule did not keep a head from the blacklist: {} vs {}",
            on.line(),
            off.line()
        );
        // the demoted shape is not sunk by the recording that follows (`sink::is_demoted`, mutant `sink_demote_ignored`)
        assert!(
            off.sunk > on.sunk,
            "{sr}: the re-recorded root sinks the demoted shape again: {} vs {}",
            on.line(),
            off.line()
        );
    }
}

/// GC stress 1 and 2 (every allocation / safepoint steps the collector) and the collector verifier on the small programs.
#[test]
fn sink_programs_under_gc_stress() {
    let mut jobs = Vec::new();
    for p in SINK {
        if *p == "sink_count"
            || *p == "sink_count_stopped"
            || *p == "sink_pacing"
            || *p == "sinkroot_pre"
        {
            continue; // not small
        }
        for stress in ["1", "2"] {
            jobs.push(Job::new(p, "always").env("RUSTYNAIL_GC_STRESS", stress));
            jobs.push(
                Job::new(p, "on2")
                    .opts("+verify")
                    .env("RUSTYNAIL_GC_STRESS", stress),
            );
        }
        jobs.push(
            Job::new(p, "always")
                .env("RUSTYNAIL_GC_STRESS", "2")
                .env("RUSTYNAIL_GC_VERIFY", "1"),
        );
    }
    compare(jobs);
}

/// Section 116.2 / 116.3 (`recq`, `gcdefer`, both default 0): the allocation programs of `SINK` and `s116_farr` with the recording
/// quarantine (tables and closures the collector frees during a recording stay allocated until it ends) under GC stress 1 and 2 (a
/// collection inside most recordings), with `GC_VERIFY`, and with the deferred collector step (trace allocations never leave for the
/// collector; the poll exit at the loop head steps it and resumes). Differential against the interpreter.
#[test]
fn s116_gc_knobs_programs() {
    let mut jobs = Vec::new();
    for p in SINK.iter().copied().chain(["s116_farr"]) {
        if p == "sink_count"
            || p == "sink_count_stopped"
            || p == "sink_pacing"
            || p == "sinkroot_pre"
        {
            continue; // not small
        }
        for stress in ["1", "2"] {
            jobs.push(
                Job::new(p, "always")
                    .limits_s("recq=1")
                    .env("RUSTYNAIL_GC_STRESS", stress),
            );
        }
        jobs.push(
            Job::new(p, "on2")
                .opts("+verify")
                .limits_s("recq=1")
                .env("RUSTYNAIL_GC_STRESS", "2")
                .env("RUSTYNAIL_GC_VERIFY", "1"),
        );
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).limits_s("gcdefer=1,recq=1"));
            jobs.push(Job::new(p, trace).opts("+verify").limits_s("gcdefer=1"));
        }
    }
    compare(jobs);
}

/// Section 122B.1 (`gcdefer` bits 0..4, `recq`: on in a process, struct defaults 0): the allocation programs of `SINK`, `s116_farr` and
/// `s122b_gcphase` with the collector's steps taken at the loop-head poll and the trace resumed behind it, shape guards' zero-id exits resumed
/// at their key compares, the kept stack / `CallInfo` room and the closures of traces as roots; each bit alone and all, in the trace modes,
/// with `+verify`, the exit storm and GC stress 2 (the stress modes keep the old exits). Differential against the interpreter.
#[test]
fn s122b_gc_formation_programs() {
    let mut jobs = Vec::new();
    for p in SINK.iter().copied().chain(["s116_farr", "s122b_gcphase"]) {
        if p == "sink_count"
            || p == "sink_count_stopped"
            || p == "sink_pacing"
            || p == "sinkroot_pre"
        {
            continue; // not small
        }
        for l in [
            "recq=1,gcdefer=31,uvk=3",
            "gcdefer=5",
            "gcdefer=4",
            "gcdefer=17,uvk=3",
            "gcdefer=9",
        ] {
            for trace in ["always", "on2"] {
                jobs.push(Job::new(p, trace).limits_s(l));
            }
        }
        jobs.push(
            Job::new(p, "on2")
                .opts("+verify")
                .limits_s("recq=1,gcdefer=31,uvk=3"),
        );
        jobs.push(
            Job::new(p, "always")
                .opts("+exitstorm=2")
                .limits_s("recq=1,gcdefer=31,uvk=3"),
        );
        jobs.push(
            Job::new(p, "always")
                .limits_s("recq=1,gcdefer=31,uvk=3")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    compare(jobs);
}

/// Section 122B.1: the mechanisms of `gcdefer` bits 2 and 4 are used by `s122b_gcphase` (a collector step resumes a trace behind its poll, a
/// shape guard's zero-id exit resumes at the key compares, traces hold closures as roots), and not without the bits (`uvk=3`: the harness runs the
/// program inside a function, so its closures are not made by a main chunk, which `uvk` bit 3 asks for).
#[test]
fn s122b_gcfix_counters() {
    let outs = compare(vec![
        Job::new("s122b_gcphase", "on2").limits_s("recq=1,gcdefer=31,uvk=3"),
        Job::new("s122b_gcphase", "on2").limits_s("recq=1,gcdefer=3,uvk=3"),
    ]);
    let on = &outs[0].1.stats.gcfix;
    let off = &outs[1].1.stats.gcfix;
    assert!(on[0] > 0, "no poll resumed its trace: {on:?}");
    assert!(on[1] > 0, "no shape fill resumed its trace: {on:?}");
    assert!(on[2] > 0, "no closure was made a root: {on:?}");
    assert_eq!(
        *off,
        [0, 0, 0],
        "resumes or roots without the bits: {off:?}"
    );
}

/// TR29.3: a host allocation that fails while an exit materialises sunk tables raises the Lua memory error at the exit's landing
/// pc (no panic, the frame is consistent): exactly one call of the program fails with "not enough memory", the others are exact,
/// whichever allocation (the table, its resize, the first or the second field) fails.
#[test]
fn sink_materialise_alloc_failure_raises_memory_error() {
    let mut jobs = Vec::new();
    for n in 1..=4 {
        for trace in ["always", "on2"] {
            jobs.push(Job::new("sink_mem_error", trace).env("TR_CORE_MATFAULT", &n.to_string()));
        }
    }
    // (`retf=2`: the shape of the allocations with GC stress 1 is the one of the pre-RETF default: the third materialisation does not exist with side RETF recording)
    jobs.push(
        Job::new("sink_mem_error", "always")
            .env("TR_CORE_MATFAULT", "3")
            .env("RUSTYNAIL_GC_STRESS", "1")
            .limits_s("retf=2"),
    );
    // F6: `+emurun` (the exit handler runs inside the emulated trace) returns `JitExit::Error` to the interpreter like the machine code
    for n in 1..=4 {
        jobs.push(
            Job::new("sink_mem_error", "always")
                .opts("+emurun")
                .env("TR_CORE_MATFAULT", &n.to_string()),
        );
    }
    // K3b: `sinkstub=0` routes the materialisation through the exit handler (`exit.rs`, mutant `sink_mem_error_dropped`); the shipped inline stub calls `jit_tr_mat`
    for n in 1..=4 {
        jobs.push(
            Job::new("sink_mem_error", "always")
                .env("TR_CORE_MATFAULT", &n.to_string())
                .limits_s("sinkstub=0"),
        );
    }
    for (j, o) in run_all(jobs) {
        let tag = format!("{} {:?}", j.trace, j.env);
        assert!(o.ok, "{tag}: child failed\n{}\n{}", o.result, o.stderr);
        assert!(
            o.result.contains("true\t1\t") && o.result.contains("not enough memory"),
            "{tag}: {}",
            o.result
        );
        assert!(o.result.contains("STATUS true nil"), "{tag}: {}", o.result);
    }
    // and no failure without the injection
    let o = run_job(&Job::new("sink_mem_error", "always"));
    assert!(o.result.contains("true\t0\tnil"), "{}", o.result);
}

/// With the collector stopped the byte count after a sinking loop equals the interpreter's (virtual bytes are charged like
/// real allocations, and a materialised table moves from virtual to real), generational and incremental.
#[test]
fn sink_byte_count_matches_the_interpreter() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(Job::new("sink_count_stopped", trace));
        jobs.push(Job::new("sink_count_stopped", trace).opts("+exitstorm=3"));
        jobs.push(Job::new("sink_count_stopped", trace).opts("+wb"));
    }
    compare(jobs);
}

/// The P-B programs.
const PB: &[&str] = &["lib_str", "lib_tab", "str_concat", "str_temporaries"];

/// The library-call intrinsics install and run traces, in `always` and `on2`, with the lockstep, with every guard failing now and then
/// and with small budgets: the same results as the interpreter.
#[test]
fn pb_programs_run_on_traces() {
    let mut jobs = Vec::new();
    for p in PB {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=3"));
            jobs.push(Job::new(p, trace).budget(17));
        }
        jobs.push(Job::new(p, "always").opts("-loop -fwd"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// GC stress 1 / 2 over the P-B programs, in both collector modes.
#[test]
fn pb_programs_under_gc_stress() {
    let mut jobs = Vec::new();
    for p in PB {
        for stress in ["1", "2"] {
            jobs.push(Job::new(p, "always").env("RUSTYNAIL_GC_STRESS", stress));
            for mode in ["gen", "inc"] {
                jobs.push(
                    Job::new(p, "always")
                        .env("RUSTYNAIL_GC_STRESS", stress)
                        .env("TR_CORE_GCMODE", mode),
                );
            }
        }
    }
    compare(jobs);
}

/// The exit-storm rule: allocation exits that follow each other within a few instructions, 64 times in a row, give the loop back;
/// exits far apart (or the budget word going up: a refill) restart the count.
#[test]
fn pb_alloc_storm_gives_the_loop_back() {
    use rn_jit::tr::cache::{storm_step, STORM_INSNS, STORM_STREAK};
    let mut e = (1_000_000i32, 0u32);
    let mut b = 1_000_000i32;
    let mut fired = 0;
    for _ in 0..STORM_STREAK * 2 {
        b -= 13; // one iteration of 13 instructions between two exits
        if storm_step(&mut e, b) {
            fired += 1;
        }
    }
    assert_eq!(fired, 2, "a storm fires every {STORM_STREAK} exits");
    // sparse exits never fire
    let mut e = (1_000_000i32, 0u32);
    for k in 1..=STORM_STREAK * 3 {
        assert!(!storm_step(
            &mut e,
            1_000_000 - k as i32 * (STORM_INSNS as i32 + 1)
        ));
    }
    // a refill of the budget (the word goes up) restarts the streak
    let mut e = (1_000_000i32, 0u32);
    let mut b = 1_000_000i32;
    for k in 0..STORM_STREAK * 2 {
        b -= 13;
        if k % 10 == 9 {
            b += 5000;
        }
        assert!(!storm_step(&mut e, b));
    }
}

// ---- N5: string loads that do not specialise on the short / long variant, and the ping-pong rule -----------------------------------

/// The programs that read strings of both variants (and callees / numbers of mixed variants) from tables run natively with the
/// interpreter's output in every mode (exit storms, `+verify`, random register allocation, GC stress, small budgets, the pass off).
/// Detector of the mutant `relaxstr_any_use` (the "some string" guard is applied where a consumer needs the variant: `#s` of a long
/// string reads the short string's length byte).
#[test]
fn string_variant_programs_run_on_traces() {
    let mut jobs = Vec::new();
    for p in ["n5_str_variants", "n5_callee_variants"] {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).opts("-relaxstr"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "n5_str_variants" && j.trace == "always" && j.opts == "+verify" {
            assert!(
                o.stats.installed >= 1,
                "{}: no trace installed: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// The cliff shape of `bench/lj/cliff_mixed_strings.lua`: no root is flushed as ineffective (the strings of the `unused` loop are
/// never observed; the `len` loop ping-pongs with its side traces while completing iterations between the hops).
#[test]
fn mixed_string_loops_are_not_flushed_as_ineffective() {
    let res = compare(vec![
        Job::new("n5_cliff_shape", "always"),
        Job::new("n5_cliff_shape", "on"),
        Job::new("n5_cliff_shape", "always").opts("-relaxstr"),
        // K3a: the strict exit bound below is the one of the pass without `hdrlib` / `typesides`; with both shipped the `len` loop takes a side-trace
        // hop (counted as an exit) on its 2 of 8 variant loads and the loops complete in the same number of iterations
        Job::new("n5_cliff_shape", "always").limits_s("hdrlib=0,typesides=0,hdrbar=25"),
        Job::new("n5_cliff_shape", "on").limits_s("hdrlib=0,typesides=0,hdrbar=25"),
    ]);
    for (j, o) in &res {
        assert_eq!(
            o.stats.ineffective,
            0,
            "{} {} {}: flushed as ineffective: {}",
            j.prog,
            j.trace,
            j.opts,
            o.stats.line()
        );
        assert!(
            o.stats.installed >= 1,
            "{} {}: {}",
            j.prog,
            j.trace,
            o.stats.line()
        );
        if j.opts.is_empty() {
            // the string of the `unused` and `vararg` loops is only a snapshot value: no trace exit at all (without the pass these
            // loops leave their trace on every other iteration: ~25000 exits)
            let bound = if j.limits.is_empty() { 20000 } else { 1000 };
            assert!(
                o.stats.exits < bound,
                "{} {} [{}]: {}",
                j.prog,
                j.trace,
                j.limits,
                o.stats.line()
            );
        }
    }
}

// ---- N1: upvalues that point into the root frame are recorded as register accesses -------------------------------------------

/// Closures that capture locals of the loop's own frame (read-only, read-write, shared, nested, closed by an exit, vararg frames,
/// coroutines, pcall) record and run natively (the old `UpvalAlias` abort is gone) with the interpreter's output in every mode.
/// Detector of the mutants `uvslot_guard_skip` (another closure of the proto has its upvalue elsewhere), `uvslot_off_by_one`
/// (the guard names the wrong slot), `uvslot_as_cell` (the access stays a memory access behind the SSA slot values) and
/// `uvslot_store_skip` (a store through the upvalue is lost).
#[test]
fn upvalue_slot_alias_programs() {
    let mut jobs = Vec::new();
    for p in ["n1_alias_basic", "n1_alias_frames"] {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).opts("-fwd -cse -sink"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "n1_alias_basic" && j.trace == "always" && j.opts == "+verify" {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

// ---- N6: guard-free hash lookup for dynamic short-string keys (HREFV) -------------------------------------------------------------

// ---- N7: ipairs(t) / pairs(t) calls, TFORPREP and the end of a traversal in traces ---------------------------------------

/// The N7 programs (`ipairs(t)` / `pairs(t)` inside traced loops; metatables, shadowing, non-tables, results; coroutines, closures,
/// closing values, deep nests): the same output as the interpreter in every mode (verify, exit storms, register eviction, emulator, GC
/// stress 2, without the loop optimiser / forwarding / CSE / sinking, small budgets, recording switched off). Detector of the mutants
/// `gfor_pairs_meta_skip` (`__pairs` appearing in the middle of the loop), `gfor_wrong_iterator`, `gfor_result_count`,
/// `gfor_ipairs_start_one`, `gfor_end_meta_skip` (`__index` appearing), `gfor_end_guard_skip` (an element that is not nil), `gfor_end_always`
/// and `tforprep_no_swap`.
#[test]
fn gfor_programs() {
    let mut jobs = Vec::new();
    for p in [
        "n7_gfor_nest",
        "n7_gfor_meta",
        "n7_gfor_misc",
        "n7_nest_hot",
    ] {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).opts("-fwd -cse -loop -sink"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "n7_gfor_nest"
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits.is_empty()
        {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// The array limit of 5.4 under traces (`tests/vm/tables_24_alimit_jit_ops.lua`: random `ipairs` loops that end inside the array, appends, `#t`
/// of tables with holes): the interpreter's output and, in lockstep, the interpreter's `alimit` of every table (also runs on 5.5).
#[test]
fn alimit_ops_program() {
    let prog = format!(
        "@{}/../../tests/vm/tables_24_alimit_jit_ops.lua",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(Job::new(&prog, trace).opts("+verify"));
        jobs.push(Job::new(&prog, trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new(&prog, trace).opts("+exitstorm=7 +verify +randra=5"));
        jobs.push(Job::new(&prog, trace).env("RUSTYNAIL_GC_STRESS", "2"));
        // (the emulator's model `#t` is the first border: the program's tables with holes need 5.4's `ATOUCH` rules, which it has)
        if cfg!(rustynail_lua54) {
            jobs.push(Job::new(&prog, trace).opts("+emurun +verify"));
        }
    }
    // (5.5 picks a border in the hash part at random, from the string-hash seed: the same one for every job and the interpreter)
    compare(jobs.into_iter().map(|j| j.seed(0)).collect());
}

/// N3 stage 1: metamethods that are Lua closures (`__add` ... `__concat`, `__unm`, `__len`) are called from traces as inlined frames.
/// The programs run with the interpreter's output in every mode (verify, exit storms, register eviction, emulator, GC stress 2, without
/// the loop optimiser / forwarding, small budgets). Detector of the mutants `mm_flag_skip`, `mm_ctx_off`, `mm_ncalls_skip`
/// (exits inside the metamethod body: errors, yields), `mm_follower_free`, `mm_result_skip`, `mm_result_slot_off`, `mm_mt_null_skip`,
/// `mm_tm_typecheck_skip`, `mm_callee_guard_skip`, `mm_num_mt_skip`, `mm_absent_skip` and `mm_ccalls_skip`.
#[test]
fn mm_programs() {
    let mut jobs = Vec::new();
    for p in [
        "n3_mm_arith",
        "n3_mm_swap",
        "n3_mm_nummt_late",
        "n3_mm_err",
        "n3_mm_exit",
        "n3_mm_depth",
        "n3_mm_cmp",
        "n3_mm_idx",
        "n3_mm_idx2",
        "nn_tail_call",
        "nn_idx_chain",
    ] {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).opts("-fwd -cse -loop -sink"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "n3_mm_arith"
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits.is_empty()
        {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
        if (j.prog == "nn_tail_call" || j.prog == "nn_idx_chain")
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits.is_empty()
        {
            // BUNDLE-N: a `TAILCALL` of a table with `__call` / into a vararg callee, an `__index` function behind a table chain and
            // `rawget(t, "str")` record: traces install, and no recording ends `Diverge` / `Frame` (a frame the interpreter does not run in place)
            assert!(
                o.stats.installed >= 1 && o.stats.entered >= 1,
                "{}: {}",
                j.prog,
                o.stats.line()
            );
            assert!(
                !o.stats.aborts.contains_key("Frame") && !o.stats.aborts.contains_key("Diverge"),
                "{}: {}",
                j.prog,
                o.stats.line()
            );
        }
        if j.prog == "n3_mm_cmp"
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits.is_empty()
        {
            // (a comparison whose recorded successor is not the interpreter's -- the wrong condition -- aborts the recording `Frame`)
            assert!(o.stats.installed >= 6, "{}: {}", j.prog, o.stats.line());
            assert!(
                !o.stats.aborts.contains_key("Frame") && !o.stats.aborts.contains_key("Diverge"),
                "{}: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// BUNDLE-S: `loopany` with its guard (`loopanymax`): the program `s_loopany` (a callee `while true` of pseudo-random trip count, one of constant
/// trip count, a `repeat`) agrees with the interpreter in every mode; the unguarded unrolling needs more side traces than the guarded one (the
/// guard flushes the family after `loopanymax` side attempts inside callee frames and blocks the loops), and `loopany=0` records no unrolled loop.
/// Mutant `loopany_guard_never`.
#[test]
fn s_loopany_guard_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "loopany=0",
            "loopany=1,loopanymax=4",
            "loopany=1,loopanymax=2",
            "loopany=1,loopanymax=100000",
        ] {
            jobs.push(Job::new("s_loopany", trace).opts("+verify").limits_s(lim));
        }
        jobs.push(
            Job::new("s_loopany", trace)
                .opts("+exitstorm=3 +verify")
                .limits_s("loopany=1,loopanymax=4"),
        );
        jobs.push(
            Job::new("s_loopany", trace)
                .budget(17)
                .limits_s("loopany=1,loopanymax=4"),
        );
        jobs.push(
            Job::new("s_loopany", trace)
                .env("RUSTYNAIL_GC_STRESS", "2")
                .limits_s("loopany=1,loopanymax=4"),
        );
        jobs.push(
            Job::new("s_loopany", trace)
                .opts("+emurun +verify")
                .limits_s("loopany=1,loopanymax=4"),
        );
    }
    jobs.push(Job::new("s_loopany", "t1"));
    let res = compare(jobs);
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "s_loopany"
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let (off, guard, wide) = (
            find(trace, "loopany=0"),
            find(trace, "loopany=1,loopanymax=4"),
            find(trace, "loopany=1,loopanymax=100000"),
        );
        eprintln!(
            "s_loopany [{trace}] off: {} | guard: {} | unguarded: {}",
            off.line(),
            guard.line(),
            wide.line()
        );
        assert!(
            wide.side_installed > guard.side_installed,
            "[{trace}] the guard stops the side traces of the unrolled loop: {} vs {}",
            guard.line(),
            wide.line()
        );
    }
}

/// BUNDLE-P: `laprune`. `s_laprune` is the shape of awfy/cd (a root that unrolls no callee loop, side traces that unroll a data-dependent `while`): the guard
/// blocks the loop and flushes only the unrolling side traces, the root survives (no `Ineffective` flush, no family flush), and one of the pruned side traces is
/// the trace whose own exit raised the guard (flushed under its exit handler). `s_loopany` is the other shape (the root unrolled, the `heapsort` case): the whole
/// family is flushed, nothing pruned. Same output as the interpreter in every mode (also with the guard tight, GC stress, emulator). Mutants
/// `laprune_flushes_root`, `laprune_never_flushes_sides`.
#[test]
fn p_laprune_programs() {
    let mut jobs = Vec::new();
    for p in ["s_laprune", "s_loopany"] {
        for trace in ["always", "on2"] {
            for lim in [
                "loopany=0,nilstore=1,siderooms=1,retf=2",
                "laprune=0,loopany=1,nilstore=1,siderooms=1,loopanymax=4,retf=2",
                "laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=4,retf=2",
                "laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=1,retf=2",
                "laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=2,retf=2",
                "laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=3,retf=2",
                "laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=100000,retf=2",
            ] {
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s("laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=4,retf=2"),
            );
            jobs.push(
                Job::new(p, trace)
                    .budget(17)
                    .limits_s("laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=4,retf=2"),
            );
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s("laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=4,retf=2"),
            );
            jobs.push(
                Job::new(p, trace)
                    .opts("+emurun +verify")
                    .limits_s("laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=4,retf=2"),
            );
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    let find = |p: &str, trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == p
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let (off, on) = (
            find(
                "s_laprune",
                trace,
                "laprune=0,loopany=1,nilstore=1,siderooms=1,loopanymax=4,retf=2",
            ),
            find(
                "s_laprune",
                trace,
                "laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=4,retf=2",
            ),
        );
        eprintln!(
            "s_laprune [{trace}] laprune=0: {} guard {}/{}/{}/{} | laprune=1: {} guard {}/{}/{}/{}",
            off.line(),
            off.la_fired,
            off.la_family,
            off.la_pruned,
            off.la_self,
            on.line(),
            on.la_fired,
            on.la_family,
            on.la_pruned,
            on.la_self
        );
        assert!(
            on.la_fired >= 1 && on.la_pruned >= 1,
            "[{trace}] the guard fires and prunes side traces: {}",
            on.line()
        );
        assert_eq!(
            on.la_family,
            0,
            "[{trace}] the root unrolled nothing: no family flush: {}",
            on.line()
        );
        assert_eq!(
            on.ineffective,
            0,
            "[{trace}] the root is not flushed: {}",
            on.line()
        );
        assert!(
            on.la_self >= 1,
            "[{trace}] a pruned side trace raised the guard from its own exit: {}",
            on.line()
        );
        assert!(
            off.la_fired >= 1 && off.la_family >= 1 && off.la_pruned == 0 && off.ineffective >= 1,
            "[{trace}] laprune=0 flushes the family: {}",
            off.line()
        );
        // exits stay bounded: not more than twice those of `loopany=0` (no unrolled loop at all), and about one per entry
        let none = find(
            "s_laprune",
            trace,
            "loopany=0,nilstore=1,siderooms=1,retf=2",
        );
        assert!(
            on.exits <= 2 * none.exits && on.exits <= 3 * on.entered,
            "[{trace}] exits stay bounded: {} (entered {}) vs loopany=0 {}",
            on.exits,
            on.entered,
            none.exits
        );
        // the heapsort shape: the root itself unrolled the callee loop, the whole family goes
        let h = find(
            "s_loopany",
            trace,
            "laprune=1,loopany=1,nilstore=1,siderooms=1,loopanymax=4,retf=2",
        );
        assert!(
            h.la_fired >= 1 && h.la_family >= 1 && h.la_pruned == 0,
            "[{trace}] s_loopany: {}",
            h.line()
        );
    }
}

/// C36: `cispare`. `c36_ci` runs a leaf with an inlined `math.floor` (tier 1 `t1inline` bit 1, so no real call ever extends the `CallInfo` chain) in fresh
/// coroutines: every entry of the leaf's loop trace fails its spare-`CallInfo` check (TR6b). With `cispare=0` the entry-failure rule flushes the root
/// (`rerecord` >= 1); with `cispare=1` the handler allocates the node, restarts the failure account and the trace is never flushed. Same output as the
/// interpreter in every mode. Mutants `cispare_never`, `cispare_flush_anyway` (the second repairs and flushes anyway: `rerecord` stays >= 1).
#[test]
fn c36_cispare_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "t1inline=1023,cispare=0",
            "t1inline=1023,cispare=1",
            "t1inline=1023,cispare=3",
        ] {
            jobs.push(Job::new("c36_ci", trace).opts("+verify").limits_s(lim));
            jobs.push(
                Job::new("c36_ci", trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new("c36_ci", trace).budget(17).limits_s(lim));
            jobs.push(
                Job::new("c36_ci", trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
            jobs.push(
                Job::new("c36_ci", trace)
                    .opts("+emurun +verify")
                    .limits_s(lim),
            );
        }
        jobs.push(
            Job::new("c36_ci", trace)
                .opts("+verify")
                .limits_s("t1inline=1021,cispare=0"),
        );
    }
    jobs.push(Job::new("c36_ci", "t1"));
    let res = compare(jobs);
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "c36_ci"
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let (off, on, inplace) = (
            find(trace, "t1inline=1023,cispare=0"),
            find(trace, "t1inline=1023,cispare=1"),
            find(trace, "t1inline=1023,cispare=3"),
        );
        eprintln!(
            "c36_ci [{trace}] cispare=0: {} | cispare=1: {} repaired {}",
            off.line(),
            on.line(),
            on.ci_repaired
        );
        assert_eq!(
            off.ci_repaired + off.ci_root_repaired,
            0,
            "[{trace}] knob off repairs nothing"
        );
        assert!(
            on.ci_repaired >= 1 && on.ci_root_repaired == 0,
            "[{trace}] the chain is extended by the persistent-failure rule (cispare=1): {}",
            on.line()
        );
        // K4: the chain is extended at the entry itself (no entry fails, so the persistent-failure repair never runs); without the in-place repair
        // (mutant `rootci_never`) the failures book up and the old repair takes over
        assert!(
            inplace.ci_root_repaired >= 1 && inplace.ci_repaired == 0 && inplace.rerecord == 0,
            "[{trace}] the chain is extended at the entry: {}",
            inplace.line()
        );
        assert!(
            off.rerecord >= 1,
            "[{trace}] without cispare the entry-failure rule flushes the root: {}",
            off.line()
        );
        assert_eq!(
            on.rerecord,
            0,
            "[{trace}] with cispare the trace stays: {}",
            on.line()
        );
    }
}

/// CP2: frameless side traces run without their own entry room checks when the parent's checks cover what they need (`ir.extent` / `depth` within the
/// parent's), and keep them when they need more. `cp2_side_room`: a rare branch that inlines a 60-register callee, with the stack shrunk between short
/// runs. Mutant `side_nroom_skip` (no check even when more is needed).
#[test]
fn cp2_side_room_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(Job::new("cp2_side_room", trace).opts("+verify"));
        jobs.push(Job::new("cp2_side_room", trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new("cp2_side_room", trace).budget(17));
        jobs.push(Job::new("cp2_side_room", trace).env("RUSTYNAIL_GC_STRESS", "2"));
        jobs.push(Job::new("cp2_side_room", trace).opts("+emurun +verify"));
        jobs.push(Job::new("cp2_side_room_coro", trace));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        // 200 fresh coroutines: the side trace's entry check fails once in each and that entry falls to tier 1 (about 2680 trace entries; a
        // trace without the check, `side_nroom_skip`, is entered 200 times more)
        if j.prog == "cp2_side_room_coro" {
            assert!(
                (1..2780).contains(&o.stats.entered),
                "[{}] the kept entry check fails in fresh coroutines: {}",
                j.trace,
                o.stats.line()
            );
        }
        if j.opts == "+verify" {
            assert!(
                o.stats.side_installed >= 1,
                "[{}] the rare branch gets a side trace: {}",
                j.trace,
                o.stats.line()
            );
        }
    }
}

/// CP1: the TR6b check of a natively entered frame repairs a missing spare `CallInfo` in place. `cp1_leaf` walks a tree whose leaves (a frame that never
/// calls) sit at the deepest call depth, where no flat call has made the successor node: before CP1 every leaf fell to tier 1 at the inner entry
/// (`rec_fail`). Same output in every mode; the repair counter is >= 1. Mutants `recci_never` (no repair: counter 0), `recci_short` (one node too few: the
/// next native push uses a null `next`).
#[test]
fn cp1_leaf_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        // (the repair counter is asserted on the eager family the program was written for: with E4 `lazyloop` its prototype, a recursion with a
        // loop, may be lazy-aware, whose chain is repaired by the leave; the outputs are compared in both)
        jobs.push(
            Job::new("cp1_leaf", trace)
                .opts("+verify")
                .limits_s("lazyloop=0"),
        );
        jobs.push(Job::new("cp1_leaf", trace).opts("+verify"));
        jobs.push(Job::new("cp1_leaf", trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new("cp1_leaf", trace).budget(17));
        jobs.push(Job::new("cp1_leaf", trace).env("RUSTYNAIL_GC_STRESS", "2"));
        jobs.push(Job::new("cp1_leaf", trace).opts("+emurun +verify"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.opts == "+verify" && j.limits == "lazyloop=0" {
            assert!(
                o.stats.rec_ci_added >= 1,
                "[{}] the spare node is made in place: {}",
                j.trace,
                o.stats.line()
            );
        }
    }
}

/// CP1 on a lazy chain (`lazyci=1`, a loop-free recursion): the repair extends the list behind the running frame (`thread.ci` is stale). Same output in
/// every mode, the repair counter is >= 1; `recci_never` / `recci_short` are caught by the counter / the output.
#[test]
fn cp1_lazy_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(
            Job::new("cp1_lazy", trace)
                .opts("+verify")
                .limits_s("lazyci=1"),
        );
        jobs.push(
            Job::new("cp1_lazy", trace)
                .opts("+exitstorm=3 +verify")
                .limits_s("lazyci=1"),
        );
        jobs.push(Job::new("cp1_lazy", trace).budget(17).limits_s("lazyci=1"));
        jobs.push(
            Job::new("cp1_lazy", trace)
                .env("RUSTYNAIL_GC_STRESS", "2")
                .limits_s("lazyci=1"),
        );
        jobs.push(
            Job::new("cp1_lazy", trace)
                .opts("+emurun +verify")
                .limits_s("lazyci=1"),
        );
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.opts == "+verify" {
            assert!(
                o.stats.rec_ci_added >= 1,
                "[{}] the spare node is made in place: {}",
                j.trace,
                o.stats.line()
            );
        }
    }
}

/// C36: `domtop`. `c36_dom` records its loop root on the rare branch (the first recorded iteration takes it, later only 1 in 8 does): about 94 % of the entries hop
/// through one side trace. With `domtop=0` the root stays on the rare path; with `domtop=75,domn=2000` it is re-recorded exactly once (`dom_flushes` == 1, no
/// penalty: no `rerecord`/`ineffective` counted) and the exits fall (`always`; in `on2` the root is on the dominant path already). Same output as the interpreter in every mode. Mutants `dom_never`, `dom_repeats`.
#[test]
fn c36_dom_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "ineffcover=1,domtop=0",
            "ineffcover=1,domtop=75,domn=2000",
            "ineffcover=1,domtop=75,domn=2000000",
        ] {
            jobs.push(Job::new("c36_dom", trace).opts("+verify").limits_s(lim));
            jobs.push(
                Job::new("c36_dom", trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new("c36_dom", trace).budget(17).limits_s(lim));
            jobs.push(
                Job::new("c36_dom", trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
            jobs.push(
                Job::new("c36_dom", trace)
                    .opts("+emurun +verify")
                    .limits_s(lim),
            );
        }
    }
    jobs.push(Job::new("c36_dom", "t1"));
    let res = compare(jobs);
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "c36_dom"
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let (off, on, big) = (
            find(trace, "ineffcover=1,domtop=0"),
            find(trace, "ineffcover=1,domtop=75,domn=2000"),
            find(trace, "ineffcover=1,domtop=75,domn=2000000"),
        );
        eprintln!(
            "c36_dom [{trace}] domtop=0: {} | domtop=75: {} dom {} | domn huge: {} dom {}",
            off.line(),
            on.line(),
            on.dom_flushes,
            big.line(),
            big.dom_flushes
        );
        assert_eq!(off.dom_flushes, 0, "[{trace}] knob off");
        assert_eq!(big.dom_flushes, 0, "[{trace}] too few entries for the rule");
        if trace != "always" {
            // (the `on2` start gate records another iteration: the root is on the dominant path already; only the output is compared)
            continue;
        }
        assert_eq!(
            on.dom_flushes,
            1,
            "[{trace}] the root is re-recorded exactly once: {}",
            on.line()
        );
        assert_eq!(
            (on.rerecord, on.ineffective),
            (off.rerecord, off.ineffective),
            "[{trace}] no penalty account is touched"
        );
        assert!(
            on.exits * 3 < off.exits,
            "[{trace}] the re-recorded root takes the dominant path: exits {} vs {}",
            on.exits,
            off.exits
        );
    }
}

/// (K3a: the 12-callee chain is re-ordered with `chaindepth=0` and the old cap `maxside=64` (the chain-no-rebase mutant needs room for the repeated re-orders); under the shipped `chaindepth=4` the chain stops growing at 4 links and is never re-ordered, the `wide` job is that shipped-config control.)
/// P3 `chainre`: a megamorphic dispatch whose distribution changes mid-run (`p3_chain`: 12 callees, warm-up in order, then 9..12 hot, then 1..4 hot). With `chainre=0` no
/// chain is touched; with `chainre=95,chainn=1000` chains are re-ordered (`chain_flushes` >= 1, at most the family bound) and the run takes fewer exits through
/// pass-through links. `p3_uniform` (16 callees used uniformly: the first link passes 94 % of its entries) must NOT fire, however often the chain is checked
/// (`chain_checks` >= 2: the check is periodic). Same output as the interpreter in every mode (verify lockstep, exit storm, budget 17, GC stress 2, the emulator,
/// both trace modes). Mutants `chain_never`, `chain_unbounded`, `chain_pass_ignored`, `chain_gain_ignored`, `chain_stub_never`, `chain_stub_no_test`, `chain_no_rebase`
/// (the rule itself: `tr_policy::p3_policy`).
#[test]
fn p3_chain_programs() {
    let mut jobs = Vec::new();
    for prog in ["p3_chain", "p3_uniform"] {
        for trace in ["always", "on2"] {
            let lims: [&str; 3] = if prog == "p3_chain" {
                [
                    "chainre=0,ncallee=1,chaindepth=0,maxside=64",
                    "chainre=95,chainn=1000,ncallee=1,chaindepth=0,maxside=64",
                    "chainre=95,chainn=1000,ncallee=1",
                ]
            } else {
                [
                    "chainre=0,ncallee=1",
                    "chainre=60,chainn=1000,ncallee=1",
                    "chainre=60,chainn=1000,maxside=64,ncallee=1",
                ]
            };
            for lim in lims {
                jobs.push(Job::new(prog, trace).opts("+verify").limits_s(lim));
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s(lim),
                );
                jobs.push(Job::new(prog, trace).budget(17).limits_s(lim));
                jobs.push(
                    Job::new(prog, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(lim),
                );
                jobs.push(Job::new(prog, trace).opts("+emurun +verify").limits_s(lim));
            }
        }
        jobs.push(Job::new(prog, "t1"));
    }
    let res = compare(jobs);
    let find = |prog: &str, trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == prog
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let (off, on, wide) = (
            find(
                "p3_chain",
                trace,
                "chainre=0,ncallee=1,chaindepth=0,maxside=64",
            ),
            find(
                "p3_chain",
                trace,
                "chainre=95,chainn=1000,ncallee=1,chaindepth=0,maxside=64",
            ),
            find("p3_chain", trace, "chainre=95,chainn=1000,ncallee=1"),
        );
        eprintln!(
            "p3_chain [{trace}] off: {} | on: {} flushes {} checks {} | wide: {} flushes {}",
            off.line(),
            on.line(),
            on.chain_flushes,
            on.chain_checks,
            wide.line(),
            wide.chain_flushes
        );
        assert_eq!(
            (off.chain_flushes, off.chain_checks),
            (0, 0),
            "[{trace}] knob off"
        );
        // (K3a: 95 / 92 checks without the mutant `chain_no_rebase`, 10 with it: the threshold of 2 no longer told them apart)
        assert!(
            on.chain_checks >= 30,
            "[{trace}] the check is periodic: {}",
            on.chain_checks
        );
        assert!(
            on.chain_flushes >= 1 && on.chain_flushes <= 12 + 3,
            "[{trace}] a chain is re-ordered, within the bound: {}",
            on.chain_flushes
        );
        let (u_off, u_on) = (
            find("p3_uniform", trace, "chainre=0,ncallee=1"),
            find("p3_uniform", trace, "chainre=60,chainn=1000,ncallee=1"),
        );
        eprintln!(
            "p3_uniform [{trace}] off: {} | on: {} flushes {} checks {}",
            u_off.line(),
            u_on.line(),
            u_on.chain_flushes,
            u_on.chain_checks
        );
        assert_eq!(
            u_on.chain_flushes,
            0,
            "[{trace}] a uniform chain is never re-ordered: {}",
            u_on.line()
        );
        assert!(
            u_on.chain_checks >= 30,
            "[{trace}] but it is checked more than once: {}",
            u_on.chain_checks
        );
    }
}

/// Section 155H `sidereplace`: `s155_sidereplace` (the `type_entry` loops with 16 outer iterations per call: the side trace of the inner loop's exit is recorded at the
/// 16th exit, the last iteration of a call, and its outer-loop guard fails on every other entry). With `sidereplace=0` no side trace is replaced (`side_replaced` == 0, the
/// poor one stays); with `sidereplace=90` it is flushed at its guard's first report and recorded again (`side_replaced` in 1..=`SIDEREPLACE_MAX`: the per-exit bound).
/// Same output as the interpreter in every mode (verify lockstep, exit storm, budget 17, GC stress 2, the emulator). Mutants `sidereplace_never`, `sidereplace_unbounded`,
/// `sidereplace_sample_ignored`, `sidereplace_rate_ignored`, `sidereplace_last_exit_judged` (the rule itself: `tr_policy::s155_policy`).
#[test]
fn s155_sidereplace_programs() {
    let mut jobs = Vec::new();
    for trace in ["on16", "on"] {
        for lim in ["sidereplace=0", "sidereplace=90"] {
            jobs.push(
                Job::new("s155_sidereplace", trace)
                    .opts("+verify")
                    .limits_s(lim),
            );
            jobs.push(
                Job::new("s155_sidereplace", trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new("s155_sidereplace", trace).budget(17).limits_s(lim));
            jobs.push(
                Job::new("s155_sidereplace", trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
            jobs.push(
                Job::new("s155_sidereplace", trace)
                    .opts("+emurun +verify")
                    .limits_s(lim),
            );
        }
    }
    let res = compare(jobs);
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.trace == trace && j.limits == lim && j.opts == "+verify" && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["on16", "on"] {
        let (off, on) = (find(trace, "sidereplace=0"), find(trace, "sidereplace=90"));
        eprintln!(
            "s155 [{trace}] off: {} | on: {} replaced {}",
            off.line(),
            on.line(),
            on.side_replaced
        );
        assert_eq!(off.side_replaced, 0, "[{trace}] knob off");
        assert!(
            // (`on16`: hot loops after 2 iterations, so the 16th exit is the last iteration of a call; `on` (hot loops after 56) falls in another phase of this tiny program; the 5.4 code of the loops puts the 16th exit elsewhere too: only the bound and the output are checked there)
            (trace != "on16" || cfg!(rustynail_lua54) || on.side_replaced >= 1)
                && on.side_replaced <= u64::from(rn_jit::tr::cache::SIDEREPLACE_MAX),
            "[{trace}] the poor side trace is replaced, within the per-exit bound: {}",
            on.side_replaced
        );
    }
}

/// Section 160R: `s160_wide` (two loops with more guards than the cap) with `snapwaste=0` records and installs its loops (no overflow); with `snapwaste=12` both root recordings end
/// in a snapshot overflow (`snap_overflows` 2, nothing installed); with `snapneg=3` the second root head of the function is refused after the first overflow (`snap_refused` >= 1).
/// `s160_alt` gets side traces at once without `sidedefer` and none with a huge threshold (`side_deferred` >= 1), and `type_entry`'s prelude (an entry exit) is never deferred.
/// Same output as the interpreter in every mode. Mutants `snapwaste_never`, `snapneg_refuse_never`, `snapneg_note_lost`, `sidedefer_never`, `sidedefer_count_ignored`,
/// `sidedefer_prelude_deferred` (the rules: `tr_policy::s160_policy`).
#[test]
fn s160_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "snapwaste=0,snapneg=0,sidedefer=0",
            "snapwaste=12,snapneg=0",
            "snapwaste=12,snapneg=3",
            "sidedefer=100000",
            "sidedefer=100",
        ] {
            for prog in ["s160_wide", "s160_alt", "type_entry"] {
                jobs.push(Job::new(prog, trace).opts("+verify").limits_s(lim));
                jobs.push(Job::new(prog, trace).budget(17).limits_s(lim));
                jobs.push(
                    Job::new(prog, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(lim),
                );
            }
        }
    }
    let res = compare(jobs);
    let find = |prog: &str, trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == prog
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let off = find("s160_wide", trace, "snapwaste=0,snapneg=0,sidedefer=0");
        assert_eq!(off.snap_overflows, 0, "[{trace}] knob off: {}", off.line());
        assert!(
            off.installed >= 1,
            "[{trace}] knob off installs: {}",
            off.line()
        );
        let cap = find("s160_wide", trace, "snapwaste=12,snapneg=0");
        assert!(
            cap.snap_overflows >= 2 && cap.installed == 0 && cap.snap_refused == 0,
            "[{trace}] both loops overflow the cap: {}",
            cap.line()
        );
        let neg = find("s160_wide", trace, "snapwaste=12,snapneg=3");
        assert!(
            neg.snap_overflows >= 1 && neg.snap_refused >= 1,
            "[{trace}] the second head of the function is refused: {}",
            neg.line()
        );
        let base = find("s160_alt", trace, "snapwaste=0,snapneg=0,sidedefer=0");
        assert!(
            base.side_installed >= 1 && base.side_deferred == 0,
            "[{trace}] side traces at once: {}",
            base.line()
        );
        let big = find("s160_alt", trace, "sidedefer=100000");
        assert!(
            big.side_deferred >= 1 && big.side_installed == 0,
            "[{trace}] deferred for good: {}",
            big.line()
        );
        let small = find("s160_alt", trace, "sidedefer=100");
        assert!(
            small.side_deferred >= 1 && small.side_installed >= 1,
            "[{trace}] deferred, then installed: {}",
            small.line()
        );
        let te = find("type_entry", trace, "sidedefer=100000");
        assert_eq!(
            te.side_preludes,
            1,
            "[{trace}] the prelude is not deferred: {}",
            te.line()
        );
    }
}

/// Section 169AC (`doomed`): `s169_cont` (a recursive function with three continuation heads, each too wide for `snapwaste=12`) with `doomed=0` records and aborts every head
/// (`TooLong` >= 2, nothing refused); with `doomed=1` the heads after the first failure are refused (`doomed_cont` >= 1, fewer `TooLong`); `doomed=2` halves side budgets and
/// `doomed=31` predicts `FnShort` samples (stats lines only: the prediction rules are `tr_policy::s169_policy`). Same output as the interpreter in every mode. Mutant
/// `doomed_cont_never` (the other mutants of the knob: `tr_policy::s169_policy`).
#[test]
fn s169_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "snapwaste=12,doomed=0",
            "snapwaste=12,doomed=1",
            "snapwaste=12,doomed=2",
            "snapwaste=12,doomed=31",
        ] {
            for prog in ["s169_cont", "s160_wide"] {
                jobs.push(Job::new(prog, trace).opts("+verify").limits_s(lim));
                jobs.push(Job::new(prog, trace).budget(17).limits_s(lim));
                jobs.push(
                    Job::new(prog, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(lim),
                );
            }
        }
    }
    let res = compare(jobs);
    let find = |prog: &str, trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == prog
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let off = find("s169_cont", trace, "snapwaste=12,doomed=0");
        assert!(
            off.doomed_cont == 0 && off.aborts.get("TooLong").copied().unwrap_or(0) >= 2,
            "[{trace}] knob off: every continuation head records and fails: {}",
            off.line()
        );
        let on = find("s169_cont", trace, "snapwaste=12,doomed=1");
        assert!(
            on.doomed_cont >= 1
                && on.aborts.get("TooLong").copied().unwrap_or(0)
                    < off.aborts.get("TooLong").copied().unwrap_or(0),
            "[{trace}] the heads after the first failure are refused: {}",
            on.line()
        );
        let two = find("s169_cont", trace, "snapwaste=12,doomed=2");
        assert_eq!(two.doomed_cont, 0, "[{trace}] bit 1 alone refuses nothing");
    }
}

/// Section 199BH / 207BP (`recfast`): the recorder's shortcuts that remain (bits 8 and 32; bit 16: every shortcut is also computed the generic way and
/// compared, a mismatch asserts; bits 1, 2 and 4 were removed) change nothing a program can see: the same output as the interpreter with every bit,
/// under `+verify`, the exit storm (budget 17) and GC stress 2, in both trace modes.
#[test]
fn s199_recfast_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for rf in ["0", "24", "40", "56"] {
            for prog in [
                "s169_cont",
                "s160_wide",
                "bg_wide",
                "bg_narrow",
                "s204_fields",
            ] {
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+verify")
                        .env("RUSTYNAIL_JIT_RECFAST", rf),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .budget(17)
                        .env("RUSTYNAIL_JIT_RECFAST", rf),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .env("RUSTYNAIL_JIT_RECFAST", rf),
                );
            }
        }
    }
    let _ = compare(jobs);
}

/// Section 204BM (`recfast` bits 8 / 32, the specialised `GETFIELD` handler and the fresh-`HLOAD` shortcut): the trace code installed is byte-for-byte as large with
/// the bits on as with them off (the same IR, snapshots and constants: a different one changes the size of the code of some trace of `s204_fields`), the same
/// output as the interpreter, and in check mode (bit 16) every shortcut is compared with the generic path (a mismatch asserts). Mutant
/// `recfast_fresh_hload_newref` (the constructor's field store is not forwarded to its read-back: caught by the check mode).
#[test]
fn s204_recfast_handlers() {
    let progs = ["s204_fields", "s169_cont", "s160_wide"];
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for prog in progs {
            for rf in ["0", "8", "32", "40", "56"] {
                jobs.push(
                    Job::new(prog, trace)
                        .seed(7)
                        .env("RUSTYNAIL_JIT_RECFAST", rf),
                );
            }
            jobs.push(
                Job::new(prog, trace)
                    .opts("+verify")
                    .env("RUSTYNAIL_JIT_RECFAST", "56"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_JIT_RECFAST", "56"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .budget(17)
                    .env("RUSTYNAIL_JIT_RECFAST", "56"),
            );
        }
    }
    let res = compare(jobs);
    for trace in ["always", "on2"] {
        for prog in progs {
            let bytes = |rf: &str| {
                res.iter()
                    .find(|(j, _)| {
                        j.prog == prog
                            && j.trace == trace
                            && j.opts.is_empty()
                            && j.env.len() == 1
                            && j.env[0].1 == rf
                            && j.limits.is_empty()
                    })
                    .map(|(j, o)| (j.budget, o.stats.code_bytes))
                    .filter(|(b, _)| b.is_none())
                    .map(|(_, c)| c)
                    .expect("job")
            };
            let base = bytes("0");
            for rf in ["8", "32", "40", "56"] {
                assert_eq!(
                    bytes(rf),
                    base,
                    "{prog} {trace}: recfast={rf} changed the installed code size"
                );
            }
        }
    }
}

/// BUNDLE-G `chaindepth`: a call through a table of 24 closures used uniformly in pseudo-random order (`bg_wide`) and one through 4 (`bg_narrow`), then the table is
/// replaced under the loop. With `chaindepth=0` no chain is cut (`chain_deep` == 0); with `chaindepth=4` the wide chain stops growing (`chain_deep` >= 1, fewer
/// side traces) and the narrow one is untouched (`chain_deep` == 0: the coverage test). Same output as the interpreter in every mode (verify lockstep, exit storm, budget
/// 17, GC stress 2, the emulator, both trace modes). Mutants `chaindepth_ignored`, `chaindepth_cover_ignored` (the rule: `tr_policy::bg_policy`).
#[test]
fn bg_chaindepth_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "chaindepth=0,ncallee=1,chainre=95,chainn=1000",
            "chaindepth=4,ncallee=1,chainre=95,chainn=1000",
        ] {
            for prog in ["bg_wide", "bg_narrow"] {
                jobs.push(Job::new(prog, trace).opts("+verify").limits_s(lim));
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s(lim),
                );
                jobs.push(Job::new(prog, trace).budget(17).limits_s(lim));
                jobs.push(
                    Job::new(prog, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(lim),
                );
                jobs.push(Job::new(prog, trace).opts("+emurun +verify").limits_s(lim));
            }
        }
    }
    jobs.push(Job::new("bg_wide", "t1"));
    jobs.push(Job::new("bg_narrow", "t1"));
    let res = compare(jobs);
    let find = |prog: &str, trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == prog
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let (off, on) = (
            find(
                "bg_wide",
                trace,
                "chaindepth=0,ncallee=1,chainre=95,chainn=1000",
            ),
            find(
                "bg_wide",
                trace,
                "chaindepth=4,ncallee=1,chainre=95,chainn=1000",
            ),
        );
        eprintln!(
            "bg_wide [{trace}] off: {} | on: {} deep {}",
            off.line(),
            on.line(),
            on.chain_deep
        );
        assert_eq!(off.chain_deep, 0, "[{trace}] knob off");
        assert!(
            on.chain_deep >= 1,
            "[{trace}] the wide chain is cut: {}",
            on.line()
        );
        let (noff, non) = (
            find(
                "bg_narrow",
                trace,
                "chaindepth=0,ncallee=1,chainre=95,chainn=1000",
            ),
            find(
                "bg_narrow",
                trace,
                "chaindepth=4,ncallee=1,chainre=95,chainn=1000",
            ),
        );
        eprintln!(
            "bg_narrow [{trace}] off: {} | on: {} deep {}",
            noff.line(),
            non.line(),
            non.chain_deep
        );
        assert_eq!(
            non.chain_deep,
            0,
            "[{trace}] a narrow dispatch is covered by its first links: {}",
            non.line()
        );
    }
}

/// P3 `ncallee`: a call through a table of 4 closures in a random order (`p3_fdisp`). With `ncallee=0` the callee guard sits in the entry segment, fails 3 entries in 4 and
/// the loop ends up flushed / blacklisted; with `ncallee=1` the first entry-failure flush sets the head's flag (`ncallee_heads` == 1), the re-recorded root keeps
/// its callee guard in the body and the loop is not blacklisted (`blacklisted` smaller). Same output in every mode. Mutants `ncallee_never`, `ncallee_without_entry_guard`
/// (rule: `tr_policy::p3_policy`).
#[test]
fn p3_fdisp_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in ["ncallee=0", "ncallee=1"] {
            jobs.push(Job::new("p3_fdisp", trace).opts("+verify").limits_s(lim));
            jobs.push(
                Job::new("p3_fdisp", trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new("p3_fdisp", trace).budget(17).limits_s(lim));
            jobs.push(
                Job::new("p3_fdisp", trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
            jobs.push(
                Job::new("p3_fdisp", trace)
                    .opts("+emurun +verify")
                    .limits_s(lim),
            );
        }
    }
    jobs.push(Job::new("p3_fdisp", "t1"));
    let res = compare(jobs);
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "p3_fdisp"
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let (off, on) = (find(trace, "ncallee=0"), find(trace, "ncallee=1"));
        eprintln!(
            "p3_fdisp [{trace}] ncallee=0: {} | ncallee=1: {} heads {}",
            off.line(),
            on.line(),
            on.ncallee_heads
        );
        assert_eq!(off.ncallee_heads, 0, "[{trace}] knob off");
        if cfg!(rustynail_lua54) {
            // 5.4: the callee guard is not in the entry segment of this loop's trace (every exit is an ordinary body exit with a side trace, `entry false` in the
            // exit log), so no entry failure ever happens and the P3 rule has nothing to flag: the loop is not given up in either setting.
            assert!(
                on.ncallee_heads <= 1,
                "[{trace}] flagged at most once: {}",
                on.line()
            );
            assert!(
                on.blacklisted <= off.blacklisted,
                "[{trace}] the loop is not given up: {} vs {}",
                on.blacklisted,
                off.blacklisted
            );
        } else {
            assert_eq!(
                on.ncallee_heads,
                1,
                "[{trace}] the head is flagged once: {}",
                on.line()
            );
            assert!(
                on.blacklisted < off.blacklisted,
                "[{trace}] the loop is not given up: {} vs {}",
                on.blacklisted,
                off.blacklisted
            );
        }
    }
}

/// R1 `rearm`: a main-chunk loop whose callee leaves compiled code every 50th iteration for an `__index` function (`r1_rearm`). Every mode and knob value prints what
/// the interpreter prints; with `rearm=0` nothing is armed, with `rearm=16` the rearmed ticks enter the traced head (`rearm_enters` > 0) and the run executes fewer
/// interpreter bytecodes (only the `on` jobs run with the production sampling tick of 1000 back-edges; `always` / `on2` run with a tick at every back-edge: nothing to
/// rearm there, same output). `r1_rearm_warm`: the exits are in a loop whose head is not traced: the tick is armed but never enters (`rearm_enters` == 0, `rearm_misses` > 0).
/// Hooks never arm (`HOOKMASK` programs of `tr_hook`), GC stress 2 and verified runs. Mutants `rearm_never`, `rearm_warm_credit`, `rearm_any_head`, `rearm_tick_reset`.
#[test]
fn r1_rearm_programs() {
    // (BUNDLE-S: `t1q=1` pins tier 1 to leaving at a Lua `__index` function; with the process default tier 1 runs the handler in compiled code and there is nothing to rearm)
    let mut jobs = Vec::new();
    for prog in ["r1_rearm", "r1_rearm_warm", "r1_rearm_hook", "r1_rearm_co"] {
        for trace in ["always", "on2", "on"] {
            for lim in ["rearm=0,t1q=1", "rearm=1,t1q=1", "rearm=16,t1q=1"] {
                jobs.push(Job::new(prog, trace).opts("+verify").limits_s(lim));
                jobs.push(Job::new(prog, trace).limits_s(lim));
            }
            jobs.push(
                Job::new(prog, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s("rearm=16,t1q=1"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .opts("+exitstorm=7 +verify +randra=5")
                    .limits_s("rearm=16,t1q=1"),
            );
            jobs.push(Job::new(prog, trace).budget(17).limits_s("rearm=16,t1q=1"));
            jobs.push(
                Job::new(prog, trace)
                    .opts("+emurun +verify")
                    .limits_s("rearm=16,t1q=1"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s("rearm=16,t1q=1"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "1")
                    .limits_s("rearm=16,t1q=1"),
            );
        }
        jobs.push(Job::new(prog, "t1"));
    }
    let res = compare(jobs);
    let find = |prog: &str, trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == prog
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts.is_empty()
                    && j.env.is_empty()
                    && j.budget.is_none()
            })
            .map(|(_, o)| (o.stats.clone(), o.insns))
            .expect("job")
    };
    for trace in ["always", "on2", "on"] {
        let (off, _) = find("r1_rearm", trace, "rearm=0,t1q=1");
        assert_eq!(
            (off.rearm_arms, off.rearm_enters, off.rearm_misses),
            (0, 0, 0),
            "[{trace}] knob off arms nothing"
        );
        let (on, _) = find("r1_rearm", trace, "rearm=16,t1q=1");
        eprintln!(
            "r1_rearm [{trace}] armed {} entered {} missed {}",
            on.rearm_arms, on.rearm_enters, on.rearm_misses
        );
        if trace == "on" {
            // (span of 32 units: the last back-edges of the `__index` function's 40-iteration loop are plain interpreter back-edges that move the countdown, which the next
            // rearmed tick must find restored, not reset)
            let (one, _) = find("r1_rearm", trace, "rearm=1,t1q=1");
            assert!(
                one.rearm_restored > 0,
                "[{trace}] the rearmed ticks restore the formation countdown: {}",
                one.rearm_restored
            );
            assert!(
                on.rearm_arms > 0 && on.rearm_enters > 0,
                "[{trace}] the rearmed tick enters the traced head: {} {} {}",
                on.rearm_arms,
                on.rearm_enters,
                on.rearm_misses
            );
        }
        let (h, _) = find("r1_rearm_hook", trace, "rearm=16,t1q=1");
        assert_eq!(
            (h.rearm_arms, h.rearm_enters, h.rearm_misses),
            (0, 0, 0),
            "[{trace}] a hooked thread never arms"
        );
        let (c, _) = find("r1_rearm_co", trace, "rearm=16,t1q=1");
        eprintln!(
            "r1_rearm_co [{trace}] armed {} entered {} missed {}",
            c.rearm_arms, c.rearm_enters, c.rearm_misses
        );
        if trace == "on" {
            assert!(
                c.rearm_enters > 0,
                "[{trace}] a coroutine's loop is re-entered too: {}",
                c.rearm_enters
            );
        }
        let (w, _) = find("r1_rearm_warm", trace, "rearm=16,t1q=1");
        eprintln!(
            "r1_rearm_warm [{trace}] armed {} entered {} missed {}",
            w.rearm_arms, w.rearm_enters, w.rearm_misses
        );
        if trace == "on" {
            assert_eq!(
                w.rearm_enters, 0,
                "[{trace}] a Warm head is never entered by a rearmed tick"
            );
        }
    }
}

/// C39: `innerretry`. `c39_inner`: the main loop's root records through a callee loop it cannot unroll (`InnerLoop`, twice in a row), then the callee is swapped for a
/// loop-free one. `innerretry=0` leaves the head blacklisted for good; `innerretry=6` gives it retry rounds with growing waits and the round after the swap installs
/// the loop's trace (one more trace installed, one head less blacklisted, `inner_retried` >= 1, bounded by the knob). Same output as the interpreter in every mode. Mutants
/// `inner_retry_never`, `inner_retry_unbounded` (the rule itself: `tr_policy::c39_policy`).
#[test]
fn c39_inner_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "innerretry=0,loopanymax=4,retf=2",
            "innerretry=6,loopanymax=4,retf=2",
            "innerretry=1,loopanymax=4,retf=2",
        ] {
            jobs.push(Job::new("c39_inner", trace).opts("+verify").limits_s(lim));
            jobs.push(
                Job::new("c39_inner", trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new("c39_inner", trace).budget(17).limits_s(lim));
            jobs.push(
                Job::new("c39_inner", trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
            jobs.push(
                Job::new("c39_inner", trace)
                    .opts("+emurun +verify")
                    .limits_s(lim),
            );
        }
    }
    jobs.push(Job::new("c39_inner", "t1"));
    let res = compare(jobs);
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "c39_inner"
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let (off, on, one) = (
            find(trace, "innerretry=0,loopanymax=4,retf=2"),
            find(trace, "innerretry=6,loopanymax=4,retf=2"),
            find(trace, "innerretry=1,loopanymax=4,retf=2"),
        );
        eprintln!(
            "c39_inner [{trace}] off: {} | on: {} rounds {} | one: {} rounds {}",
            off.line(),
            on.line(),
            on.inner_retried,
            one.line(),
            one.inner_retried
        );
        assert_eq!(off.inner_retried, 0, "[{trace}] knob off");
        assert!(
            on.inner_retried >= 1 && on.inner_retried <= 6,
            "[{trace}] rounds started, bounded by the knob: {}",
            on.inner_retried
        );
        assert!(
            one.inner_retried <= 1,
            "[{trace}] one round at most: {}",
            one.inner_retried
        );
        assert!(
            on.installed > off.installed,
            "[{trace}] a retry round installs the loop's trace after the swap: {} vs {}",
            on.installed,
            off.installed
        );
        assert!(
            on.blacklisted < off.blacklisted,
            "[{trace}] and the head is no longer blacklisted: {} vs {}",
            on.blacklisted,
            off.blacklisted
        );
    }
}

/// BUNDLE-C `sbump`: a stitch exit at the recursion limit gets a side trace on the retry (program `bc_sbump`: a recursive walk over a tree whose depth varies by data,
/// called from a loop). Same output as the interpreter in every mode; `sbump=1` installs at least as many side traces as `sbump=0`, and more in the loop shapes of
/// `always`. Mutant `sbump_never`. (`recunroll=0`: the side-trace counts compared are those of the `k = 1` formation the rule was measured on.)
#[test]
fn bc_sbump_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "recnat=1,recany=1,siderooms=1,nilstore=1,typesides=1,ineffcover=1,sidemin=4,recunroll=0,sbump=0",
            "recnat=1,recany=1,siderooms=1,nilstore=1,typesides=1,ineffcover=1,sidemin=4,recunroll=0,sbump=1",
            "recnat=1,recany=1,siderooms=1,nilstore=1,typesides=1,ineffcover=1,sidemin=4,recunroll=0,sbump=2",
        ] {
            jobs.push(Job::new("bc_sbump", trace).opts("+verify").limits_s(lim));
            jobs.push(
                Job::new("bc_sbump", trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new("bc_sbump", trace).budget(17).limits_s(lim));
            jobs.push(
                Job::new("bc_sbump", trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
            jobs.push(
                Job::new("bc_sbump", trace)
                    .opts("+emurun +verify")
                    .limits_s(lim),
            );
        }
    }
    jobs.push(Job::new("bc_sbump", "t1"));
    let res = compare(jobs);
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "bc_sbump"
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    let (mut gained, mut lost) = (false, false);
    for trace in ["always", "on2"] {
        let p = "recnat=1,recany=1,siderooms=1,nilstore=1,typesides=1,ineffcover=1,sidemin=4,recunroll=0";
        let (off, on) = (
            find(trace, &format!("{p},sbump=0")),
            find(trace, &format!("{p},sbump=1")),
        );
        eprintln!("bc_sbump [{trace}] off: {} | on: {}", off.line(), on.line());
        gained |= on.side_installed > off.side_installed;
        lost |= on.side_installed < off.side_installed;
    }
    assert!(
        gained && !lost,
        "the retry with one more unroll installs side traces the plain retry cannot"
    );
}

/// BUNDLE-D: the limits of the pieces, each explicit (the struct default of the tests is 0 for all of them).
const BD_LIMITS: [&str; 3] = [
    "ccalls=0,armm=0,sbump2=0",
    "ccalls=1",
    "ccalls=1,armm=1,sbump2=2",
];

/// BUNDLE-D `ccalls`: the C-stack check of an inlined metamethod frame / pcall is inline loads and a compare. Recursion through `__index` / `__add` /
/// `__unm` / `__lt` and `pcall` around every depth near `LUAI_MAXCCALLS` raises the same errors at the same depths as the interpreter, in every trace
/// mode with and without the limit. Mutants `ccalls_inline_off_by_one` (and `ccalls_guard_off` through the slow path).
#[test]
fn bd_ccalls_programs() {
    let mut jobs = Vec::new();
    for prog in ["bd_mm_depth", "g2_pcall_depth"] {
        for trace in ["always", "on2", "on"] {
            for lim in BD_LIMITS {
                for (opts, budget) in [
                    ("", 0),
                    ("+verify", 0),
                    ("+exitstorm=3 +verify", 0),
                    ("", 17),
                    ("-loop", 0),
                ] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(lim);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_GC_STRESS", "2"),
                );
                jobs.push(Job::new(prog, trace).limits_s(lim).opts("+emurun +verify"));
            }
        }
        jobs.push(Job::new(prog, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.tag(),
                o.stats.line()
            );
        }
    }
    // the inline check answers exactly like the helper: the same entries and exits (an off-by-one admits one depth the helper refuses)
    for (j, o) in &res {
        if j.limits == BD_LIMITS[0] && j.env.is_empty() {
            let other = res.iter().find(|(k, _)| {
                k.prog == j.prog
                    && k.trace == j.trace
                    && k.opts == j.opts
                    && k.budget == j.budget
                    && k.env == j.env
                    && k.limits == BD_LIMITS[1]
            });
            let (_, p) = other.expect("twin job");
            assert!(
                o.stats.entered == p.stats.entered && o.stats.exits == p.stats.exits,
                "{} [{} {}]: ccalls=0 {} | ccalls=1 {}",
                j.prog,
                j.trace,
                j.opts,
                o.stats.line(),
                p.stats.line()
            );
        }
    }
}

/// BUNDLE-D `armm`: tier 1 continues in compiled code after the Lua metamethod of an arithmetic instruction returned (`__add` `__sub` `__mul` `__div` `__unm`
/// and the rest through the `MMBIN*` / `UNM` / `BNOT` path). Same output as the interpreter in every mode: results of every type, plain and nil operands (the
/// interpreter's errors), a metamethod that errors, yields inside the metamethods, vectors with tail-call and plain returns, recursion through `__add`. With
/// `t15_oracle` the instruction count identity holds. Mutants `armm_never` (lowering test `bd_armm_lowering`), `armm_count_skip`, `armm_land_skip`,
/// `armm_pay_skip`, `armm_dst_off`.
#[test]
fn bd_armm_programs() {
    let mut jobs = Vec::new();
    for prog in ["bd_arith_mm", "bd_vec_loop"] {
        for trace in ["always", "on2", "on"] {
            for lim in BD_LIMITS {
                for (opts, budget) in [
                    ("", 0),
                    ("+verify", 0),
                    ("+exitstorm=3 +verify", 0),
                    ("", 3),
                    ("", 17),
                    ("-loop", 0),
                ] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(lim);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_GC_STRESS", "1"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_GC_STRESS", "2"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("TR_CORE_GCMODE", "inc")
                        .env("RUSTYNAIL_GC_STRESS", "2"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("TR_CORE_GCMODE", "gen")
                        .env("RUSTYNAIL_GC_STRESS", "2"),
                );
                jobs.push(Job::new(prog, trace).limits_s(lim).opts("+emurun +verify"));
            }
        }
        jobs.push(Job::new(prog, "t1"));
    }
    #[cfg(feature = "t15_oracle")]
    for prog in ["bd_arith_mm", "bd_vec_loop"] {
        for b in [None, Some(3), Some(17), Some(200)] {
            for trace in ["always", "on2"] {
                let mut j = Job::new(prog, trace).limits_s("ccalls=1,armm=1");
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    compare(jobs);
}

/// BUNDLE-D `sbump2`: per-exit escalating unroll for side attempts cut by the recursion limits (counter-bounded). Same output as the interpreter in every
/// mode and with the other rules on or off (program `bc_sbump`, `bd_vec_loop` for the recursion through `__add`). Mutants `sbump2_never` and `sbump2_unbounded`
/// are detected by the rule's unit test (`tr_bd::bd_sbump2_rule`).
#[test]
fn bd_sbump2_programs() {
    let mut jobs = Vec::new();
    let p = "recnat=1,recany=1,siderooms=1,nilstore=1,typesides=1,ineffcover=1,sidemin=4";
    for prog in ["bc_sbump", "bd_vec_loop"] {
        for trace in ["always", "on2"] {
            for lim in [
                "sbump=0,sbump2=0",
                "sbump=1,sbump2=1",
                "sbump=1,sbump2=3",
                "sbump=0,sbump2=8",
            ] {
                let l = format!("{p},{lim}");
                jobs.push(Job::new(prog, trace).opts("+verify").limits_s(&l));
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s(&l),
                );
                jobs.push(Job::new(prog, trace).budget(17).limits_s(&l));
                jobs.push(
                    Job::new(prog, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(&l),
                );
                jobs.push(Job::new(prog, trace).opts("+emurun +verify").limits_s(&l));
            }
        }
    }
    compare(jobs);
}

/// BUNDLE-C `fnpromo`: a function that is entered from untraced code (a `table.sort` comparator) and never recurses is promoted to a generic function root after its
/// probe budget (program `bc_fnpromo`). Same output as the interpreter in every mode; `fnpromo=0` never promotes, `fnpromo=N` at most N (the rule itself: `tr_policy::bc_policy`).
#[test]
fn bc_fnpromo_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "recnat=1,recany=1,nilstore=1,sidemin=4,fnpromo=0",
            "recnat=1,recany=1,nilstore=1,sidemin=4,fnpromo=1,fnpromow=0",
            "recnat=1,recany=1,nilstore=1,sidemin=4,fnpromo=6,fnpromow=0",
        ] {
            jobs.push(Job::new("bc_fnpromo", trace).opts("+verify").limits_s(lim));
            jobs.push(
                Job::new("bc_fnpromo", trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new("bc_fnpromo", trace).budget(17).limits_s(lim));
            jobs.push(
                Job::new("bc_fnpromo", trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
            jobs.push(
                Job::new("bc_fnpromo", trace)
                    .opts("+emurun +verify")
                    .limits_s(lim),
            );
        }
    }
    jobs.push(Job::new("bc_fnpromo", "t1"));
    let res = compare(jobs);
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "bc_fnpromo"
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let p = "recnat=1,recany=1,nilstore=1,sidemin=4";
        let (off, one, six) = (
            find(trace, &format!("{p},fnpromo=0")),
            find(trace, &format!("{p},fnpromo=1,fnpromow=0")),
            find(trace, &format!("{p},fnpromo=6,fnpromow=0")),
        );
        eprintln!(
            "bc_fnpromo [{trace}] off: {} | one: {} promoted {} | six: {} promoted {}",
            off.line(),
            one.line(),
            one.fn_promoted,
            six.line(),
            six.fn_promoted
        );
        assert_eq!(off.fn_promoted, 0, "[{trace}] knob off");
        assert!(
            one.fn_promoted <= 1,
            "[{trace}] the cap of one promotion: {}",
            one.fn_promoted
        );
        assert!(
            six.fn_promoted <= 6,
            "[{trace}] bounded by the cap: {}",
            six.fn_promoted
        );
    }
}

/// K6 (`fnself`): a self-recursive local function whose entry samples are mostly leaves keeps its entry head alive for `fnself` leaf samples, so that it becomes
/// recursive and its continuation heads record. Same output as the interpreter in every mode (lockstep, exit storms, budgets, GC stress 2, emulator) for the
/// four `k6_*` programs (leaf-heavy trees, a mix that switches mid-run, mutual recursion, a swapped callee, tail calls, varargs, deep recursion, errors,
/// coroutines); `fnself=0` is the old behaviour, a small `fnself` the old budget. The list-like program installs more traces with the budget than without
/// (detector of `fnself_mark_skip`; the rule itself: `tr_policy::k6_policy`).
#[test]
fn k6_selfrec_programs() {
    let progs = [
        "k6_01_leaf_heavy_recursion",
        "k6_02_path_switch",
        "k6_03_tail_varargs",
        "k6_04_deep_errors_coroutines",
        "k6_05_list_like",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        let heavy = p.contains("deep");
        for trace in ["always", "on2", "on"] {
            for lim in ["fnself=0", "fnself=16", "fnself=200"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
                if heavy {
                    continue;
                }
                jobs.push(
                    Job::new(p, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
            }
        }
    }
    let res = compare(jobs);
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "k6_05_list_like"
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2", "on"] {
        let (off, on) = (find(trace, "fnself=0"), find(trace, "fnself=16"));
        eprintln!(
            "k6 [{trace}] fnself=0: {} | fnself=16: {}",
            off.line(),
            on.line()
        );
        // (5.4: the first entry samples already see a non-leaf call: no difference to detect)
        if trace == "on" && !cfg!(rustynail_lua54) {
            // (default thresholds: the entry head of `tail` samples leaves only until its old budget is spent; with `fnself` it sees a non-leaf call,
            // `tail` is recursive, its continuation heads record)
            assert!(
                on.installed > off.installed,
                "[{trace}] fnself=16 installs more traces than fnself=0: {} vs {}",
                on.installed,
                off.installed
            );
        }
        // (5.4: `always` and `on2` show it on the path-switching program: without the mark both knob values form the same traces)
        if trace != "on" && cfg!(rustynail_lua54) {
            let of = |lim: &str| {
                let j = res.iter().find(|(j, _)| {
                    j.prog == "k6_02_path_switch"
                        && j.trace == trace
                        && j.limits == lim
                        && j.opts == "+verify"
                        && j.env.is_empty()
                });
                let s = &j.expect("job").1.stats;
                (s.recorded, s.installed)
            };
            assert_ne!(
                of("fnself=0"),
                of("fnself=16"),
                "[{trace}] fnself=16 changes the formation (recorded, installed)"
            );
        }
    }
}

/// K2 (`fnrec`): a method-recursive function (`self:permute(n1)`, found through a table, not an upvalue) whose function-entry samples are mostly leaves keeps its
/// entry head alive for `fnself` leaf samples (the prototype is recognised as recursive by an earlier activation of itself on the stack). Same output as the
/// interpreter in every mode for the four `k2_*` programs (method recursion, subclasses, a replaced method, errors, coroutines, mutual and vararg recursion, a
/// non-recursive leaf); `fnrec=0` is the old behaviour. The list-like program takes another path with the rule than without (detector of `fnrec_mark_skip`),
/// and the program without recursion takes the same number of `FnShort` samples either way (detector of `fnrec_proto_ignored`: a function whose caller is
/// another prototype is no recursion).
#[test]
fn k2_methrec_programs() {
    let progs = [
        "k2_01_method_recursion",
        "k2_02_method_recursion_misc",
        "k2_03_list_method",
        "k2_04_nonrecursive_methods",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2", "on"] {
            // (the last two: the start gate and `sidemin` of a process, where the entry samples of the policy happen as in `rnlua`)
            for lim in [
                "fnrec=0",
                "fnrec=4",
                "fnrec=0,wgate=30000,sidemin=4",
                "fnrec=4,wgate=30000,sidemin=4",
            ] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
                if lim.contains("wgate") || p == "k2_04_nonrecursive_methods" {
                    continue;
                }
                jobs.push(
                    Job::new(p, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
            }
        }
    }
    let res = compare(jobs);
    let find = |prog: &str, trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == prog
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2", "on"] {
        let (off, on) = (
            find("k2_03_list_method", trace, "fnrec=0,wgate=30000,sidemin=4"),
            find("k2_03_list_method", trace, "fnrec=4,wgate=30000,sidemin=4"),
        );
        eprintln!(
            "k2 [{trace}] fnrec=0: {} | fnrec=4: {}",
            off.line(),
            on.line()
        );
        // (5.4: the first entry samples already see a non-leaf call: no difference to detect)
        if trace == "on2" && !cfg!(rustynail_lua54) {
            assert!(
                (on.installed, on.entered, on.recorded)
                    != (off.installed, off.entered, off.recorded),
                "[{trace}] fnrec=4 changes the formation: {} vs {}",
                on.line(),
                off.line()
            );
        }
        // (5.4: the difference is in `always` and `on`, not in `on2`)
        if trace != "on2" && cfg!(rustynail_lua54) {
            assert!(
                (on.installed, on.recorded) != (off.installed, off.recorded),
                "[{trace}] fnrec=4 changes the formation: {} vs {}",
                on.line(),
                off.line()
            );
        }
        // no recursion: the callee of `caller` is not marked (the same leaf samples with and without the rule)
        let (off, on) = (
            find(
                "k2_04_nonrecursive_methods",
                trace,
                "fnrec=0,wgate=30000,sidemin=4",
            ),
            find(
                "k2_04_nonrecursive_methods",
                trace,
                "fnrec=4,wgate=30000,sidemin=4",
            ),
        );
        let fs = |s: &TStats| s.aborts.get("FnShort").copied().unwrap_or(0);
        eprintln!("k2 leaf [{trace}] FnShort {} -> {}", fs(&off), fs(&on));
        assert_eq!(
            fs(&off),
            fs(&on),
            "[{trace}] a non-recursive function is not marked"
        );
    }
}

/// K3: side traces for loop exits inside inlined frames (program `k3_01_frame_loop_exits`: the awfy `list` shape, a callee `while` loop unrolled by the root
/// trace of its caller, and a second loop with several early returns). Same output as the interpreter in every mode (lockstep, exit storms, budgets, GC stress,
/// emulator). Two rules, each with its own limit and mutants:
/// * a side recording inside inlined frames that reaches the loop head of a callee frame with a root trace after fewer than `sidemin` bytecodes goes on through
///   the loop instead of aborting `SideShort` (detector of `frame_short_aborts`: `sidemin=4` installs about as many side traces as `sidemin=0`);
/// * `fretry=1`: the retry of a side attempt inside frames whose previous attempt ended `SideShort` is not held to `framemin` (detectors of `fretry_never`:
///   more side traces are installed than with `fretry=0`; `fretry_always`: the first attempts are held, so more recordings are made than with `framemin=0`).
#[test]
fn k3_frame_loop_programs() {
    let p = "k3_01_frame_loop_exits";
    let base = "sidemin=4";
    let lims = [
        format!("{base},framemin=8,fretry=1"),
        format!("{base},framemin=8,fretry=0"),
        format!("{base},framemin=0,fretry=0"),
        "sidemin=0,framemin=0,fretry=0".to_string(),
    ];
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for (i, lim) in lims.iter().enumerate() {
            jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            if i != 0 {
                continue;
            }
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
            jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
        }
    }
    let res = compare(jobs);
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.trace == trace && j.limits == lim && j.opts == "+verify" && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let (a, b, c, z) = (
            find(trace, &lims[0]),
            find(trace, &lims[1]),
            find(trace, &lims[2]),
            find(trace, &lims[3]),
        );
        let ss = |s: &TStats| s.side_aborts.get("SideShort").copied().unwrap_or(0);
        eprintln!(
            "k3 [{trace}] sidemin 4 / 0 (framemin 0, no retry): SideShort {} / {}, installed {} / {}",
            ss(&c),
            ss(&z),
            c.side_installed,
            z.side_installed
        );
        eprintln!(
            "k3 [{trace}] retry: {} sl {} | no retry: {} sl {} | framemin 0: {} sl {}",
            a.line(),
            a.side_links,
            b.line(),
            b.side_links,
            c.line(),
            c.side_links
        );
        if trace == "always" {
            // (K3a: the short side paths that reach a callee loop head with a root trace go on: `sidemin=4` loses almost no side trace against `sidemin=0`)
            assert!(
                c.side_installed + 3 >= z.side_installed,
                "[{trace}] a short side path that reaches a callee loop head aborts: {} vs {}",
                c.side_installed,
                z.side_installed
            );
        }
        if trace == "on2" && !cfg!(rustynail_lua54) {
            // (`always` no longer separates the two by more than its margin of 3, so `frame_short_aborts` passed it: here the exits are
            // sampled and the short paths are most of them, 48 side traces against 31 with the abort, of 65 with `sidemin=0`)
            assert!(
                c.side_installed * 3 >= z.side_installed * 2,
                "[{trace}] short side paths that reach a callee loop head abort: {} vs {}",
                c.side_installed,
                z.side_installed
            );
        }
        // (5.4: `on2` installs the same with the abort; `always` differs, 43 of 39 against 36)
        if trace == "always" && cfg!(rustynail_lua54) {
            assert!(
                c.side_installed >= z.side_installed,
                "[{trace}] short side paths that reach a callee loop head abort: {} vs {}",
                c.side_installed,
                z.side_installed
            );
        }
        assert!(
            a.side_installed > b.side_installed,
            "[{trace}] fretry=1 installs more side traces than fretry=0: {} vs {}",
            a.side_installed,
            b.side_installed
        );
        // The first attempts are held to `framemin`: they end `SideShort` where `framemin=0` records on. (Section 105.5: this compared
        // the side recordings, `a > c`, a margin of 2 (69 / 67) on 5.4 `always` that is not a property of the rule: an extra 4-byte
        // field in `Proto` with no code reading it moves the `framemin=0` run to 73 through the collector's pacing, while the held run
        // stays at 69. The `SideShort` aborts are the rule's own observable: with `fretry_always` run `a` is run `c` exactly
        // (`fretry_due` waives `framemin` for every framed attempt, and `framemin` applies only there), so they are equal; without it
        // the held run aborts more, 14 / 10 on 5.4 `always`.)
        assert!(
            ss(&a) > ss(&c),
            "[{trace}] the first attempts are held to framemin: SideShort {} vs {} (recorded {} vs {})",
            ss(&a),
            ss(&c),
            a.side_recorded,
            c.side_recorded
        );
    }
}

/// BUNDLE-GM: the `gmatch` iterator step of a generic `for` recorded as a `Lib` helper call (limit `gmatch`; program `gm_loops`). Same output as the
/// interpreter in every mode (lockstep, exit storms, budgets, GC stress 1 and 2, emulator, the stack-move stress); (K3b: `gmatch` is hard-wired on) traces are
/// installed for the loops and (almost) no `CFunc` abort happens. Mutants `gm_kind_skip`, `gm_no_commit`, `gm_end_guard_skip`.
#[test]
fn gm_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 3),
            ("", 17),
            ("-loop", 0),
            ("+emurun +verify", 0),
            ("-fwd -cse -loop -sink", 0),
            ("+membudget +verify", 0),
        ] {
            let mut j = Job::new("gm_loops", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = String::new();
            jobs.push(j);
        }
        for gc in ["1", "2"] {
            let mut j = Job::new("gm_loops", trace).env("RUSTYNAIL_GC_STRESS", gc);
            j.limits = String::new();
            jobs.push(j);
        }
        let mut j = Job::new("gm_loops", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = String::new();
        jobs.push(j);
    }
    jobs.push(Job::new("gm_loops", "t1"));
    let res = compare(jobs);
    let mut on = 0u64;
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.limits.is_empty() {
            assert!(
                o.stats.installed >= 1 && o.stats.entered >= 1,
                "traces did not run: {}",
                o.stats.line()
            );
        }
        if j.trace == "always" && j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() {
            let n = o
                .stats
                .aborts
                .iter()
                .filter(|(k, _)| k.starts_with("CFunc"))
                .map(|(_, v)| *v)
                .sum::<u64>();
            on += n;
        }
    }
    eprintln!("gm_loops: CFunc aborts {on}");
    assert!(
        on <= 200,
        "the gmatch recorder must remove CFunc aborts: {on}"
    );
}

/// Section 153D.1 (`patsite`): the `GMATCH` step of the `%x+` / `[^c]+` pattern shapes scans directly (no matcher, no compiled-pattern lookup). Same
/// output as the interpreter with the knob on and off in every mode; traces run. Mutants `patsite_src_zero`, `patsite_refused_commit`.
#[test]
fn gm_plus_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in ["patsite=0", "patsite=1"] {
            jobs.push(Job::new("gm_plus", trace).opts("+verify").limits_s(lim));
            jobs.push(
                Job::new("gm_plus", trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new("gm_plus", trace).budget(17).limits_s(lim));
            jobs.push(
                Job::new("gm_plus", trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
        }
    }
    jobs.push(Job::new("gm_plus", "t1"));
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.installed >= 1 && o.stats.entered >= 1,
                "traces did not run ({}): {}",
                j.limits,
                o.stats.line()
            );
        }
    }
}

/// Section 153D.2 (`strfntls`): `lower` / `upper` / `reverse` of short subjects in a stack buffer. Same output as the interpreter with the knob on and off in
/// every mode, traces run. Mutant `strfntls_len_off`.
#[test]
fn strfn_tls_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in ["strfntls=0", "strfntls=1"] {
            jobs.push(Job::new("strfn_tls", trace).opts("+verify").limits_s(lim));
            jobs.push(
                Job::new("strfn_tls", trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new("strfn_tls", trace).budget(17).limits_s(lim));
            jobs.push(
                Job::new("strfn_tls", trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
        }
    }
    jobs.push(Job::new("strfn_tls", "t1"));
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.installed >= 1 && o.stats.entered >= 1,
                "traces did not run ({}): {}",
                j.limits,
                o.stats.line()
            );
        }
    }
}

/// C38 slice 1: `sidenest`. A side recording that reaches a callee loop head with a root trace ends with the frame-linking exit (programs `c38_side`, `c38_side2`).
/// Same output as the interpreter in every mode; `sidenest=0` never ends a side trace that way, `sidenest=1` does (stat `sidelinks`). Mutant `side_frame_link_never`.
#[test]
fn c38_side_programs() {
    let mut jobs = Vec::new();
    for p in ["c38_side", "c38_side2"] {
        for trace in ["always", "on2"] {
            for lim in [
                "sidenest=0",
                "sidenest=1",
                "sidenest=1,loopany=0",
                "sidenest=1,nest=2",
            ] {
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
            }
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    let find = |p: &str, trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == p
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for p in ["c38_side", "c38_side2"] {
        for trace in ["always", "on2"] {
            let (off, on) = (find(p, trace, "sidenest=0"), find(p, trace, "sidenest=1"));
            eprintln!(
                "{p} [{trace}] off: {} | on: {} sidelinks {}",
                off.line(),
                on.line(),
                on.side_links
            );
            assert_eq!(off.side_links, 0, "{p} [{trace}] knob off");
            if p == "c38_side" {
                assert!(
                    on.side_links >= 1,
                    "{p} [{trace}]: no side trace ends with a linking exit: {}",
                    on.line()
                );
            }
        }
    }
}

/// BUNDLE-O: polymorphic call sites (program `po_poly`: 2..5 receiver classes, a changing set, a replaced method, closures of one prototype with
/// different upvalues, `__index` chains of different depth). Same output as the interpreter in every mode, with the family cap small
/// (`maxside=2`) and the cap raised for exits that keep coming back (`polyside`, `polywait`): the raised cap installs more side traces than the
/// hard cap, and the hard cap (`polyside=0`) stays hard. (K3a: every job names `ncallee=0` and, unless it sets them, `polyframes=0`: with the shipped `ncallee=1` / `polyframes=2` this program's polymorphic call sites are served by callee-guard chains inside the frame limit and the raised cap installs nothing more.) Mutants `polyside_default_ignored` (process default, see `tr_policy`) and `polywait_ignored`.
#[test]
fn po_poly_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "",
            "maxside=2,polyframes=0,ncallee=0",
            "maxside=2,polyside=6,polywait=1,polyframes=0,ncallee=0",
            "maxside=2,polyside=6,polywait=3,polyframes=0,ncallee=0",
            "maxside=1,polyside=2,polywait=2,polyframes=0,ncallee=0",
            "maxside=2,polyside=0,polyframes=0,ncallee=0",
        ] {
            let mut j = Job::new("po_poly", trace).opts("+verify");
            j.limits = lim.into();
            jobs.push(j);
        }
        for lim in [
            "maxside=2,polyside=6,polywait=200,polyframes=0,ncallee=0",
            "maxside=2,polyside=6,polywait=1,polyframes=9,ncallee=0",
        ] {
            let mut j = Job::new("po_poly", trace).opts("+verify");
            j.limits = lim.into();
            jobs.push(j);
        }
        jobs.push(
            Job::new("po_poly", trace)
                .opts("+exitstorm=3 +verify")
                .limits_s("maxside=2,polyside=6,polywait=1,polyframes=0,ncallee=0"),
        );
        jobs.push(
            Job::new("po_poly", trace)
                .budget(17)
                .limits_s("maxside=2,polyside=6,polywait=1,polyframes=0,ncallee=0"),
        );
        jobs.push(
            Job::new("po_poly", trace)
                .env("RUSTYNAIL_GC_STRESS", "2")
                .limits_s("maxside=2,polyside=6,polywait=1,polyframes=0,ncallee=0"),
        );
        jobs.push(
            Job::new("po_poly", trace)
                .opts("+emurun +verify")
                .limits_s("maxside=2,polyside=6,polywait=1,polyframes=0,ncallee=0"),
        );
    }
    jobs.push(Job::new("po_poly", "t1"));
    for trace in ["always", "on2"] {
        for lim in [
            "maxside=2,polyside=0,polyframes=0,ncallee=0",
            "maxside=2,polyside=6,polywait=1,polyframes=2,ncallee=0",
        ] {
            let mut j = Job::new("po_branch", trace).opts("+verify");
            j.limits = lim.into();
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    for trace in ["always", "on2"] {
        let g = |lim: &str| {
            res.iter()
                .find(|(j, _)| j.prog == "po_branch" && j.trace == trace && j.limits == lim)
                .map(|(_, o)| o.stats.clone())
                .expect("job")
        };
        let (hard, poly) = (
            g("maxside=2,polyside=0,polyframes=0,ncallee=0"),
            g("maxside=2,polyside=6,polywait=1,polyframes=2,ncallee=0"),
        );
        assert!(
            hard.side_installed >= 1,
            "[{trace}] po_branch: {}",
            hard.line()
        );
        assert_eq!(
            poly.side_installed,
            hard.side_installed,
            "[{trace}] branch exits keep the hard cap: {} vs {}",
            poly.line(),
            hard.line()
        );
    }
    let find = |trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "po_poly"
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for trace in ["always", "on2"] {
        let hard = find(trace, "maxside=2,polyside=0,polyframes=0,ncallee=0");
        let poly = find(
            trace,
            "maxside=2,polyside=6,polywait=1,polyframes=0,ncallee=0",
        );
        let wait = find(
            trace,
            "maxside=2,polyside=6,polywait=3,polyframes=0,ncallee=0",
        );
        // (5.4: the granted side traces take the place of others that are then not formed, so only the recordings show the higher cap)
        let raised = if cfg!(rustynail_lua54) {
            poly.side_recorded > hard.side_recorded
        } else {
            poly.side_installed > hard.side_installed
        };
        assert!(
            raised,
            "[{trace}] polyside raises the cap: {} vs {}",
            poly.line(),
            hard.line()
        );
        let never = find(
            trace,
            "maxside=2,polyside=6,polywait=200,polyframes=0,ncallee=0",
        );
        assert!(never.side_installed <= hard.side_installed, "[{trace}] an exit that has not been deferred polywait times gets no side trace beyond the cap: {} vs {}", never.line(), hard.line());
        let shallow = find(
            trace,
            "maxside=2,polyside=6,polywait=1,polyframes=9,ncallee=0",
        );
        assert!(
            shallow.side_installed <= hard.side_installed,
            "[{trace}] no exit lies in 9 inlined frames: {} vs {}",
            shallow.line(),
            hard.line()
        );
        assert!(
            poly.side_installed >= wait.side_installed,
            "[{trace}] polywait delays: {} vs {}",
            poly.line(),
            wait.line()
        );
    }
}

/// N3b: `setmetatable(t, mt)` is a recorded `SETMT` intrinsic and `return setmetatable(...)` / `return <recorded native>(...)` is a
/// call plus a return. The programs run with the interpreter's output in every mode (verify, exit storms, register eviction, emulator,
/// GC stress 2, without the loop optimiser / forwarding, small budgets): metatables present / protected
/// / with `__gc` / `__index` chains, nil metatables, wrong argument kinds (the interpreter's error texts), coroutines, the collector
/// barrier. Detector of the mutants `setmt_protect_skip`, `setmt_gc_skip`, `setmt_barrier_skip` and `setmt_result_mt`.
#[test]
fn setmt_programs() {
    let mut jobs = Vec::new();
    for p in [
        "n3b_setmt",
        "n3b_setmt_err",
        "n3b_setmt_gc",
        "n3b_setmt_co",
        "n3b_setmt_gc_exit",
        "n3b_setmt_gc_exit2",
        "a1_setmt_old",
    ] {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).opts("-fwd -cse -loop -sink"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
            for gm in ["gen", "inc"] {
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .env("TR_CORE_GCMODE", gm),
                );
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "1")
                        .env("TR_CORE_GCMODE", gm),
                );
                // (the invariant check after every step: a black table that points to a white metatable is found at once)
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .env("RUSTYNAIL_GC_VERIFY", "1")
                        .env("TR_CORE_GCMODE", gm),
                );
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_VERIFY", "1")
                        .env("TR_CORE_GCMODE", gm),
                );
            }
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "n3b_setmt"
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits.is_empty()
        {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
            assert!(
                !o.stats.aborts.contains_key("TailCall") && !o.stats.aborts.contains_key("Diverge"),
                "{}: {}",
                j.prog,
                o.stats.line()
            );
        }
        if (j.prog == "n3b_setmt_gc_exit" || j.prog == "n3b_setmt_gc_exit2")
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits.is_empty()
        {
            // the helper refuses a metatable with `__gc`: every iteration after it appeared leaves the trace
            assert!(
                o.stats.exits >= 300,
                "{}: the trace did not leave at the __gc metatable: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// A1: the barrier of the inline `setmetatable` store. A black table (old in generational mode, traversed in the mark phase of an incremental
/// cycle) gets a fresh white metatable that nothing else references (`tests/vm/gc_17_setmetatable_black_table.lua`); without the barrier the
/// metatable is freed by the cycle and the `__index` lookups afterwards read freed memory or give other results. Unlike `a1_setmt_old`
/// this reaches that state on 5.5 and on 5.4 (under GC stress 2 the 5.4 run of `a1_setmt_old` stores into black tables in the sweep phase
/// only, where the barrier is an optimisation). Detector of the mutant `smi_black_skip`.
#[test]
fn setmt_black_barrier_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(Job::new("a1_setmt_black", trace));
        jobs.push(Job::new("a1_setmt_black", trace).opts("+verify"));
        jobs.push(Job::new("a1_setmt_black", trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new("a1_setmt_black", trace).opts("-fwd -cse -loop -sink"));
        jobs.push(Job::new("a1_setmt_black", trace).env("RUSTYNAIL_GC_STRESS", "2"));
        jobs.push(Job::new("a1_setmt_black", trace).env("RUSTYNAIL_GC_STRESS", "1"));
        // the heap verifier at the program's own collections: a white metatable behind a black table is reported whether or not the program
        // reads it afterwards (on 5.4 the output is the same without the barrier: `smi_black_skip` passed the jobs above)
        jobs.push(Job::new("a1_setmt_black", trace).env("RUSTYNAIL_GC_VERIFY", "1"));
    }
    jobs.push(Job::new("a1_setmt_black", "t1"));
    for o in compare(jobs) {
        let (j, o) = o;
        if j.trace == "always" && j.opts.is_empty() && j.env.is_empty() {
            assert!(
                o.stats.installed >= 1 && o.stats.entered >= 1,
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// The inline `#t` of traces (`TLEN`) and of tier 1 (`LEN`): stack push / pop, stale hints, holes, hash-part integers, array boundaries, `__len`,
/// no array part, a metatable appearing in mid-loop, in every trace mode and with the collector stressed. Detector of the mutants
/// `tlen_inline_prev_skip`, `tlen_inline_next_skip`, `tlen_inline_dummy_skip` and `tlen_inline_mt_skip` (the last one tier 1 only).
#[test]
fn tlen_inline_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(Job::new("tlen_inline", trace).opts("+verify"));
        jobs.push(Job::new("tlen_inline", trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new("tlen_inline", trace).opts("+exitstorm=7 +verify +randra=5"));
        jobs.push(Job::new("tlen_inline", trace).budget(17));
        jobs.push(Job::new("tlen_inline", trace).opts("-loop"));
        jobs.push(Job::new("tlen_inline", trace).opts("-fwd -cse -loop -sink"));
        jobs.push(Job::new("tlen_inline", trace).opts("+emurun +verify"));
        jobs.push(Job::new("tlen_inline", trace).env("RUSTYNAIL_GC_STRESS", "2"));
    }
    jobs.push(Job::new("tlen_inline", "t1"));
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// 5.4 (C63): array accesses of a table whose `BITRAS` bit is clear are recorded as a guard on the flag byte instead of an `ATOUCH`; loops on
/// tables with and without the bit, a loop whose own `#t` / `table.remove` sets it mid-recording (the recording is dropped and redone with
/// plain touches), in every trace mode against the interpreter. On 5.5 the program is an ordinary array workload.
#[test]
fn alimit_guard_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(Job::new("alimit_guard", trace).opts("+verify"));
        jobs.push(Job::new("alimit_guard", trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new("alimit_guard", trace).opts("+exitstorm=7 +verify +randra=5"));
        jobs.push(Job::new("alimit_guard", trace).budget(17));
        jobs.push(Job::new("alimit_guard", trace).opts("-loop"));
        jobs.push(Job::new("alimit_guard", trace).opts("-fwd -cse -loop -sink"));
        jobs.push(Job::new("alimit_guard", trace).opts("+emurun +verify"));
        jobs.push(Job::new("alimit_guard", trace).env("RUSTYNAIL_GC_STRESS", "2"));
    }
    jobs.push(Job::new("alimit_guard", "t1"));
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// 5.4: `#t` found by the inline binary search below the array limit (`tests/vm/tables_25_len54_search.lua`), against the interpreter in every
/// mode. Detector of the mutant `tlen_search54_bound_skip` (5.4: a border above half of the array is the helper's, which moves the limit).
#[test]
fn len54_search_program() {
    let prog = format!(
        "@{}/../../tests/vm/tables_25_len54_search.lua",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(Job::new(&prog, trace).opts("+verify"));
        jobs.push(Job::new(&prog, trace));
        jobs.push(Job::new(&prog, trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new(&prog, trace).opts("+exitstorm=7 +verify +randra=5"));
        jobs.push(Job::new(&prog, trace).env("RUSTYNAIL_GC_STRESS", "2"));
        // (the emulator's model `#t` is the first border, which 5.4's limit does not give for a table with holes)
    }
    compare(jobs.into_iter().map(|j| j.seed(0)).collect());
}

/// `table.move(t, f, e, d, t)` whose destination range grows the array: the recorder copies the values it read before the first store (a
/// re-read after the `TSET` insertion read overwritten elements: the lockstep model aborted under `+verify`, jit-diff set `br` seeds 61 / 135 /
/// 183). Mutant `tmove_no_preread` is the nearby one (pre-read dropped).
#[test]
fn move_grow_same_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(Job::new("move_grow_same", trace).opts("+verify"));
        jobs.push(Job::new("move_grow_same", trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new("move_grow_same", trace).budget(17));
        jobs.push(Job::new("move_grow_same", trace).opts("-loop"));
        jobs.push(Job::new("move_grow_same", trace).env("RUSTYNAIL_GC_STRESS", "2"));
    }
    compare(jobs);
}

/// F1: the folds and intrinsics of F1 (`x ^ 2` as a product, `math.sin` / `cos` / `exp` / `log`, `math.min` / `math.max` of three or more
/// arguments, `string.len` / `s:len()`) and the carried `next` index (`pairs` / `next` order, assigning nil to existing fields, stale hints,
/// nested and interleaved traversals, errors) in every trace mode against the interpreter. Detector of the
/// mutants `f1_pow_any`, `f1_minmax_order`, `f1_strlen_off`, `f1_log_base`.
#[test]
fn f1_programs() {
    let mut jobs = Vec::new();
    for p in ["f1_folds", "f1_next_hint"] {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).opts("-fwd -cse -loop -sink"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
            for gm in ["gen", "inc"] {
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .env("TR_CORE_GCMODE", gm),
                );
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "1")
                        .env("TR_CORE_GCMODE", gm),
                );
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_VERIFY", "1")
                        .env("TR_CORE_GCMODE", gm),
                );
            }
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "f1_folds"
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits.is_empty()
        {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
            assert!(
                !o.stats.aborts.contains_key("Diverge"),
                "{}: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// K1: mixed integer / float `math.min` / `math.max` (the recorded compare is the guard and the result takes the type of the winning branch;
/// ties, NaN, signed zeros, integers beyond 2^53) and `table.remove(t, pos)` (unrolled shift, queue pops, bounds errors, late metatables) in every
/// trace mode against the interpreter. Detector of the mutants `k1_mix_take_a`, `k1_mix_le`, `k1_trm_len_guard_skip`, `k1_trm_pos_guard_skip`,
/// `k1_trm_shift_off`, `k1_trm_last_keep`.
#[test]
fn k1_programs() {
    let mut jobs = Vec::new();
    for p in ["k1_mixed_minmax", "k1_tremove"] {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).opts("-fwd -cse -loop -sink"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
            for gm in ["gen", "inc"] {
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .env("TR_CORE_GCMODE", gm),
                );
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_VERIFY", "1")
                        .env("TR_CORE_GCMODE", gm),
                );
            }
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.limits.is_empty() {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
            assert!(
                !o.stats.aborts.contains_key("Diverge"),
                "{}: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// A1: the `NEWREF` of a constant key into a table the trace allocated is a few stores at nodes known at record time (A1): the
/// constructor shapes of `a1_inline_newref` (1 to 7 keys with collisions, 9 keys, array parts, collectable values, a type change in the
/// middle of a constructor, metatables built by constructors, an integer key between the insertions, rehash and deletion) in every
/// trace mode against the interpreter. Detector of the mutants `nr_key_skip`, `nr_next_skip`,
/// and `nr_flags_skip`.
#[test]
fn a1_inline_newref() {
    let mut jobs = Vec::new();
    let p = "a1_inline_newref";
    for trace in ["always", "on2"] {
        jobs.push(Job::new(p, trace).opts("+verify"));
        jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
        jobs.push(Job::new(p, trace).budget(17));
        jobs.push(Job::new(p, trace).opts("-loop"));
        jobs.push(Job::new(p, trace).opts("-fwd -cse -loop -sink"));
        jobs.push(Job::new(p, trace).opts("+emurun +verify"));
        jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
        for gm in ["gen", "inc"] {
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("TR_CORE_GCMODE", gm),
            );
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", "1")
                    .env("TR_CORE_GCMODE", gm),
            );
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_GC_VERIFY", "1")
                    .env("TR_CORE_GCMODE", gm),
            );
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_VERIFY", "1")
                    .env("TR_CORE_GCMODE", gm),
            );
        }
    }
    jobs.push(Job::new(p, "t1"));
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.limits.is_empty() {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

const S4_LIST: &[&str] = &[
    "s4_two_keys",
    "s4_nbody_like",
    "s4_extra_keys",
    "s4_nil_readd",
    "s4_insert_midloop",
    "s4_insert_every_iter",
    "s4_many_instances",
    "s4_fresh_tables",
    "s4_gc_deadkey",
    "s4_weak",
    "s4_sizes",
    "s4_shrink",
    "s4_meta",
    "s4_alternate",
    "s4_late_id",
    "s4_next_pairs",
    "s4_tableops",
    "s4_coro",
    "s4_hooks",
    "s4_errors",
    "s4_strkeys",
];

/// S4 (`shapemin`, default 3): a node vector whose guard covers fewer than three distinct keys gets no guard in the assembly (its `HREFK`s compare their keys), the others
/// keep it: every program in every trace mode equals the interpreter at the default, and at `shapemin=1..4`. Detector of the mutant `shape_drop_keeps_cover` (the `HREFK`s of
/// a dropped guard stay covered: a key at another node of a table of another layout is read from the wrong node).
#[test]
fn s4_shapemin_programs() {
    let mut jobs = Vec::new();
    for p in S4_LIST {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).limits_s("shapeguard=1").opts("+verify"));
            jobs.push(Job::new(p, trace).limits_s("shapeguard=1"));
            for m in ["shapemin=1", "shapemin=2", "shapemin=4"] {
                jobs.push(Job::new(p, trace).limits_s(m));
            }
            jobs.push(
                Job::new(p, trace)
                    .limits_s("shapeguard=1")
                    .opts("+exitstorm=3 +verify"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("shapeguard=1")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    // (`table.insert` into a table with hash fields diverges in the recorder's lockstep model, as in `s4_shape_guard_programs`)
    jobs.retain(|j| !(j.prog == "s4_tableops" && j.opts.contains("+verify")));
    compare(jobs);
}

/// The number after `key` in the `[trace] shape:` summary line of a child's stderr (0 when absent).
fn shape_stat(stderr: &str, key: &str) -> u64 {
    stderr
        .lines()
        .find(|l| l.starts_with("[trace] shape:"))
        .and_then(|l| l.split(key).nth(1))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// S4 (`shapeguard=1`): the `HREFK`s of a table are covered by one `HSHAPE` guard on the layout id of its node vector and skip the key compare. Programs
/// with objects built identically, with other extra keys and insertion orders, fields deleted and re-added, keys added mid-loop, recycled nodes after a
/// collection, weak tables, tables of 7 / 8 / 9 / 16 / 17 fields, shrinking tables, `__index` tables, instances in alternating order, ids that are computed
/// after the trace was recorded, `next` with insertions, `table.insert` / `remove` / `move`, coroutines, hooks, errors and strings freed and re-created at the
/// same address, in every trace mode, with exit storms, verification and the collector under stress, against the interpreter. Detector of the mutants
/// `shape_guard_skipped`, `shape_id_reuse` and (with the IR test of `tr_record`) `shape_stale_across_rehash`.
#[test]
fn s4_shape_guard_programs() {
    let mut jobs = Vec::new();
    let l = "shapeguard=1,shapemin=0";
    for p in S4_LIST {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).limits_s(l).opts("+verify"));
            jobs.push(Job::new(p, trace).limits_s(l));
            jobs.push(Job::new(p, trace).limits_s(l).opts("+exitstorm=3 +verify"));
            jobs.push(
                Job::new(p, trace)
                    .limits_s(l)
                    .opts("+exitstorm=7 +verify +randra=5"),
            );
            jobs.push(Job::new(p, trace).limits_s(l).budget(17));
            jobs.push(Job::new(p, trace).limits_s(l).opts("-loop"));
            jobs.push(Job::new(p, trace).limits_s(l).opts("-fwd -cse -loop -sink"));
            jobs.push(
                Job::new(p, trace)
                    .limits_s(l)
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            for gm in ["gen", "inc"] {
                jobs.push(
                    Job::new(p, trace)
                        .limits_s(l)
                        .env("RUSTYNAIL_GC_STRESS", "1")
                        .env("TR_CORE_GCMODE", gm),
                );
                jobs.push(
                    Job::new(p, trace)
                        .limits_s(l)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .env("RUSTYNAIL_GC_VERIFY", "1")
                        .env("TR_CORE_GCMODE", gm),
                );
            }
        }
        jobs.push(Job::new(p, "always").limits_s(l).opts("+emurun +verify"));
        jobs.push(Job::new(p, "always").limits_s("shapeguard=1,shapemin=0,hkaddr=0"));
        jobs.push(Job::new(p, "always"));
        jobs.push(Job::new(p, "t1"));
    }
    // `table.insert(t, k)` into a table that has hash fields diverges in the recorder's lockstep model on `main` too (TR17: "table 2 node N: VM 1, IR 3" after
    // the first call; not caused by S4, reproduced with the knob off on the parent commit): its jobs run without `+verify`
    jobs.retain(|j| !(j.prog == "s4_tableops" && j.opts.contains("+verify")));
    compare(jobs);
}

/// S4: the shape guard is effective on identical objects (one id for the five bodies, the ids of the other four filled by the handler, no demotion) and a
/// loop that gives its table a new layout every iteration, or reads fifty different layouts, makes a bounded number of handler exits (the budget of fills,
/// `shapedemote`, 16 here: no storm, a handler call per iteration would be 1500 fills) and is never re-recorded because of it. Detector of the mutants
/// `shape_demote_never` (the budget never ends), `shape_nofill_ignored` (the cold path calls the handler after the budget) and `shape_miss_counts_hot` (a zero-id miss
/// counts towards hotness: side traces form on the shape guard).
#[test]
fn s4_shape_guard_effectiveness_and_demotion() {
    let l = "shapeguard=1,shapemin=0";
    let lb = "shapeguard=1,shapemin=0,shapedemote=16";
    let jobs = vec![
        Job::new("s4_nbody_like", "always").limits_s(l),
        Job::new("s4_nbody_like", "on2").limits_s(l),
        Job::new("s4_insert_every_iter", "always").limits_s(lb),
        Job::new("s4_insert_every_iter", "on2").limits_s(lb),
        Job::new("s4_many_instances", "always").limits_s(lb),
        Job::new("s4_late_id", "always").limits_s(lb),
        Job::new("s4_fresh_tables", "always").limits_s(l),
        Job::new("s4_fresh_tables", "on2").limits_s(l),
    ];
    let res = compare(jobs);
    for (j, o) in &res {
        let (ids, fills, dem) = (
            shape_stat(&o.stderr, "ids made "),
            shape_stat(&o.stderr, "filled by the handler "),
            shape_stat(&o.stderr, "demoted "),
        );
        if j.prog == "s4_fresh_tables" {
            // thirty tables, one id: the first visit of each leaves through the handler (a fill) and counts as nothing
            let exits: u64 = o
                .stderr
                .lines()
                .find_map(|l| l.strip_prefix("[trace] exits "))
                .and_then(|r| r.split_whitespace().next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(u64::MAX);
            assert!(
                (20..=30).contains(&fills) && dem == 0 && exits <= 10,
                "{}: ids {ids} fills {fills} demoted {dem} exits {exits}\n{}",
                j.tag(),
                tail(&o.stderr)
            );
        } else if j.prog == "s4_nbody_like" {
            assert!(
                ids >= 1 && (1..=8).contains(&fills) && dem == 0,
                "{}: ids {ids} fills {fills} demoted {dem}\n{}",
                j.tag(),
                tail(&o.stderr)
            );
            // the same run without the knob: the shape guard adds no hot exit and no side trace of its own
            let mut b = j.clone();
            b.limits = "shapeguard=0".into();
            let (_, ob) = compare(vec![b]).remove(0);
            let line = |e: &str, key: &str| {
                e.lines()
                    .find(|l| l.contains(key))
                    .unwrap_or("")
                    .to_string()
            };
            let hot = |e: &str| -> u64 {
                line(e, "hot exits:")
                    .split("other ")
                    .nth(1)
                    .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0)
            };
            assert!(
                hot(&o.stderr) <= hot(&ob.stderr),
                "{}: the shape guard added hot exits: {} vs {}",
                j.tag(),
                line(&o.stderr, "hot exits:"),
                line(&ob.stderr, "hot exits:")
            );
        } else {
            assert!(
                (1..=16).contains(&fills) && dem == 0,
                "{}: ids {ids} fills {fills} demoted {dem}: the budget of fills did not bound the handler exits\n{}",
                j.tag(),
                tail(&o.stderr)
            );
        }
    }
}

/// F4: bytecode-liveness pruning of the dead numeric temporaries of snapshots (`snapprune=1`, docs/JIT_TRACE.md TR3 / D7): expressions with
/// temporaries live across guards and exits, calls, varargs, loops, coroutines, errors, hooks (the named locals stay exact), collectables kept
/// alive by dead slots and nbody-like float code, in every trace mode against the interpreter. Detector of the mutants `prune_live_temp`,
/// `prune_local`, `prune_collectable`, `prune_loop_carried` and `prune_after_call`.
#[test]
fn f4_prune_programs() {
    let progs = [
        "jit_f4_temps_exits",
        "jit_f4_calls",
        "jit_f4_varargs",
        "jit_f4_loops",
        "jit_f4_hooks",
        "jit_f4_coro",
        "jit_f4_errors",
        "jit_f4_gc",
        "jit_f4_nbody",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).limits_s("snapprune=1").opts("+verify"));
            jobs.push(Job::new(p, trace).limits_s("snapprune=1"));
            jobs.push(
                Job::new(p, trace)
                    .limits_s("snapprune=1")
                    .opts("+exitstorm=3 +verify"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("snapprune=1")
                    .opts("+exitstorm=7 +verify +randra=5"),
            );
            jobs.push(Job::new(p, trace).limits_s("snapprune=1").opts("-loop"));
            jobs.push(
                Job::new(p, trace)
                    .limits_s("snapprune=1")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("snapprune=1")
                    .env("RUSTYNAIL_GC_STRESS", "1")
                    .env("RUSTYNAIL_GC_VERIFY", "1"),
            );
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        // (the coroutine program yields through native frames: its traces abort, it only checks the results)
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() && j.prog != "jit_f4_coro"
        {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// G1 (`guarddiet`): side traces inherit the entry state of the whole chain, links to a guard-free second entry skip the room checks the
/// chain proves, and the writeback skips the tag stores of the inherited slots. The programs change the types of the slots the side traces
/// never touch between activations, store to a slot the root guards, recurse towards the stack limit, run under hooks, coroutines, GC
/// pressure and errors; every mode equals the interpreter. Detector of the mutants `entry2_transitive_stale`, `entry_inherit_wrong_slot`
/// and `room_skip_bigger_frame`.
#[test]
fn g1_guard_diet_programs() {
    let progs = [
        "g1_nested_types",
        "g1_mid_store",
        "g1_room_deep",
        "g1_hooks_coro_gc_err",
        "g1_stack_limit",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            for lim in ["guarddiet=1", "guarddiet=0"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).limits_s(lim).opts("+verify"));
                jobs.push(
                    Job::new(p, trace)
                        .limits_s(lim)
                        .opts("+exitstorm=3 +verify"),
                );
                jobs.push(Job::new(p, trace).limits_s(lim).budget(17));
                jobs.push(Job::new(p, trace).limits_s(lim).opts("-loop"));
            }
            if p == "g1_stack_limit" {
                continue; // (200000 frames: too slow under the stress modes)
            }
            jobs.push(
                Job::new(p, trace)
                    .limits_s("guarddiet=1")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("guarddiet=1")
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
            );
        }
    }
    let res = compare(jobs);
    for p in ["g1_nested_types", "g1_mid_store"] {
        let side = res
            .iter()
            .filter(|(j, _)| j.prog == p && j.trace == "always" && j.opts.is_empty())
            .map(|(_, o)| o.stats.side_installed)
            .max()
            .unwrap_or(0);
        assert!(side >= 1, "{p}: no side trace was installed");
    }
}

/// K5: the hoisted entry checks of a side trace with carried loads sit behind its `BUDGET` charge and their snapshot names the carried slots. The count
/// identity (`fetches + insns == off`) at the budgets that end the stays at different places, and the output, with the shipped limits and with
/// every carry knob on (mutant `entry_checks_before_budget`).
#[cfg(feature = "t15_oracle")]
#[test]
fn r1_entry_check_budget() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for b in [17, 100, 150, 190, 196, 200, 204, 250] {
            for lim in ["", "regcarry=1,carrymin=1,carrylive=0,sidemin=0"] {
                let mut j = Job::new("r1_entry_budget", trace).limits_s(lim);
                j.budget = Some(b);
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let n = jobs.len();
    let res = run_all(jobs);
    let bad: Vec<String> = res
        .iter()
        .filter_map(|(j, o)| ident_check(o).err().map(|e| format!("{}: {e}", j.tag())))
        .collect();
    assert!(
        bad.is_empty(),
        "{} of {n} identity failures:\n{}",
        bad.len(),
        bad.join("\n")
    );
    let mut cmp = Vec::new();
    for trace in ["always", "on2"] {
        for opts in ["+verify", "+exitstorm=3 +verify"] {
            cmp.push(
                Job::new("r1_entry_budget", trace)
                    .opts(opts)
                    .limits_s("regcarry=1,carrymin=1,carrylive=0,sidemin=0"),
            );
        }
    }
    compare(cmp);
}

/// R1 (`regcarry`): register-carrying transitions. Nested loops whose inner loop is the root trace and whose outer iteration is a side trace that
/// links back into it; values travel in registers over exits and links (exits only, links only, both: `regcarry=2 / 3 / 1`) and the programs observe the stack
/// after exits: errors read with `debug.getlocal`, count hooks, GC steps, coroutine yields, type changes of carried slots, spill slots. Every mode equals the
/// interpreter. Detector of the mutants `carry_*`.
#[test]
fn r1_regcarry_programs() {
    let progs = [
        "r1_nbody_pairs",
        "r1_type_flip",
        "r1_type_flip_call",
        "r1_error_locals",
        "r1_hook_locals",
        "r1_gc_coroutine",
        "r1_many_slots",
        "r1_copy_slots",
        "r1_live_many",
        "r1_live_flip",
        "r1_callee_upval",
        "r1_callee_alt",
        "r1_callee_open",
        "r1_callee_coro",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            for lim in [
                "regcarry=1",
                "regcarry=1,carrymin=1,carrylive=0",
                "regcarry=1,carrymin=1,carrylive=0,sidemin=0",
                "regcarry=2",
                "regcarry=3,carrymin=1,carrylive=0",
                "regcarry=0",
            ] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).limits_s(lim).opts("+verify"));
                jobs.push(
                    Job::new(p, trace)
                        .limits_s(lim)
                        .opts("+exitstorm=3 +verify"),
                );
                jobs.push(Job::new(p, trace).limits_s(lim).budget(17));
            }
            jobs.push(
                Job::new(p, trace)
                    .limits_s("regcarry=1,carrymin=1,carrylive=0")
                    .opts("-loop"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("regcarry=1,carrymin=1,carrylive=0")
                    .opts("+randra=3"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("regcarry=1,carrymin=1,carrylive=0")
                    .opts("+wb"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("regcarry=1")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
        jobs.push(
            Job::new(p, "always")
                .limits_s("regcarry=1")
                .env("RUSTYNAIL_GC_STRESS", "1"),
        );
    }
    // the two programs that observe the stack behind the carry path of an exit stub. `on` (the default exit threshold) leaves an exit in the
    // interpreter for some exits, so the stub's `stale` store is what the program reads (`carry_dense_skip`, `carry_no_stale_flag`); with
    // `slink=0,dlink=0` a side trace is entered through the stub's carry path and not through its link entry, which is where a tag the stack
    // lacks is stored (`carry_exit_tag_skip`)
    for p in ["r1_stale_exit", "r1_demoted_slot"] {
        for trace in ["on", "on2", "always"] {
            for lim in [
                "regcarry=1,carrymin=1,carrylive=0,sidemin=0",
                "regcarry=1,carrymin=1,carrylive=0,sidemin=0,slink=0,dlink=0",
            ] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).limits_s(lim).opts("+verify"));
            }
        }
    }
    let res = compare(jobs);
    for p in ["r1_nbody_pairs", "r1_live_many"] {
        let side = res
            .iter()
            .filter(|(j, _)| {
                j.prog == p && j.trace == "always" && j.opts.is_empty() && j.limits == "regcarry=1"
            })
            .map(|(_, o)| o.stats.side_installed)
            .max()
            .unwrap_or(0);
        assert!(side >= 1, "{p}: no side trace was installed");
    }
}

/// H1 (`hkaddr`): hash-field loads and stores through the `HREFK` address folded into the access (`[node + idx * 24 + field]`, no `lea`):
/// every field position of a node vector, tables with the same fields in another node order (the key guards fail, side traces take over),
/// field types changing, nil / deleted fields, rehashes, `__index` classes, `__newindex`, an nbody-like pair loop; every mode equals the
/// interpreter with the fold on and off. Detector of the mutant `hrefk_fold_wrong_disp`.
#[test]
fn h1_hkaddr_programs() {
    let progs = [
        "h1_field_positions",
        "h1_index_chain",
        "h1_nbody_like",
        "h1_store_kinds",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            for lim in ["hkaddr=1", "hkaddr=0"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).limits_s(lim).opts("+verify"));
                jobs.push(
                    Job::new(p, trace)
                        .limits_s(lim)
                        .opts("+exitstorm=3 +verify"),
                );
                jobs.push(Job::new(p, trace).limits_s(lim).budget(17));
                jobs.push(Job::new(p, trace).limits_s(lim).opts("-loop"));
            }
            jobs.push(
                Job::new(p, trace)
                    .limits_s("hkaddr=1")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    compare(jobs);
}

/// C1: the callee identity guard of calls through an upvalue (an alias of `math.sqrt`, a Lua function, an open upvalue of a running frame,
/// a closed one, `debug.setupvalue`, a reassigned global): every replacement of the callee (another function, `nil`, a table with `__call`)
/// takes effect at the next call. Detector of the mutants `calleeguard_dropped` and `calleeguard_stale_across_call` (and the existing
/// `callee_guard_skip` family).
#[test]
fn c1_callee_programs() {
    let progs = [
        "c1_upvalue_callee",
        "c1_callee_midloop",
        "c1_open_closed",
        "c1_lua_callee",
        "h1_nbody_like",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace));
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
        }
    }
    compare(jobs);
}

/// F5: `HSTORE` into an existing field takes the `__newindex` guard of the table instead of the old-value check (`hstoreguard=1`):
/// tables without a metatable, with a metatable lacking `__newindex`, with `__newindex` as a function and as a table; nil and non-nil
/// slots; a metatable changed between iterations (`setmetatable`, a call in the middle, the metatable's own `__newindex` field);
/// nil-then-store; nbody-like float updates. Detector of the mutants `hstore_nomt_check_skipped`, `hstore_mt_stale` and
/// `hstore_known_nonnil_wrong`.
#[test]
fn f5_hstore_guard_programs() {
    let progs = [
        "jit_f5_kinds",
        "jit_f5_setmt_midloop",
        "jit_f5_mt_mutated",
        "jit_f5_nil_then_store",
        "jit_f5_nbody_like",
        "jit_f5_known_nil",
        "jit_f5_stale_mt",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).limits_s("hstoreguard=1").opts("+verify"));
            jobs.push(Job::new(p, trace).limits_s("hstoreguard=1"));
            jobs.push(
                Job::new(p, trace)
                    .limits_s("hstoreguard=1")
                    .opts("+exitstorm=3 +verify"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("hstoreguard=1")
                    .opts("+exitstorm=7 +verify +randra=5"),
            );
            jobs.push(Job::new(p, trace).limits_s("hstoreguard=1").opts("-loop"));
            jobs.push(
                Job::new(p, trace)
                    .limits_s("hstoreguard=1")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// S1: hot guard exits inside inlined frames (plain, tail and metamethod frames, depth 1..4, closures of one prototype with different
/// upvalues, result adjustments, errors with tracebacks, a coroutine, stack growth under virtual frames, a hook installed in the middle,
/// eight-way branching, argument type changes, vararg frames that are kept out) get side traces whose frames stay virtual: the
/// results equal the interpreter's in every mode (and at least six side traces are installed). Detector of the
/// S1 mutants (frame cells, virtual restore, recorder seeding, count model of a mid-frame start).
#[test]
fn s1_frame_side_programs() {
    let mut jobs = Vec::new();
    let p = "s1_frame_sides";
    for trace in ["always", "on2"] {
        jobs.push(Job::new(p, trace).opts("+verify"));
        jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
        jobs.push(Job::new(p, trace).budget(3));
        jobs.push(Job::new(p, trace).budget(17));
        jobs.push(Job::new(p, trace).opts("-loop"));
        jobs.push(Job::new(p, trace).opts("-fwd -cse -loop -sink"));
        jobs.push(Job::new(p, trace).opts("+emurun +verify"));
        // (+emuverify: every exit goes through the handler, which unwinds the frames of an exit that has a side trace)
        jobs.push(Job::new(p, trace).opts("+emuverify"));
        jobs.push(Job::new(p, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
        jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
        for gm in ["gen", "inc"] {
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("TR_CORE_GCMODE", gm),
            );
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", "1")
                    .env("TR_CORE_GCMODE", gm),
            );
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_GC_VERIFY", "1")
                    .env("TR_CORE_GCMODE", gm),
            );
        }
        // (BUNDLE-M: `siderooms=0` is the control where a side trace that needs more room than its parent guarantees is refused; the mutant `fside_room_ignored` still survives, see docs/JIT_TESTING.md)
        for l in [
            "maxside=2",
            "maxdepth=2",
            "nest=2",
            "unroll=0",
            "siderooms=0",
            "siderooms=0,maxdepth=2",
        ] {
            let mut j = Job::new(p, trace);
            j.limits = l.into();
            jobs.push(j);
        }
    }
    jobs.push(Job::new(p, "t1"));
    let res = compare(jobs);
    let with = res
        .iter()
        .find(|(j, _)| {
            j.trace == "always" && j.limits.is_empty() && j.opts == "+verify" && j.env.is_empty()
        })
        .map(|(_, o)| (o.stats.side_installed, o.stats.side_framed))
        .expect("job");
    assert!(with.0 >= 6, "s1_frame_sides: the exits inside inlined frames got no side traces: {} side traces installed", with.0);
    // (the other exits of the program get side traces too: only the recordings started inside inlined frames show the mutant `frame_side_never`)
    assert!(
        with.1 >= 3,
        "s1_frame_sides: no side recording started inside inlined frames: {} framed starts",
        with.1
    );
}

/// N3b: a loop whose metamethod allocates/// N3b: a loop whose metamethod allocates (the collector steps every few dozen iterations; each step is an allocation exit of the trace,
/// which the interpreter serves) keeps running in the trace: the exit-storm rule does not take periodic exits for a storm (the room
/// between collector steps is large), the monitor's entry back-off does not outlive the trace's installation, and the exit re-arms the
/// loop tick so the next back-edge enters again. (Policy code, no mutants: `alloc_storm` room check, `Mon::reset` at install, `arm_tick_next`.)
#[test]
fn mm_alloc_loop_stays_in_the_trace() {
    for gm in ["gen", "inc"] {
        let mut j = Job::new("n3b_mm_alloc", "on2").env("TR_CORE_GCMODE", gm);
        j.opts = "".into();
        let r = compare(vec![j]).remove(0).1;
        assert!(
            r.stats.installed >= 1 && r.stats.ineffective == 0 && r.stats.blacklisted == 0,
            "n3b_mm_alloc [{gm}]: the trace was flushed as ineffective: {}",
            r.stats.line()
        );
        // (BUNDLE-A item 1: a generational run steps the collector several times less often with the larger nursery: 144 allocation exits
        // and 145 entries instead of at least 300; a loop that does not get back into the trace has a handful of entries)
        assert!(r.stats.entered >= 100, "n3b_mm_alloc [{gm}]: the loop did not get back into the trace after the allocation exits: {}", r.stats.line());
    }
}

/// N3: the instruction count identity (9.5) holds for the metamethod programs: the `MMBIN*` behind a failed arithmetic instruction is one
/// fetched instruction that tier 1 never fetches. Detector of the mutant `mm_follower_free`.
#[cfg(feature = "t15_oracle")]
#[test]
fn mm_count_identity() {
    let mut jobs = Vec::new();
    for p in [
        "n3_mm_arith",
        "n3_mm_swap",
        "n3_mm_err",
        "n3_mm_exit",
        "n3_mm_cmp",
        "n3_mm_idx",
        "n3_mm_idx2",
    ] {
        for b in [None, Some(3), Some(17)] {
            for (t, o) in [("always", ""), ("always", "+exitstorm=7"), ("on2", "")] {
                let mut j = Job::new(p, t).opts(o);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let n = jobs.len();
    let res = run_all(jobs);
    let bad: Vec<String> = res
        .iter()
        .filter_map(|(j, o)| ident_check(o).err().map(|e| format!("{}: {e}", j.tag())))
        .collect();
    assert!(
        bad.is_empty(),
        "{} of {n} identity failures:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// The nests `for r = 1, N do for i, v in ipairs(t) do ... end end` (and `pairs`) stay in traces: the outer loop records the call of
/// `ipairs` / `pairs`, `TFORPREP` and the first iteration and links to the inner loop's trace; the end of the inner loop is a side trace
/// that continues behind it and links back to the outer loop. Before N7 the outer head aborted `CFunc`, went `Black` and the nest rule
/// flushed the inner trace. Detector of the mutant `tnext_key_site_type` (the traversal end of a `pairs` loop was a type-guard exit: the
/// trace was flushed and re-recorded for ever) and of a regression of the nest rule.
#[test]
fn gfor_nest_stays_in_traces() {
    // (K3b: `typesides=0` is the row that detects `tnext_key_site_type`: with the shipped `typesides=1` a type-guard exit gets a side trace and the
    // misclassified traversal end is not observable in these counters)
    // (BUNDLE-H: with `tnextinl` the traversal loop peels and the misclassified end is no longer visible in these counters: the `typesides=0` rows also run without it)
    for (trace, lim) in [
        ("always", ""),
        ("on2", ""),
        ("always", "typesides=0"),
        ("on2", "typesides=0"),
        ("always", "typesides=0,tnextinl=0"),
        ("on2", "typesides=0,tnextinl=0"),
    ] {
        let r = compare(vec![Job::new("n7_nest_hot", trace)
            .opts("+verify")
            .limits_s(lim)])
        .remove(0)
        .1;
        assert!(
            r.stats.aborts.get("CFunc").copied().unwrap_or(0) == 0,
            "n7_nest_hot [{trace}]: CFunc aborts: {}",
            r.stats.line()
        );
        // (`exits` counts the exits that a side trace takes over: the figure to watch is that no head went `Black`, nothing was flushed
        // for another reason than the end of the run, and every loop end has its side trace)
        assert!(
            r.stats.blacklisted == 0 && r.stats.rerecord == 0 && r.stats.entered >= 1,
            "n7_nest_hot [{trace}]: a head of the nests went Black / was re-recorded: {}",
            r.stats.line()
        );
        assert!(
            r.stats.side_installed >= 3,
            "n7_nest_hot [{trace}]: no side trace behind the loop end: {}",
            r.stats.line()
        );
    }
}

/// `t[k] = (t[k] or 0) + 1` with a computed key: the programs run with the interpreter's output in every mode (verify, exit storms,
/// register eviction, emulator, GC stress 2, without the loop optimiser / forwarding, small budgets, `HREFV` off).
/// Detector of the mutants `alias_hrefv_as_no` (two refs of one string: a store forwarded past a load of the same key),
/// `alias_hrefv_key_as_must` (two keys of one table taken for one location) and `hrefv_meta_skip` (a present nil-valued key
/// read after a metatable with `__index` appeared).
#[test]
fn dynamic_key_programs() {
    let mut jobs = Vec::new();
    for p in ["n6_dynkey_basic", "n6_dynkey_shape"] {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).opts("-fwd -cse -sink"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_JIT_HREFV", "0"));
            // (K3b: `dynmask=0` is the lsizenode-guarded form of `HREFV`, the path of the mutants `hrefv_meta_skip` / `hrefv_mask_off_by_one`; the shipped `dynmask=1` walks differently)
            jobs.push(Job::new(p, trace).opts("+verify").limits_s("dynmask=0"));
            jobs.push(Job::new(p, trace).budget(17).limits_s("dynmask=0"));
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "n6_dynkey_basic"
            && j.trace == "always"
            && j.opts == "+verify"
            && j.env.is_empty()
            && j.limits.is_empty()
        {
            assert!(
                o.stats.installed >= 1 && (o.stats.entered >= 1 || o.stats.exits > 0),
                "{}: no trace ran: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// One trace serves every key: the exits of a loop over 64 / 200 distinct keys stay a handful (a per-key side trace chain would exit
/// thousands of times). Detector of `hrefv_chain_stops_early` and `hrefv_mask_off_by_one` (a key behind another in its chain, or at
/// a main position the wrong mask does not reach, is a run-time miss: an exit).
#[test]
fn dynamic_key_loops_do_not_exit_per_key() {
    let res = compare(vec![
        Job::new("n6_dynkey_hot", "always").opts("+verify"),
        Job::new("n6_dynkey_hot", "always"),
        Job::new("n6_dynkey_hot", "on2"),
        // (K3b: the lsizenode-guarded form `dynmask=0`, where `hrefv_mask_off_by_one` lives)
        Job::new("n6_dynkey_hot", "always")
            .opts("+verify")
            .limits_s("dynmask=0"),
        Job::new("n6_dynkey_hot", "on2").limits_s("dynmask=0"),
    ]);
    for (j, o) in &res {
        assert!(
            o.stats.installed >= 1,
            "{} {}: {}",
            j.prog,
            j.trace,
            o.stats.line()
        );
        assert!(
            o.stats.exits < 60,
            "{} {} {}: too many exits: {}",
            j.prog,
            j.trace,
            j.opts,
            o.stats.line()
        );
    }
}

/// R1: the inline `TAILCALL` of tier 1 and the loop-entry rule of the back-off monitor, in the trace modes
/// `always` / `on2` / `on` with and without `+verify`, `+emurun`, small budgets, exit storms, GC stress 1 and 2 (both collector
/// modes), the stack-move stress, hooks, coroutines. Mutants
/// `tailfast_args_skip`, `tailfast_copy_short`, `tailfast_status_skip`.
#[test]
fn r1_tail_and_call_loops() {
    let mut jobs = Vec::new();
    for p in ["r1_tailcalls", "r1_tail_co", "r1_call_loops"] {
        for trace in ["always", "on2", "on"] {
            jobs.push(Job::new(p, trace));
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
            jobs.push(Job::new(p, trace).budget(3));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "1"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
            for gm in ["gen", "inc"] {
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .env("TR_CORE_GCMODE", gm),
                );
            }
            for l in ["recnat=1"] {
                let mut j = Job::new(p, trace);
                j.limits = l.into();
                jobs.push(j);
            }
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "r1_tailcalls"
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.limits.is_empty()
            && j.budget.is_none()
        {
            assert!(
                o.stats.installed >= 1,
                "{}: no trace installed: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// M1: a tree-walking interpreter shape (mutual recursion `eval` / `exec`, `RETURN` / `TAILCALL` with the close flag, nil array
/// elements, errors, stack overflow, coroutines, hooks) in the trace modes with and without `+verify`, `+emurun`, small budgets,
/// exit storms, GC stress 1 and 2 (both collector modes), the stack-move stress, and the limits `unroll=1/3`, `maxdepth=2` as controls. Mutants `side_stitch_never`, `tailfast_close_skip`, `aload_nil_skip`, `depth_stitch_never`.
#[test]
fn m1_interp_shapes() {
    let mut jobs = Vec::new();
    for p in ["m1_interp", "m1_gfor_inl", "m1_rd", "m1_deep"] {
        for trace in ["always", "on2", "on"] {
            jobs.push(Job::new(p, trace));
            jobs.push(Job::new(p, trace).opts("+verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify"));
            jobs.push(Job::new(p, trace).opts("+exitstorm=7 +verify +randra=5"));
            jobs.push(Job::new(p, trace).budget(3));
            jobs.push(Job::new(p, trace).budget(17));
            jobs.push(Job::new(p, trace).opts("-loop"));
            jobs.push(Job::new(p, trace).limits_s("dynunroll=0"));
            jobs.push(Job::new(p, trace).opts("+emurun +verify"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "2"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", "1"));
            jobs.push(Job::new(p, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove"));
            for gm in ["gen", "inc"] {
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .env("TR_CORE_GCMODE", gm),
                );
            }
            for l in [
                "loopany=1",
                "unroll=1",
                "unroll=3",
                "unroll=3,maxdepth=2",
                "recnat=0",
                "fnroot=1",
                "maxside=64",
            ] {
                let mut j = Job::new(p, trace);
                j.limits = l.into();
                jobs.push(j);
            }
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if (j.prog == "m1_gfor_inl" || j.prog == "m1_rd" || j.prog == "m1_deep")
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.limits.is_empty()
            && j.budget.is_none()
        {
            assert!(
                o.stats.installed >= 1,
                "{}: no trace installed: {}",
                j.prog,
                o.stats.line()
            );
            // M1: the inlining depth limit stitches (`Depth` aborts otherwise), inlined `ipairs` loops record (`Nyi(Tforprep)` otherwise)
            if j.prog == "m1_deep" {
                assert!(
                    o.stats.stitches >= 1,
                    "{}: no stitching trace: {}",
                    j.prog,
                    o.stats.line()
                );
            }
            if !cfg!(rustynail_lua54) {
                assert!(
                    !o.stats.aborts.contains_key("Nyi(Tforprep)"),
                    "{}: TFORPREP aborts: {}",
                    j.prog,
                    o.stats.line()
                );
            }
        }
        if j.prog == "m1_interp"
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.limits.is_empty()
            && j.budget.is_none()
        {
            assert!(
                o.stats.installed >= 1,
                "{}: no trace installed: {}",
                j.prog,
                o.stats.line()
            );
            // (H1: 73 (5.4: 8) before `framemin` refused the one-`RETURN` side traces of inlined frames and `fck` delayed the frame side traces
            // of function-entry / continuation families)
            // M1: side recordings stitch at recursive calls; the `RETURN k`
            // of the evaluators records at all (`Nyi(Return)` otherwise)
            // (K3a: 65 with the old cap `maxside=64`, see the next block; the shipped `maxside=16` installs 37 here)
            assert!(
                o.stats.side_installed >= if cfg!(rustynail_lua54) { 4 } else { 30 },
                "{}: side traces: {}",
                j.prog,
                o.stats.line()
            );
            assert!(
                !o.stats.aborts.contains_key("Nyi(Return)"),
                "{}: RETURN k aborts: {}",
                j.prog,
                o.stats.line()
            );
        }
        if j.prog == "m1_interp"
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.limits == "maxside=64"
            && j.budget.is_none()
        {
            assert!(
                o.stats.side_installed >= if cfg!(rustynail_lua54) { 4 } else { 65 },
                "{}: side traces with maxside=64: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
    // M1 `sidestitch`: side recordings stitch at recursive calls, which the mutant `side_stitch_never` turns into `Recursion` aborts
    // (C43 runner survivor: nothing compared the two)
    let pick = |lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "m1_interp"
                    && j.trace == "always"
                    && j.opts.is_empty()
                    && j.env.is_empty()
                    && j.budget.is_none()
                    && j.limits == lim
            })
            .map(|(_, o)| o.stats.clone())
    };
    // (section 75.7: with `dynunroll=0`; an unrolled inner loop leads side recordings into further recursive calls)
    if let Some(on) = pick("dynunroll=0") {
        let rec = |s: &TStats| s.side_aborts.get("Recursion").copied().unwrap_or(0);
        assert!(
            rec(&on) <= 4,
            "side recordings must stitch at recursive calls instead of aborting `Recursion`: {}",
            on.line()
        );
    }
}

/// BUNDLE-1 matrix: the programs in every trace mode with exit storms, budgets, GC stress and the stack-move stress, once per knob setting
/// (`limits`), against the interpreter run.
fn b1_jobs(progs: &[&str], limits: &[&str]) -> Vec<Job> {
    let mut jobs = Vec::new();
    for p in progs {
        for l in limits {
            for trace in ["always", "on2", "on"] {
                for (opts, budget) in [
                    ("", 0),
                    ("+verify", 0),
                    ("+exitstorm=3 +verify", 0),
                    ("+exitstorm=7 +verify +randra=5", 0),
                    ("", 3),
                    ("", 17),
                    ("-loop", 0),
                ] {
                    let mut j = Job::new(p, trace).opts(opts);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    j.limits = (*l).into();
                    jobs.push(j);
                }
                for gc in ["1", "2"] {
                    let mut j = Job::new(p, trace).env("RUSTYNAIL_GC_STRESS", gc);
                    j.limits = (*l).into();
                    jobs.push(j);
                }
                let mut j = Job::new(p, trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
                j.limits = (*l).into();
                jobs.push(j);
            }
        }
    }
    jobs
}

/// BUNDLE-1 (1): `TrLimits::wgate` (the deterministic start gate: back-edges weighted by the loop's bytecodes) parses, is 0 in the plain
/// configuration, a gate beyond the program's work records nothing and a small one only delays the first recording.
#[test]
fn b1_wgate_gate_counts_work() {
    assert_eq!(TrLimits::default().wgate, 0);
    assert_eq!(TrLimits::parse("wgate=7").0.wgate, 7);
    assert!(rn_jit::tr::cache::WGATE_PROCESS > 0);
    let mut jobs = Vec::new();
    for w in ["wgate=4000000000", "wgate=2", "wgate=0"] {
        let mut j = Job::new("int_sum", "on2").opts("+verify");
        j.limits = format!("{w},fnroot=0");
        jobs.push(j);
    }
    let res = compare(jobs);
    assert_eq!(
        res[0].1.stats.recorded,
        0,
        "a gate beyond the program's work: {}",
        res[0].1.stats.line()
    );
    assert!(
        res[1].1.stats.installed >= 1,
        "wgate=2 only delays: {}",
        res[1].1.stats.line()
    );
    assert!(res[2].1.stats.installed >= 1);
}

/// S2 / section 64 (`wgcall`): the call-weighted start gate. The programs in every trace mode with exit storms, budgets, GC stress and the
/// stack-move stress, plus the emulator, with the knob set explicitly (weights 16 and 1024 under the process gate, and 0 as the control),
/// against the interpreter run. Then the gate itself: at a `wgate` that the plain loop lengths never reach within the program, a weight that
/// counts the calls opens it (mutant `wgcall_weight_skip`: the weight is ignored, nothing records).
#[test]
fn s64_wgcall_programs() {
    let progs = ["s64_call_loops", "s64_call_observers"];
    let limits = [
        "wgcall=16,wgate=30000",
        "wgcall=1024,wgate=30000",
        "wgcall=0,wgate=30000",
    ];
    let mut jobs = b1_jobs(&progs, &limits);
    for p in progs {
        for l in limits {
            for opts in ["+emurun", "+emurun +exitstorm=7"] {
                let mut j = Job::new(p, "always").opts(opts);
                j.limits = l.into();
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().wgcall, 0);
    assert_eq!(TrLimits::parse("wgcall=16").0.wgcall, 16);
    let mut gate = Vec::new();
    for l in [
        "wgcall=0,wgate=2400000,fnroot=0",
        "wgcall=1024,wgate=2400000,fnroot=0",
    ] {
        let mut j = Job::new("s64_call_loops", "on").opts("+verify");
        j.limits = l.into();
        gate.push(j);
    }
    let res = compare(gate);
    assert_eq!(
        res[0].1.stats.recorded,
        0,
        "plain lengths never open the gate: {}",
        res[0].1.stats.line()
    );
    assert!(
        res[1].1.stats.recorded >= 1,
        "weighted calls open the gate: {}",
        res[1].1.stats.line()
    );
}

/// Section 78.1 (`stitch`): continuation traces after non-recursive calls, side stitches at C calls, the end of `gmatch` iterations, pops
/// into the caller's continuation, frame links behind a `TFORPREP` and the library forms (`string.format` without `%`, `"" .. s`,
/// `string.gmatch`), in every trace mode with exit storms, budgets, GC stress and stack moves against the interpreter, with the knob off
/// as the control. The counters show that each piece formed with the knob on and none with it off (mutants `stitch_cont_refused`,
/// `stitch_side_never`, `stitch_tprep_never`; the semantic mutants `gm_end_probe_skip`,
/// `gmnew_swapped`, `fmt0_guard_skip`, `concat_empty_guard_skip` are caught by the outputs).
#[test]
fn s78_stitch_programs() {
    let progs = ["s78_01_stitch"];
    let limits = ["stitch=63", "stitch=31", "stitch=127", "stitch=0"];
    let jobs = b1_jobs(&progs, &limits);
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().stitch, 0);
    assert_eq!(TrLimits::parse("stitch=63").0.stitch, 63);
    let mut seen = [0u64; 5];
    // section 78.7 (bit 6): continuation roots only behind stitching exits: fewer than without the rule, but some (mutant `stitch_fed_ignored`)
    let roots = |l: &str| -> u64 {
        res.iter()
            .filter(|(j, _)| {
                j.limits == l
                    && j.trace == "always"
                    && j.opts.is_empty()
                    && j.budget.is_none()
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.stitch_use[0])
            .sum()
    };
    let (fed, all) = (roots("stitch=127"), roots("stitch=63"));
    assert!(
        fed > 0 && fed < all,
        "fed continuation roots {fed} against {all}"
    );
    for (j, o) in &res {
        if j.limits == "stitch=0" {
            assert_eq!(o.stats.stitch_use[..5], [0; 5], "{}: stitch=0", j.tag());
        }
        if j.limits == "stitch=63"
            && j.trace == "always"
            && j.opts.is_empty()
            && j.budget.is_none()
            && j.env.is_empty()
        {
            for k in 0..5 {
                seen[k] += o.stats.stitch_use[k];
            }
        }
    }
    for (k, what) in [
        "cont roots",
        "side stitches",
        "gmatch ends",
        "pops",
        "tprep links",
    ]
    .iter()
    .enumerate()
    {
        assert!(seen[k] > 0, "stitch=63 forms {what}: {seen:?}");
    }
}

/// Section 78.2 (`fnleaf`): short dynamic-leaf function roots (and, bit 12, entry heads of tail-call-only functions) in every mode against the
/// interpreter; with the size limit on, more roots install than with the heads alone (mutant `fnleaf_never`).
#[test]
fn s78_fnleaf_programs() {
    let progs = ["s78_02_fnleaf"];
    let limits = [
        "fnleaf=4112,fnpromow=0",
        "fnleaf=4096,fnpromow=0",
        "fnleaf=16,fnpromow=0",
        "fnleaf=0",
    ];
    let res = compare(b1_jobs(&progs, &limits));
    assert_eq!(TrLimits::default().fnleaf, 0);
    let inst = |l: &str| -> u64 {
        res.iter()
            .filter(|(j, _)| {
                j.limits == l
                    && j.trace == "always"
                    && j.opts.is_empty()
                    && j.budget.is_none()
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.installed)
            .sum()
    };
    let (on, heads) = (
        inst("fnleaf=4112,fnpromow=0"),
        inst("fnleaf=4096,fnpromow=0"),
    );
    assert!(
        on > heads,
        "fnleaf roots install: {on} against {heads} with the heads alone"
    );
}

/// Section 78.3 (`wgloop`): the per-loop start-gate weight of a loop around one C call, in every mode against the interpreter; then the gate: at
/// a `wgate` the plain lengths never reach, the C-call loops open it with the weight and the Lua-callee loop does not (mutant `wgloop_never`).
#[test]
fn s78_wgloop_programs() {
    let progs = ["s78_03_wgloop", "s78_04_wglua"];
    let res = compare(b1_jobs(
        &progs,
        &["wgloop=16,wgate=30000", "wgloop=0,wgate=30000"],
    ));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::parse("wgloop=16").0.wgloop, 16);
    let mut gate = Vec::new();
    for (p, l) in [
        ("s78_03_wgloop", "wgloop=0,wgate=2400000,fnroot=0"),
        ("s78_03_wgloop", "wgloop=1024,wgate=2400000,fnroot=0"),
        ("s78_04_wglua", "wgloop=1024,wgate=2400000,fnroot=0"),
    ] {
        let mut j = Job::new(p, "on").opts("+verify");
        j.limits = l.into();
        gate.push(j);
    }
    let res = compare(gate);
    assert_eq!(
        res[0].1.stats.recorded,
        0,
        "plain lengths: {}",
        res[0].1.stats.line()
    );
    assert!(
        res[1].1.stats.recorded >= 1,
        "the C-call loop opens the gate: {}",
        res[1].1.stats.line()
    );
    assert_eq!(
        res[2].1.stats.recorded,
        0,
        "a Lua callee keeps the plain weight: {}",
        res[2].1.stats.line()
    );
}

/// Section 78.4 (`outerlink`): side traces of an inner loop's exits pass the untraced head of the outer loop and link into the inner trace, in
/// every mode against the interpreter, with the knob off as the control (mutant `outerlink_never`: no outer link forms).
#[test]
fn s78_outerlink_programs() {
    let res = compare(b1_jobs(
        &["s78_05_outerlink"],
        &["outerlink=1", "outerlink=0"],
    ));
    let mut on = 0;
    for (j, o) in &res {
        if j.limits == "outerlink=0" {
            assert_eq!(o.stats.stitch_use[5], 0, "{}", j.tag());
        } else if j.opts.is_empty() && j.budget.is_none() && j.env.is_empty() {
            on += o.stats.stitch_use[5];
        }
    }
    assert!(on > 0, "outer links form with outerlink=1");
}

/// Section 78.8 (`efkeep`): entry-failure flushes skipped for grown families (at most `EFKEEP_TIMES` per head) do not change any output, in every
/// mode against the interpreter.
#[test]
fn s78_efkeep_programs() {
    let res = compare(b1_jobs(
        &["s78_01_stitch", "s78_05_outerlink", "s60_queens"],
        &["efkeep=1", "efkeep=0"],
    ));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().efkeep, 0);
}

/// Section 81.1: a short leaf root that allocates, called before a freshly `load`ed chunk runs its loop (the tick armed by an allocation exit only
/// enters compiled code), in every mode against the interpreter, `fnleaf` on and off.
#[test]
fn s81_allocarm_programs() {
    let res = compare(b1_jobs(
        &["s81_01_allocarm"],
        &["fnleaf=16,fnpromow=0", "fnleaf=0"],
    ));
    assert!(!res.is_empty());
}

/// Section 81.2 (`eflazy`): a loop whose live-ins change type between entries, in every mode against the interpreter with the knob on and off;
/// then the head: with the knob the slots whose entry checks failed are checked at their first use and the root keeps far more of its entries
/// (mutant `eflazy_ignored`: the head's set is ignored, the entries stay as without the knob).
#[test]
fn s81_eflazy_programs() {
    let res = compare(b1_jobs(&["s81_02_eflazy"], &["eflazy=1", "eflazy=0"]));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().eflazy, 0);
    let mk = |l: &str| {
        let mut j = Job::new("s81_02_eflazy", "on").env("RUSTYNAIL_JIT_VERBOSE", "1");
        j.limits = l.into();
        j
    };
    let r = run_all(vec![mk("eflazy=1"), mk("eflazy=0")]);
    let entries = |e: &str| -> u64 {
        e.lines()
            .find(|l| {
                l.starts_with("[heads]")
                    && (l.contains(":12 pc ") || l.contains(":13 pc "))
                    && l.contains(" loop ")
            })
            .and_then(|l| l.split(" entries ").nth(1))
            .and_then(|r| r.split_whitespace().next())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    let (on, off) = (entries(&r[0].1.stderr), entries(&r[1].1.stderr));
    assert!(
        on > off * 2,
        "eflazy root entries {on} against {off} without the knob: {}",
        r[0].1.stderr
    );
}

/// Section 84.2 (`mrset`): constructors filled by open result lists (`{ byte(s, i, e) }` with changing counts, a fixed item in front, a Lua callee's
/// results, empty lists, tables that escape), in every mode against the interpreter with the knob on and off; then the knob really records them
/// (the `ASIZE` helper is in an installed trace: the constructor's head gets entries). Mutant `mrset_vals_reversed`.
#[test]
fn s84_mrset_programs() {
    let res = compare(b1_jobs(&["s84_02_mrset"], &["mrset=1", "mrset=0"]));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().mrset, 0);
    let mk = |l: &str| {
        let mut j = Job::new("s84_02_mrset", "on").env("RUSTYNAIL_JIT_VERBOSE", "1");
        j.limits = l.into();
        j
    };
    let r = run_all(vec![mk("mrset=1"), mk("mrset=0")]);
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    let multret = |e: &str| e.contains("MultRet@") || e.contains("aborted MultRet");
    assert!(!multret(&r[0].1.stderr), "{}", r[0].1.stderr);
    assert!(multret(&r[1].1.stderr), "{}", r[1].1.stderr);
}

/// Section 76.2 (`sideback`): exponential back-off of side recordings at exits whose recordings failed. The program with repeatedly failing side
/// exits runs identically with the knob at 3 (every fault), 11 (path causes only), 6 (unchangeable causes, shift 2) and 0 (control) in every mode
/// (`+verify`, exit storms, budgets, `-loop`, GC stress 1 / 2, stack moves), and the back-off really waits at 3. Mutant `sideback_no_wait`.
#[test]
fn s76_sideback_programs() {
    let limits = ["sideback=3", "sideback=11", "sideback=6", "sideback=0"];
    let res = compare(b1_jobs(&["s76_side_fail"], &limits));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().sideback, 0);
    assert_eq!(TrLimits::parse("sideback=11").0.sideback, 11);
    let mut j = Job::new("s76_side_fail", "on");
    j.limits = "sideback=3".into();
    let res = compare(vec![j]);
    assert!(
        res[0].1.stats.side_backoff >= 1,
        "failed side recordings back off: {}",
        res[0].1.stats.line()
    );
}

/// Section 76.3 (`sideblf`): side exits blacklisted at the first failed recording of the cause classes of the mask. The program with repeatedly failing
/// side exits runs identically with the mask at 65 (`Depth`, `TooLong`), 511 (every class), 18 and 0 (control) in every mode, and at 511 it records
/// fewer side traces than at 0 (the second attempts are gone). Mutant `sideblf_never`.
#[test]
fn s76_sideblf_programs() {
    let limits = ["sideblf=65", "sideblf=511", "sideblf=18", "sideblf=0"];
    let res = compare(b1_jobs(&["s76_side_fail"], &limits));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::parse("sideblf=65").0.sideblf, 65);
    let mut jobs = Vec::new();
    for l in ["sideblf=0", "sideblf=511"] {
        let mut j = Job::new("s76_side_fail", "on");
        j.limits = l.into();
        jobs.push(j);
    }
    let res = compare(jobs);
    assert!(
        res[1].1.stats.side_recorded < res[0].1.stats.side_recorded,
        "the first failure blacklists: {} / {}",
        res[0].1.stats.line(),
        res[1].1.stats.line()
    );
}

/// Section 76.4 (`carena`): the compile arena, driven directly. Inside a compile (`enter`) with the arena on, blocks of many sizes are allocated,
/// filled with a pattern, grown and shrunk (`realloc`: the newest block in place, others by copy), and freed in a scrambled order; after every
/// 64 steps every live block must still hold its pattern (no two live blocks overlap, a recycled chunk held no live block). Blocks freed after
/// the compile ended mix in. Mutants `carena_recycle_live`, `carena_grow_any` (selected in rn-core through `apply_vm_mutants`).
#[test]
fn s76_carena_blocks() {
    use std::alloc::{GlobalAlloc, Layout};
    #[cfg(feature = "tr_mutants")]
    rn_jit::tr::mutants::apply_vm_mutants();
    let a = rn_core::carena::CArena;
    // (the test thread becomes the arena's owner thread unless a compile of this process took it first: then the blocks below come from the
    // system allocator and the test checks the patterns all the same; the test binary's parent process compiles nothing itself)
    rn_core::carena::set_enabled(true);
    rn_core::carena::enter();
    let mut live: Vec<(*mut u8, usize, u8)> = Vec::new();
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let check = |live: &[(*mut u8, usize, u8)]| {
        for &(p, n, v) in live {
            // a live block of `n` bytes filled with `v`
            let s = unsafe { std::slice::from_raw_parts(p, n) };
            assert!(
                s.iter().all(|&b| b == v),
                "block {p:?} ({n} bytes) lost its pattern {v}"
            );
        }
    };
    let served0 = rn_core::carena::stats().0;
    for step in 0..20_000u32 {
        let r = rnd();
        match r % 8 {
            0..=3 => {
                let n = 1 + (rnd() % 600) as usize * if r % 64 == 0 { 9 } else { 1 };
                let l = Layout::from_size_align(n, 8).unwrap();
                let p = unsafe { a.alloc(l) };
                assert!(!p.is_null());
                let v = (step % 251) as u8;
                unsafe { std::ptr::write_bytes(p, v, n) };
                live.push((p, n, v));
            }
            4 | 5 if !live.is_empty() => {
                // grow or shrink the newest block or a random one
                let i = if r % 3 == 0 {
                    live.len() - 1
                } else {
                    (rnd() as usize) % live.len()
                };
                let (p, n, v) = live[i];
                let m = 1 + (rnd() % 900) as usize;
                let q = unsafe { a.realloc(p, Layout::from_size_align(n, 8).unwrap(), m) };
                assert!(!q.is_null());
                let s = unsafe { std::slice::from_raw_parts(q, n.min(m)) };
                assert!(s.iter().all(|&b| b == v), "realloc lost the contents");
                unsafe { std::ptr::write_bytes(q, v, m) };
                live[i] = (q, m, v);
            }
            6 | 7 if !live.is_empty() => {
                let i = (rnd() as usize) % live.len();
                let (p, n, _) = live.swap_remove(i);
                unsafe { a.dealloc(p, Layout::from_size_align(n, 8).unwrap()) };
            }
            _ => {}
        }
        if step % 64 == 0 {
            check(&live);
        }
        if step == 15_000 {
            // the compile ends: later blocks come from the system allocator, frees of arena blocks still go back to their chunks
            rn_core::carena::leave();
        }
    }
    check(&live);
    for (p, n, _) in live {
        unsafe { a.dealloc(p, Layout::from_size_align(n, 8).unwrap()) };
    }
    assert!(
        rn_core::carena::stats().0 > served0,
        "the arena served no block"
    );
}

/// Section 76.4 (`carena`): programs with many compiles (side traces, failed side recordings, tier-1 compiles, deferred stubs) run identically with
/// the compile arena on and off in every mode (`+verify`, exit storms, budgets, `-loop`, GC stress 1 / 2, stack moves).
#[test]
fn s76_carena_programs() {
    let progs = ["s76_side_fail", "s64_call_loops", "s64_call_observers"];
    let res = compare(b1_jobs(&progs, &["carena=1", "carena=0"]));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().carena, 1);
    assert_eq!(TrLimits::parse("carena=0").0.carena, 0);
}

/// Section 76.10 (`t1exit`): tier 1's shared exit sequence (`pc | refund << 20` in one register, one sequence per prototype, the trap variant
/// after helpers that may have run a finalizer). Programs with exit stubs, refunding guard exits, metamethod fallbacks and a finalizer that
/// installs a count hook run identically with the knob on and off in every mode (`+verify`, exit storms, budgets 3 / 17, `-loop`, GC stress
/// 1 / 2 except for the program that prints the hook's first firing, stack moves), and with traces off (tier 1 alone). Mutant
/// `t1exit_pc_off`.
#[test]
fn s76_t1exit_programs() {
    let progs = ["s76_t1_exits", "s64_call_observers", "s76_side_fail"];
    // (`s76_t1_exits` prints where the finalizer's hook first fired: GC stress moves the finalizer, so its stress jobs are left out)
    let mut jobs: Vec<Job> = b1_jobs(&progs, &["t1exit=7", "t1exit=3", "t1exit=0"])
        .into_iter()
        .filter(|j| {
            !(j.prog == "s76_t1_exits" && j.env.iter().any(|(k, _)| k == "RUSTYNAIL_GC_STRESS"))
        })
        .collect();
    for p in progs {
        for l in ["t1exit=7", "t1exit=4", "t1exit=2", "t1exit=0"] {
            for b in [0, 3, 17] {
                let mut j = Job::new(p, "off").limits_s(l);
                if b != 0 {
                    j = j.budget(b);
                }
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().t1exit, 15);
}

/// Section 76.11 (`hdrcse`): the recorder's reuse of header loads (`FLOAD`) until a header barrier. A program that reads fields of one table
/// around key insertions that rehash and allocations, and the field-heavy programs, run identically
/// with the knob at 3 (roots and sides), 2 (sides, the default) and 0 in every mode (`+verify`, exit storms, budgets, `-loop`, GC stress 1 / 2,
/// stack moves). Mutant `hdrcse_no_barrier`.
#[test]
fn s76_hdrcse_programs() {
    let progs = ["s76_hdr_reuse", "s64_call_loops", "s76_side_fail"];
    let res = compare(b1_jobs(&progs, &["hdrcse=3", "hdrcse=2", "hdrcse=0"]));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().hdrcse, 2);
}

/// Section 80.1 (`gexit`): the shared exit routine is one per state (a trampoline in each trace) instead of a copy embedded in every trace. Programs
/// with generic, deferred, poll and handler exits and side traces (`s76_t1_exits` prints a GC-dependent count under GC stress), with compact generic stubs (3, the default), plain ones (1) and the embedded
/// routine (0) in every mode (`+verify`, exit storms, budgets, `-loop`, GC stress 1 / 2, stack moves). Mutants `gexit_no_resume`,
/// `gexit_exitno_imm`.
#[test]
fn s80_gexit_programs() {
    let progs = ["s76_side_fail", "s64_call_loops", "s64_call_observers"];
    let res = compare(b1_jobs(&progs, &["gexit=3", "gexit=1", "gexit=0"]));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().gexit, 3);
}

/// Section 87 (`asmfuse`): side traces allocated and selected by the fused backward pass run identically in every mode (verification, exit
/// storms, budgets, `-loop`, GC stress 1 / 2, stack moves), with all registers (1), with three general and four double registers (2: evictions,
/// spills and pinned exit maps everywhere) and with the old back end (0, control). Mutants `asmfuse_no_reload`, `asmfuse_no_store`,
/// `asmfuse_two_addr`, `asmfuse_call_live`.
#[test]
fn s87_asmfuse_programs() {
    let progs = [
        "s87_fuse_arith",
        "s87_fuse_fields",
        "s76_side_fail",
        "s64_call_loops",
    ];
    // (`sloadhome=0`: the fused pass refuses every trace while `sloadhome` is on, and the shipped value is 3; section 100.1)
    let res = compare(b1_jobs(
        &progs,
        &[
            "asmfuse=2,sloadhome=0",
            "asmfuse=1,sloadhome=0",
            "asmfuse=0",
        ],
    ));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().asmfuse, 1);
}

/// Section 91 (`fusecov`): the trace kinds the fused pass covers beyond plain side traces (bit 0: side traces with body room checks, evictions of
/// pinned values; bit 1: native recursion; bit 2: rolled roots) run identically in every mode, with all registers and with three general / four double registers (`asmfuse=2`), and with
/// `fusecov=0` (control). Mutant `fusecov_patch_skip`.
#[test]
fn s91_fusecov_programs() {
    let progs = [
        "r2_side_room",
        "s87_fuse_arith",
        "s76_side_fail",
        "rec_fib",
        "rec_tree",
        "h1_towers_piles",
    ];
    let res = compare(b1_jobs(
        &progs,
        &[
            // (`sloadhome=0`: the fused pass refuses every trace while `sloadhome` is on; section 100.1)
            "siderooms=1,asmfuse=2,fusecov=3,sloadhome=0",
            "siderooms=1,fusecov=3,sloadhome=0",
            "siderooms=1,fusecov=0",
        ],
    ));
    assert!(!res.is_empty());
    assert_eq!(TrLimits::default().fusecov, 27);
}

/// Section 103.1 (`fusecov` bit 3): the fused pass with `sloadhome` on (the shipped 3): spilled `SLOAD`s live in their stack slots (no store, reloads
/// and exit maps read the slot). With all registers and with three general / four double registers (`asmfuse=2`: homes everywhere), against the
/// old back end (`asmfuse=0`, control). Mutants `fusecov_home_lost`, `fusecov_fcfuse_skip`. (Section 137K: the `ccheck` comparison of the fused
/// trace's fusion flags and exits with the allocator's is deleted.)
#[test]
fn s103_fusehome_programs() {
    let progs = [
        "s103_fuse_homes",
        "s87_fuse_arith",
        "s87_fuse_fields",
        "s76_side_fail",
        "r2_side_room",
        "rec_fib",
        "h1_towers_piles",
    ];
    let res = compare(b1_jobs(
        &progs,
        &[
            "siderooms=1,asmfuse=2,fusecov=11,sloadhome=3",
            "siderooms=1,asmfuse=1,fusecov=11,sloadhome=1",
            "siderooms=1,asmfuse=1,fusecov=11",
            "siderooms=1,asmfuse=2,fusecov=11",
            "siderooms=1,asmfuse=0",
        ],
    ));
    assert!(!res.is_empty());
}

/// Section 107 (`headadapt`): a looping root gets copies of its loop body at other head offsets and a selector that jumps to the one the run time
/// keeps. `headadapt=4097` / `8194` select variant 1 / 2 of the root loops at their install (no experiment: the timing decides in real runs, the
/// forced selection is the deterministic way to run every variant), `headadapt=1` / `2` run the experiment machinery (which needs a run far longer
/// than these programs: it must at least stay out of the way), `headadapt=4081` has the margin out of reach. All of them print what the plain
/// build prints, in every mode (`+verify`, GC stress, small budgets), and `on` mode builds variants. Mutant `headadapt_rel_off` (the selector's
/// displacement one byte off: the forced jump lands in the middle of an instruction).
#[test]
fn s107_headadapt_programs() {
    let res = compare(b1_jobs(
        &["s107_headadapt", "s103_headfit", "s87_fuse_arith"],
        &[
            "headadapt=4097",
            "headadapt=8194",
            "headadapt=1",
            "headadapt=0",
        ],
    ));
    let built = res
        .iter()
        .filter(|(j, _)| j.prog == "s107_headadapt" && j.limits == "headadapt=4097")
        .map(|(_, o)| o.stats.adapt_built)
        .sum::<u64>();
    assert!(built > 0, "no loop got variants");
    let plain = res
        .iter()
        .filter(|(j, _)| j.limits == "headadapt=0")
        .map(|(_, o)| o.stats.adapt_built)
        .sum::<u64>();
    assert_eq!(plain, 0, "headadapt=0 built variants");
    assert_eq!(TrLimits::default().headadapt, 0);
}

/// Section 107 (`headadapt`): the stays the experiment cuts (their budget ran out) enter compiled code again at once, in the frame they stopped in (a cut
/// stay that waited for the interpreter's tick ran thousands of iterations in the interpreter: +23 % instructions on this program). With the experiment
/// started at once (bit 15) the run cuts a dozen stays (a variant runs two stays per sample, the second counts: mutant `headadapt_warm_ignored`) and every one
/// is entered again. Mutant `headadapt_no_reenter`.
#[test]
fn s107_headadapt_cut_programs() {
    let res = compare(
        ["s107_cut", "s107_sel"]
            .iter()
            .flat_map(|p| {
                ["headadapt=32769", "headadapt=0"].iter().map(move |l| {
                    let mut j = Job::new(p, "on");
                    j.limits = (*l).into();
                    j
                })
            })
            .collect(),
    );
    let st = |p: &str, l: &str| {
        res.iter()
            .find(|(j, _)| j.prog == p && j.limits == l)
            .map(|(_, o)| {
                (
                    o.stats.adapt_cuts,
                    o.stats.adapt_reent,
                    o.stats.side_recorded,
                )
            })
            .expect("job")
    };
    let cut = st("s107_cut", "headadapt=32769");
    assert!(
        cut.0 >= 12,
        "the experiment cut {} stays (each variant runs two per sample)",
        cut.0
    );
    assert_eq!(cut.0, cut.1, "every cut stay must enter again at once");
    // the cuts end at the budget guards of the trace and its inlined callee: the exits they count must not start side recordings
    let (with, without) = (
        st("s107_sel", "headadapt=32769"),
        st("s107_sel", "headadapt=0"),
    );
    assert!(with.0 >= 4, "no stay was cut in s107_sel");
    assert_eq!(
        with.2, without.2,
        "the cut stays' exits started side recordings"
    );
}

/// Section 107: the decision of an experiment and its cost rule (`cache::adapt_decide`, `cache::adapt_affordable`). The least ticks per unit wins only
/// by the margin; the original stays on a tie; with three variants the fastest of the alternatives wins; an experiment whose stays and cut gaps cost more
/// than a 25th of the state's age is not started. Mutants `headadapt_no_margin`, `headadapt_slowest`, `headadapt_cost_ignored`.
#[test]
fn s107_headadapt_decide() {
    use rn_jit::tr::cache::{adapt_affordable, adapt_decide};
    assert_eq!(adapt_decide(&[1000, 1000], 30), 0);
    assert_eq!(
        adapt_decide(&[1000, 990], 30),
        0,
        "a 1 % win is inside the margin"
    );
    assert_eq!(adapt_decide(&[1000, 900], 30), 1);
    assert_eq!(
        adapt_decide(&[1000, 1100], 30),
        0,
        "slower alternatives lose"
    );
    assert_eq!(adapt_decide(&[1000, 950, 900], 30), 2);
    assert_eq!(adapt_decide(&[1000, 900, 950], 30), 1);
    assert_eq!(adapt_decide(&[1000, 1200, 1100], 30), 0);
    // the cost rule: 2 variants x 4 samples x (stay + gap) x 25 <= age
    assert!(adapt_affordable(2, 100_000, 100_000, 200_000_000));
    assert!(!adapt_affordable(2, 100_000, 100_000, 63_000_000));
    assert!(
        !adapt_affordable(2, 10_000, 400_000, 40_000_000),
        "the gap of a cut counts"
    );
    assert!(adapt_affordable(2, 10_000, 1_000, 40_000_000));
}

/// Section 103.3 (`tfck`): the exits inside the inlined iterator frames of a per-iterator generic-`for` family wait `tfck` times `hot_exit` before
/// their side trace. The pipelines run identically with the rule (16, 64) and without it (0), with and without the flat iterator call (`t1g`
/// bit 2), only in families that are on (`tfon=1`, the default) or in all of them, in every mode; in `on` mode the rule records fewer side traces.
/// Mutant `tfck_ignored`.
#[test]
fn s103_tfck_programs() {
    let res = compare(b1_jobs(
        &["s103_iter_fams", "s77_tflat"],
        &[
            "t1g=7,pfam=24,tfck=64,tfon=1",
            "t1g=7,pfam=24,tfck=16,tfon=0",
            "t1g=7,pfam=24,tfck=0",
            "t1g=3,pfam=24,tfck=64,tfon=1",
        ],
    ));
    let sides = |l: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "s103_iter_fams"
                    && j.trace == "on"
                    && j.limits == l
                    && j.opts.is_empty()
                    && j.budget.is_none()
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.side_recorded)
            .expect("job")
    };
    let (with, without) = (
        sides("t1g=7,pfam=24,tfck=64,tfon=1"),
        sides("t1g=7,pfam=24,tfck=0"),
    );
    assert!(
        with < without,
        "tfck=64 recorded {with} side traces, tfck=0 {without}"
    );
    assert_eq!(TrLimits::default().tfck, 16);
    assert_eq!(TrLimits::default().tfon, 1);
}

/// BUNDLE-1 (2): tail-called functions count and compile (`tailhook`): the programs run identically in every mode with the knob on, at
/// the compile-only level, and off (control).
/// Mutants `tailhook_ignored`, `tailhook_from_jit_enter`.
#[test]
fn b1_tail_programs() {
    let res = compare(b1_jobs(
        &["b1_tail"],
        &["tailhook=1", "tailhook=0", "tailhook=2"],
    ));
    assert!(!res.is_empty());
}

/// B3-4: `CONCAT` with number operands is one helper (`cnum`: no `SNEW` per number, the converted strings are never interned); the
/// concatenation programs run identically in every mode (K3b: `cnum` is hard-wired on).
#[test]
fn b3_cnum_programs() {
    let res = compare(b1_jobs(&["str_concat", "str_temporaries"], &[""]));
    assert!(!res.is_empty());
}

/// BUNDLE-1 (4): loops with string lengths and read-only library calls are peeled (`hdrlib`), also when the string metatable and the strings
/// change; the knob off is the control. Mutants `hdrlib_never`, `hdrlib_table_tlen`, `hdrlib_setmt`, `hdrlib_newref`, `hdrlib_third_stale`.
#[test]
fn b1_hdr_programs() {
    let res = compare(b1_jobs(&["b1_hdr"], &["hdrlib=1", "hdrlib=0"]));
    assert!(!res.is_empty());
}

/// HDRSUB (old B8): loops with `string.sub` / `string.char` / `tostring` are peeled with `hdrlib` 2 / 3 / 4 (header-safe allocating library
/// calls) and the lean entry (K3b: `libsub` is hard-wired on): the ring-buffer program in every trace mode with verification, exit storms, budgets, GC stress
/// 1 and 2 in both collector modes (and the heap verifier), the stack-move stress and the emulator; the knobs off are the controls.
/// Mutants `hdrlib_sub_phi_stale`, `sub_start_off`, `lib_kind_skip`, `lib_bytes_small`, `lib_no_gc_check`.
#[test]
fn hs_sub_ring_matrix() {
    let mut jobs = Vec::new();
    // (section 68: the lean `sub` entry runs only with `regcall=0`)
    for l in [
        "hdrlib=2,regcall=0",
        "hdrlib=2,regcall=1",
        "hdrlib=4",
        "hdrlib=1",
    ] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 3),
                ("", 17),
                ("-loop", 0),
                ("+emurun +verify", 0),
            ] {
                let mut j = Job::new("b8_sub_ring", trace).opts(opts).limits_s(l);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                for mode in ["inc", "gen"] {
                    jobs.push(
                        Job::new("b8_sub_ring", trace)
                            .limits_s(l)
                            .env("RUSTYNAIL_GC_STRESS", gc)
                            .env("TR_CORE_GCMODE", mode),
                    );
                }
            }
            jobs.push(
                Job::new("b8_sub_ring", trace)
                    .limits_s(l)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_GC_VERIFY", "1")
                    .env("TR_CORE_GCMODE", "gen"),
            );
            jobs.push(
                Job::new("b8_sub_ring", trace)
                    .limits_s(l)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
            );
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// `math.type` on a trace (`bm_mtype_gc`): the inline collector guard in front of the constant result string. The program observes the collector
/// (a finalizer that becomes due at a push), so each run is compared with the interpreter under the same GC stress: in every trace mode, stress 1 and 2 in
/// both collector modes. Mutant `lib_no_gc_check` (the inline form).
#[test]
fn bm_mtype_gc_matrix() {
    let mut cases = Vec::new();
    for gc in ["1", "2"] {
        for mode in ["inc", "gen"] {
            for trace in ["off", "always", "on2", "on"] {
                cases.push(
                    Job::new("bm_mtype_gc", trace)
                        .env("RUSTYNAIL_GC_STRESS", gc)
                        .env("TR_CORE_GCMODE", mode),
                );
            }
        }
    }
    let res = run_all(cases);
    let mut bad = Vec::new();
    for g in res.chunks(4) {
        let (j0, o0) = &g[0];
        assert!(
            o0.ok && o0.result.contains("STATUS true"),
            "{}: {}",
            j0.tag(),
            o0.result
        );
        for (j, o) in &g[1..] {
            if !o.ok || o.result != o0.result {
                bad.push(format!(
                    "{}: differs from the interpreter\n{}\n---\n{}\n{}",
                    j.tag(),
                    o0.result,
                    o.result,
                    tail(&o.stderr)
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n====\n"));
}

/// BUNDLE-A: `tonumber(string)` (`libnum`), the plain call `next(t [, k])` (`libnext`) and plain `string.find` (`libfind`) recorded: the three programs in every
/// trace mode with verification, exit storms, budgets, GC stress 1 and 2 in both collector modes (and the heap verifier), the stack-move stress and the
/// emulator, with each knob alone and all together (the knobs off are the controls). Mutants `tonum_type_guard_skip`, `tonum_mode_ignored`, `next_ctl_nil`,
/// `next_callee_guard_skip`, `find_specials_skip`, `find_end_off`, `find_init_neg_skip`, `find_outcome_guard_skip`.
fn ba_jobs(prog: &str, lims: &[&str]) -> Vec<Job> {
    let mut jobs = Vec::new();
    for l in lims {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("", 3),
                ("", 17),
                ("-loop", 0),
                ("+emurun +verify", 0),
            ] {
                let mut j = Job::new(prog, trace).opts(opts).limits_s(l);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                for mode in ["inc", "gen"] {
                    jobs.push(
                        Job::new(prog, trace)
                            .limits_s(l)
                            .env("RUSTYNAIL_GC_STRESS", gc)
                            .env("TR_CORE_GCMODE", mode),
                    );
                }
            }
            jobs.push(
                Job::new(prog, trace)
                    .limits_s(l)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_GC_VERIFY", "1")
                    .env("TR_CORE_GCMODE", "gen"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .limits_s(l)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
            );
        }
    }
    jobs
}

#[test]
fn ba_num_matrix() {
    assert!(!compare(ba_jobs("ba_num", &[""])).is_empty());
}

/// Section 110.2 `strtoinl`: `tonumber(s)` of digit strings inline (`s110_strto`): every trace mode with verification, exit storms, budgets, GC
/// stress and the emulator, the knob on and off. Mutants `strtoinl_long_ok` (ten digits take the inline path), `strtoinl_digit_any` (`:` is a digit).
#[test]
fn s110_strto_matrix() {
    // (the second program: section 110.3 `purebx`, mutant `purebx_off_by_one`: the unchecked byte loads of `string.byte` ranges)
    assert!(!compare(ba_jobs(
        "s110_bytes",
        &["purebx=1", "purebx=0", "purebx=1,pureb=0"]
    ))
    .is_empty());
    assert!(!compare(ba_jobs("s110_strto", &["strtoinl=1", "strtoinl=0"])).is_empty());
}

/// Section 111A-T: tables born with a small hash part (rn-core T1: header and nodes in one block) and their allocation in traces (`tnewfast`: the
/// lean helper entry, the inline allocation): `s111_tnew` in every trace mode with verification, exit storms, budgets, GC stress 1 and 2 in both
/// collector modes (and the heap verifier), the stack-move stress and the emulator; `tnewfast` 3 / 1 / 0. Asserts inline allocations with bit 1 on
/// 5.5 and none without. Mutants `tnewlean_sizes_swapped`, `tnewinl_never`, `tnewinl_no_gc_check`, `tnewinl_count_skip`, `tnewinl_node_stale`.
#[test]
fn s111_tnew_matrix() {
    let res = compare(ba_jobs(
        "s111_tnew",
        &["tnewfast=3", "tnewfast=1", "tnewfast=0"],
    ));
    assert!(!res.is_empty());
    // the collector's pace (weak values counted while the loop allocates): the same collections as the interpreter, so no GC stress here
    let mut jobs = Vec::new();
    for l in ["tnewfast=3", "tnewfast=1", "tnewfast=0"] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [("", 0), ("+verify", 0), ("", 17), ("-loop", 0)] {
                let mut j = Job::new("s111_tnew_pace", trace).opts(opts).limits_s(l);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
    }
    assert!(!compare(jobs).is_empty());
    let (mut with, mut without) = (0u64, 0u64);
    for (j, o) in &res {
        if j.limits == "tnewfast=3" {
            with += o.stats.tnew_inline;
        } else {
            without += o.stats.tnew_inline;
        }
    }
    assert_eq!(without, 0, "no inline allocation without bit 1");
    assert!(
        with > 0 || cfg!(rustynail_lua54),
        "tnewfast=3 assembles inline allocations"
    );
}

/// 182AQ `tnewfast` bit 2: array constructors of 1..5 slots allocated inline (`s182_tnewarr`) in every trace mode with verification, exit storms, budgets, GC stress
/// and the emulator; `tnewfast` 7 / 3 / 0. Asserts more inline allocations with bit 2 than without on 5.5. Mutants `tnewinl_arr_hint_skip`,
/// `tnewinl_arr_cap_exact`.
#[test]
fn s182_tnewarr_matrix() {
    let res = compare(ba_jobs(
        "s182_tnewarr",
        &["tnewfast=7", "tnewfast=3", "tnewfast=0"],
    ));
    assert!(!res.is_empty());
    let (mut with, mut without) = (0u64, 0u64);
    for (j, o) in &res {
        if j.limits == "tnewfast=7" {
            with += o.stats.tnew_inline;
        } else if j.limits == "tnewfast=3" {
            without += o.stats.tnew_inline;
        }
    }
    assert!(
        with > without || cfg!(rustynail_lua54),
        "tnewfast=7 assembles inline array allocations ({with} vs {without})"
    );
    // (the collector walks a fresh array part before the constructor stores its slots: stale tags of a reused block show under the verifier)
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for gc in ["1", "2"] {
            jobs.push(
                Job::new("s182_tnewarr_mid", trace)
                    .limits_s("tnewfast=7")
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .env("RUSTYNAIL_GC_VERIFY", "1"),
            );
        }
    }
    assert!(!compare(jobs).is_empty());
}

/// Section 111A-T (`mattpl`): sunk tables rebuilt at exits from the template of their node vector: the sinking programs (`sink_basic`,
/// `sink_exits`, the s108 raytrace program) with `mattpl` 1 / 0 in every trace mode with verification, exit storms, budgets and GC stress.
/// Asserts stamped tables with the knob on 5.5 and none without. Mutants `mattpl_val_order`, `mattpl_never`.
#[test]
fn s111_mattpl_programs() {
    let mut jobs = Vec::new();
    for prog in ["s111_mattpl", "s108_numwiden_rt"] {
        for l in ["mattpl=1", "mattpl=0"] {
            for trace in ["always", "on2", "on"] {
                for (opts, budget) in [
                    ("", 0),
                    ("+verify", 0),
                    ("+exitstorm=3 +verify", 0),
                    ("+exitstorm=7 +verify +randra=5", 0),
                    ("", 3),
                    ("", 17),
                ] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(l);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
                for gc in ["1", "2"] {
                    jobs.push(
                        Job::new(prog, trace)
                            .limits_s(l)
                            .env("RUSTYNAIL_GC_STRESS", gc),
                    );
                }
            }
        }
    }
    let res = compare(jobs);
    let (mut with, mut without) = (0u64, 0u64);
    for (j, o) in &res {
        if j.limits == "mattpl=1" {
            with += o.stats.mat_stamped;
        } else {
            without += o.stats.mat_stamped;
        }
    }
    assert_eq!(without, 0, "no template without the knob");
    assert!(
        with > 0 || cfg!(rustynail_lua54),
        "mattpl=1 rebuilds sunk tables from templates"
    );
}

#[test]
fn ba_next_matrix() {
    assert!(!compare(ba_jobs("ba_next", &[""])).is_empty());
}

#[test]
fn ba_find_matrix() {
    // (section 68: the lean entry of `find` runs only with `regcall=0`)
    assert!(!compare(ba_jobs(
        "ba_find",
        &["", "libcall=519,regcall=0", "libcall=519,regcall=1"]
    ))
    .is_empty());
}

/// BUNDLE-C `tfmt`: `string.format` of constant formats recorded as a `LIB` helper (`tc_fmt`): the program in every trace mode with verification, exit
/// storms, budgets, GC stress 1 and 2 in both collector modes, the stack-move stress and the emulator; the knob alone, with `t1ccall`, and off (the control).
/// Mutants `tfmt_kind_skip`, `tfmt_fmt_guard_skip`, `tfmt_args_swap`.
#[test]
fn tc_fmt_matrix() {
    assert!(!compare(ba_jobs("tc_fmt", &["tfmt=1", "tfmt=1,t1ccall=1", "tfmt=0"])).is_empty());
}

/// `libcall` bits 12 to 14 (`lc_lib2`): `table.concat(t)`, float / precision items of `string.format` and `string.char` of four or five codes, in every
/// trace mode with verification, exit storms, budgets, GC stress and the emulator; the three bits on (the default) and off (the control).
/// Mutants `tconcat_mt_skip`, `tconcat_last_skip`, `tconcat_kind_skip`, `tfmt_float_as_int`, `charn_guard_skip`.
#[test]
fn lc_lib2_matrix() {
    assert!(!compare(ba_jobs("lc_lib2", &["", "libcall=4095"])).is_empty());
}

/// `table.unpack(t, i [, j])` (`lc_unpack`), against the reference in every trace mode with verification, exit storms, forced
/// compilation and GC stress.
#[test]
fn lc_unpack_matrix() {
    assert!(!compare(ba_jobs("lc_unpack", &["", "libcall=131071"])).is_empty());
}

/// `string.find` with captures (`lc_find`), against the reference in every trace mode with verification, exit storms, forced
/// compilation and GC stress.
#[test]
fn lc_find_matrix() {
    assert!(!compare(ba_jobs("lc_find", &["", "libcall=131071"])).is_empty());
}

/// `table.concat(t, sep)` of small tables (`lc_tcs`), against the reference in every trace mode with verification, exit storms,
/// forced compilation and GC stress.
#[test]
fn lc_tcs_matrix() {
    assert!(!compare(ba_jobs("lc_tcs", &["", "libcall=4095"])).is_empty());
}

/// Long string constants recorded as `KPTR` of a long string (`lc_kstr`).
#[test]
fn lc_kstr_matrix() {
    assert!(!compare(ba_jobs("lc_kstr", &[""])).is_empty());
}

/// `libcall` bits 15 and up (`lc_pat`): the pattern calls, against the reference in every trace mode with verification, exit storms,
/// budgets, GC stress and the emulator; the bits on (the default) and off (the control).
/// Mutants `gsub_max_one`, `gsub_kind_skip`, `gsub_unchanged_pat`, `matchcap_first`, `matchn_outcome_skip`.
#[test]
fn lc_pat_matrix() {
    assert!(!compare(ba_jobs("lc_pat", &["", "libcall=32767"])).is_empty());
}

/// BUNDLE-H `libcall`: n-ary `string.char`, `math.random()`, `string.lower` / `upper` / `reverse` / `rep`, `type`, string compares on trace (`bh_lib`): the program
/// in every trace mode with verification, exit storms, budgets, GC stress 1 and 2 in both collector modes, the stack-move stress and the emulator; the
/// recorded calls alone (1), with the lean entries (3), with the inline forms (7), with `rep` (15), and off (the control).
/// Mutants `charn_range_skip`, `charn_order`, `randf_plus_zero`, `randf_scale_off`, `lower_is_upper`, `rep_cap_skip`, `rep_sep_trailing`, `libk_lean_cmp_swapped`,
/// `libk_lean_char_args`, `libk_type_fn_skip`, `libk_type_index_off`.
#[test]
fn bh_lib_matrix() {
    assert!(!compare(ba_jobs(
        "bh_lib",
        &[
            "libcall=1",
            "libcall=7,regcall=0",
            "libcall=7,regcall=1",
            "libcall=15",
            "libcall=31",
            "libcall=0"
        ]
    ))
    .is_empty());
}

/// BUNDLE-R `libcall` bits 5..: `table.unpack` / `table.move` / failing `tonumber` on trace (`br_lib`), the same matrix; bit 5 alone, with the others, off.
/// Mutants `tunpack_meta_skip`, `tunpack_len_guard_skip`, `tunpack_off_by_one`.
#[test]
fn br_lib_matrix() {
    assert!(!compare(ba_jobs(
        "br_lib",
        &[
            "libcall=39",
            "libcall=71",
            "libcall=135",
            "libcall=263",
            "libcall=511",
            "libcall=7"
        ]
    ))
    .is_empty());
}

/// BUNDLE-H: the recorded calls make a loop around `string.char(a, b, c)` / `math.random()` / `s:lower()` install a trace that runs without leaving.
#[test]
fn bh_libcall_changes_the_traces() {
    for (prog, lim) in [
        ("bh_char_hot", "libcall=1"),
        ("bh_rand_hot", "libcall=1"),
        ("bh_case_hot", "libcall=1"),
        ("bh_rep_hot", "libcall=9"),
    ] {
        let mk = |l: &str| Job::new(prog, "always").opts("+verify").limits_s(l);
        let r = run_all(vec![mk(lim), mk("libcall=0")]);
        assert!(r[0].1.ok && r[1].1.ok, "{prog}: {}", r[0].1.stderr);
        assert!(
            r[0].1.insns != r[1].1.insns,
            "{prog}: on {} off {}",
            r[0].1.stats.line(),
            r[1].1.stats.line()
        );
        assert!(
            r[0].1.stats.exits < 300 && r[0].1.stats.entered >= 1 && r[0].1.stats.blacklisted == 0,
            "{prog}: {}",
            r[0].1.stats.line()
        );
    }
}

/// BUNDLE-R (`libcall` bit 4): a `string.rep` whose result class alternates in the loop is a guard on the computed length, which gets a side trace; without
/// the bit the class mismatch is the helper's answer 0 behind the allocation guard (an `Alloc` exit: no side trace, about one exit per two iterations).
/// Mutant `repcls_guard_skip` (the helper's own check then exits as before: caught by the instruction comparison).
#[test]
fn br_rep_class_guard_gets_a_side_trace() {
    let mk = |l: &str| {
        Job::new("bh_rep_mixed_hot", "always")
            .opts("+verify")
            .limits_s(l)
    };
    let r = run_all(vec![mk("libcall=25"), mk("libcall=9")]);
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    assert!(
        r[0].1.insns < r[1].1.insns,
        "cls {} plain {}",
        r[0].1.stats.line(),
        r[1].1.stats.line()
    );
    assert!(
        r[0].1.stats.entered >= 1 && r[0].1.stats.blacklisted == 0,
        "{}",
        r[0].1.stats.line()
    );
}

/// BUNDLE-H `tnextinl`: `pairs` / `next` loops with the table modified during the traversal (`bh_next`), the same matrix; the knob on and off.
/// Mutant `tnext_hdr_never` (the knob is ignored: caught by `bh_tnext_peels`).
#[test]
fn bh_next_matrix() {
    assert!(!compare(ba_jobs(
        "bh_next",
        &["tnextinl=1", "tnextinl=0", "tnextinl=1,libcall=7"]
    ))
    .is_empty());
}

/// BUNDLE-M `tnextinl` bit 1 (the inline traversal step): `bh_next` and `bm_next` (every control-key shape: nil, array index, hash key with the
/// hint, stale hint, integer keys in the hash part, errors) with the inline step on and off, in every trace mode, `+emurun`, the collector stressed.
/// Mutants `tnext_inl_*`.
#[test]
fn bm_next_matrix() {
    for prog in ["bh_next", "bm_next"] {
        assert!(!compare(ba_jobs(
            prog,
            &["tnextinl=3", "tnextinl=1", "tnextinl=3,libcall=7"]
        ))
        .is_empty());
    }
}

/// BUNDLE-M: the detector of the mutants `tnext_inl_*` (`bm_next` and `bh_next` in the modes that run the traversal on a trace, the inline step on).
#[test]
fn bm_next_programs() {
    let mut jobs = Vec::new();
    for prog in ["bm_next", "bh_next"] {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(prog, trace).opts("+verify").limits_s("tnextinl=3"));
            jobs.push(Job::new(prog, trace).limits_s("tnextinl=3"));
            jobs.push(
                Job::new(prog, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s("tnextinl=3"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .opts("+emurun +verify")
                    .limits_s("tnextinl=3"),
            );
            jobs.push(Job::new(prog, trace).limits_s("tnextinl=3").budget(17));
        }
    }
    // (`bm_next_ends` detects the mutant `tnext_inl_array_end_skip` in about a third of the runs of a job: 12 repetitions of each form)
    for _ in 0..12 {
        for trace in ["always", "on2"] {
            jobs.push(Job::new("bm_next_ends", trace).limits_s("tnextinl=3"));
        }
    }
    assert!(!compare(jobs).is_empty());
}

/// BUNDLE-N: the inline `math.random` draws (`randinl=1`, the xoshiro step in machine code; `randinl=0` is the helper call of before) give the interpreter's numbers in every mode
/// and with the knob off. Detector of the `randinl_*` mutants.
#[test]
fn bn_random_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in ["randinl=1", "randinl=0"] {
            jobs.push(Job::new("bn_random", trace).opts("+verify").limits_s(lim));
            jobs.push(Job::new("bn_random", trace).limits_s(lim));
            jobs.push(
                Job::new("bn_random", trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(
                Job::new("bn_random", trace)
                    .opts("+emurun +verify")
                    .limits_s(lim),
            );
            jobs.push(
                Job::new("bn_random", trace)
                    .opts("+randra=5 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new("bn_random", trace).limits_s(lim).budget(17));
        }
    }
    assert!(!compare(jobs).is_empty());
}

/// BUNDLE-N: a hot loop of draws runs the inline step (fewer instructions than with the helper, and the loop does not exit).
#[test]
fn bn_random_inline_runs() {
    let mk = |l: &str| {
        Job::new("bn_random_hot", "always")
            .opts("+verify")
            .limits_s(l)
    };
    let r = run_all(vec![mk("randinl=1"), mk("randinl=0")]);
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    assert_eq!(r[0].1.result, r[1].1.result);
    assert!(
        r[0].1.stats.entered >= 1 && r[0].1.stats.exits <= r[1].1.stats.exits + 2,
        "inline {} helper {}",
        r[0].1.stats.line(),
        r[1].1.stats.line()
    );
}

/// BUNDLE-M: a hot `pairs` loop runs the inline traversal step (fewer instructions than with the helper: the loop must not exit).
#[test]
fn bm_tnext_inline_runs() {
    let mk = |l: &str| {
        Job::new("bh_next_hot", "always")
            .opts("+verify")
            .limits_s(l)
    };
    let r = run_all(vec![mk("tnextinl=3"), mk("tnextinl=1")]);
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    assert_eq!(r[0].1.result, r[1].1.result);
    assert!(
        r[0].1.stats.entered >= 1 && r[0].1.stats.exits <= r[1].1.stats.exits + 2,
        "inline {} helper {}",
        r[0].1.stats.line(),
        r[1].1.stats.line()
    );
}

/// BUNDLE-H: with `tnextinl` the loop around a traversal is peeled (a loop trace), without it it is rolled. Mutant `tnext_hdr_never`.
#[test]
fn bh_tnext_peels() {
    let mk = |l: &str| {
        Job::new("bh_next_hot", "always")
            .opts("+verify")
            .limits_s(l)
    };
    // (without section 221's exemption, which keeps the peel of this small loop across the barrier)
    let r = run_all(vec![mk("tnextinl=1,hdrbar=25"), mk("tnextinl=0,hdrbar=25")]);
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    assert!(
        r[0].1.stats.peeled > r[1].1.stats.peeled,
        "peeled on {} off {}",
        r[0].1.stats.line(),
        r[1].1.stats.line()
    );
}

/// BUNDLE-C `t1ccall`: the lean tier-1 call of light C functions (`tc_ccall`), the same matrix (errors through `pcall` / `xpcall`, tracebacks, hooks
/// set during the run, yields across `pcall`, `coroutine.wrap`, stack growth in C calls).
#[test]
fn tc_ccall_matrix() {
    assert!(!compare(ba_jobs(
        "tc_ccall",
        &["t1ccall=1", "t1ccall=1,tfmt=1", "t1ccall=0"]
    ))
    .is_empty());
}

/// BUNDLE-C: the plain tier-1 modes (`t1` = JIT on, traces off, and `off`) with the knobs named (no effect with traces off: the controls) and with
/// the hot / budget variations of `on`.
#[test]
fn tc_t1_modes() {
    let mut jobs = Vec::new();
    for prog in ["tc_fmt", "tc_ccall"] {
        for l in ["t1ccall=1,tfmt=1", "t1ccall=0,tfmt=0"] {
            for trace in ["t1", "off"] {
                jobs.push(Job::new(prog, trace).limits_s(l));
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(l)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .env("TR_CORE_GCMODE", "gen"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(l)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
                );
            }
        }
    }
    assert!(!compare(jobs).is_empty());
}

/// BUNDLE-C `tfmt`: the recorded call makes the loops of the program install traces that do not leave on every iteration, and without the knob the
/// call stitches (a different instruction count / installs). Mutant `tfmt_fmt_guard_skip` is caught by `tc_fmt_matrix` (the format register changes).
#[test]
fn tc_fmt_knob_changes_the_traces() {
    let mk = |l: &str| Job::new("tc_fmt_hot", "always").opts("+verify").limits_s(l);
    let r = run_all(vec![mk("tfmt=1"), mk("tfmt=0")]);
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    assert!(
        r[0].1.insns != r[1].1.insns,
        "on {} off {}",
        r[0].1.stats.line(),
        r[1].1.stats.line()
    );
    assert!(
        r[0].1.stats.exits < 300 && r[0].1.stats.entered >= 1 && r[0].1.stats.blacklisted == 0,
        "{}",
        r[0].1.stats.line()
    );
}

/// BUNDLE-A `libnum`: float and integer numerals (hex, `1e2`, `2.5`) in a loop do not leave the trace on every iteration. Mutant `tonum_mode_ignored`
/// (the helper converts like the `for` limit does, floats are "no numeral": the guard exits every time).
#[test]
fn ba_num_does_not_exit_on_numerals() {
    let r = run_all(vec![Job::new("ba_num_floats", "always")
        .opts("+verify")
        .limits_s("")]);
    assert!(r[0].1.ok, "{}", r[0].1.stderr);
    assert!(
        r[0].1.stats.exits < 60 && r[0].1.stats.entered >= 1 && r[0].1.stats.blacklisted == 0,
        "{}",
        r[0].1.stats.line()
    );
}

/// BUNDLE-A (K3b: `libnum` / `libnext` / `libfind` are hard-wired on): the recorded library calls make the loops of the programs install and enter traces.
#[test]
fn ba_knobs_change_the_traces() {
    for prog in ["ba_num", "ba_next", "ba_find"] {
        let r = run_all(vec![Job::new(prog, "always").opts("+verify")]);
        assert!(r[0].1.ok, "{prog}: {}", r[0].1.stderr);
        assert!(
            r[0].1.stats.installed >= 1 && r[0].1.stats.entered >= 1,
            "{prog}: {}",
            r[0].1.stats.line()
        );
    }
}

/// HDRSUB: the loop around `string.sub` is peeled with `hdrlib=2` and rolled with `hdrlib=1`. Mutant `hdrlib_sub_always` (peeled at 1).
#[test]
fn hs_sub_peels_only_from_level_2() {
    let mk = |l: &str| {
        Job::new("b8_sub_ring", "always")
            .opts("+verify")
            .limits_s(l)
    };
    let r = run_all(vec![mk("hdrlib=2"), mk("hdrlib=1")]);
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    assert!(
        r[0].1.stats.peeled > r[1].1.stats.peeled,
        "peeled on {} off {}",
        r[0].1.stats.line(),
        r[1].1.stats.line()
    );
}

/// BUNDLE-1 (4): loops with a string `TLEN` / `string.byte` are peeled with the knob and rolled without it. Mutant `hdrlib_never`.
#[test]
fn b1_hdr_peels_length_loops() {
    let mut on = Job::new("b1_hdr", "always").opts("+verify");
    on.limits = "hdrlib=1".into();
    let mut off = Job::new("b1_hdr", "always").opts("+verify");
    off.limits = "hdrlib=0".into();
    let r = run_all(vec![on, off]);
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    assert!(
        r[0].1.stats.peeled > r[1].1.stats.peeled,
        "peeled on {} off {}",
        r[0].1.stats.line(),
        r[1].1.stats.line()
    );
}

/// BUNDLE-1 (2): a function reached only by tail calls is compiled with `tailhook` (the `[jit] compiled` count of the run is higher than
/// without it). Mutant `tailhook_ignored`.
#[test]
fn b1_tail_only_callee_is_compiled() {
    let mk = |l: &str| {
        let mut j = Job::new("b1_tail_only", "on")
            .opts("+allblack")
            .env("RUSTYNAIL_JIT_VERBOSE", "1");
        j.limits = l.into();
        j
    };
    let r = run_all(vec![mk("tailhook=1"), mk("tailhook=0")]);
    let compiled = |e: &str| {
        e.lines()
            .find_map(|l| l.strip_prefix("[jit] compiled "))
            .and_then(|r| r.split_whitespace().next())
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0)
    };
    let (on, off) = (compiled(&r[0].1.stderr), compiled(&r[1].1.stderr));
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    assert!(
        on > off,
        "compiled with the knob {on}, without {off}: {}",
        r[0].1.stderr
    );
}

/// BUNDLE-1 (1): the work gate refuses early firings but keeps the order in which the loops of a nest form their traces: a gate that re-armed
/// every head to the full threshold made the inner loop's trace the one that ran (the program entered ~15x more traces for the same work).
/// Mutant `wgate_full_rearm`.
#[test]
fn b1_wgate_keeps_the_formation_order() {
    let mk = |l: &str| {
        let mut j = Job::new("b1_nest", "on");
        j.limits = l.into();
        j
    };
    let r = run_all(vec![mk("wgate=0"), mk("wgate=60000"), mk("wgate=250000")]);
    for (_, o) in &r {
        assert!(o.ok, "{}", o.stderr);
    }
    let e0 = r[0].1.stats.entered.max(1);
    eprintln!(
        "b1_nest entered per gate: {:?}",
        r.iter().map(|(_, o)| o.stats.entered).collect::<Vec<_>>()
    );
    for (k, (_, o)) in r.iter().enumerate().skip(1) {
        assert!(
            o.stats.entered <= 2 * e0 + 100,
            "gate {k}: entered {} against {} without a gate: {}",
            o.stats.entered,
            e0,
            o.stats.line()
        );
        // (K3b: the old bound alone no longer detects `wgate_full_rearm` (entries 381901 / 381344 / 378746 without the mutant, 381901 / 361538 / 378108 with it): the entries stay within 2%)
        assert!(
            o.stats.entered * 50 >= e0 * 49,
            "gate {k}: entered {} against {} without a gate (more than 2% fewer): {}",
            o.stats.entered,
            e0,
            o.stats.line()
        );
    }
}

/// BUNDLE-H2: the inline stub of an exit inside inlined frames rebuilds the `CallInfo` nodes itself while no side trace is attached. The program
/// `h2_fmat` shows the rebuilt frames to `debug.getinfo` / `debug.traceback`, results wanted, tail frames and hooks; every mode, with side
/// traces off (every such exit is restored by the stub), exit storms, small budgets and `+verify`. Detector of the
/// `fmat_*` mutants.
#[test]
fn h2_frame_materialise() {
    let mut jobs = Vec::new();
    for trace in ["on16", "always"] {
        for (opts, lim) in [
            ("", ""),
            ("+verify", ""),
            ("", "maxside=0"),
            ("+verify", "maxside=0"),
            ("+exitstorm=3 +verify", "maxside=0"),
            ("+exitstorm=7", ""),
            ("+verify", "fck=1,framemin=0"),
        ] {
            let mut j = Job::new("h2_fmat", trace).opts(opts);
            j.limits = format!("{H1_PROC},{lim}");
            jobs.push(j);
        }
        for b in [1, 17] {
            let mut j = Job::new("h2_fmat", trace).budget(b);
            j.limits = format!("{H1_PROC},maxside=0");
            jobs.push(j);
        }
        let mut j = Job::new("h2_fmat", trace).env("RUSTYNAIL_JIT_STRESS", "stackmove");
        j.limits = format!("{H1_PROC},maxside=0");
        jobs.push(j);
    }
    compare(jobs);
}

// ---- BUNDLE-M ---------------------------------------------------------------------------------------------------------------

/// A scratch directory unique to this call (the tests of a binary run on parallel threads of one process).
fn m_scratch(tag: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "tr_core_m_{tag}_{}_{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

/// Hex addresses of a dump differ between two processes; so do pointers stored as 32-bit halves and rip-relative distances of machine code.
fn m_norm_txt(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'0' && b.get(i + 1) == Some(&b'x') {
            out.extend_from_slice(b"0xA");
            i += 2;
            while i < b.len() && b[i].is_ascii_hexdigit() {
                i += 1;
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// Compares two dump directories: the same traces (`trace-<n>.txt`: IR before / after each pass, snapshots, register allocation,
/// micro-ops; `trace-<n>.bin`: machine code, compared by size only), `Err` names the first difference.
fn m_dumps_equal(a: &std::path::Path, b: &std::path::Path) -> Result<usize, String> {
    let list = |d: &std::path::Path| {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .expect("dump dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("trace-"))
            .collect();
        v.sort();
        v
    };
    let (la, lb) = (list(a), list(b));
    if la != lb {
        return Err(format!("trace files differ: {} vs {}", la.len(), lb.len()));
    }
    for f in &la {
        let (x, y) = (
            std::fs::read(a.join(f)).unwrap(),
            std::fs::read(b.join(f)).unwrap(),
        );
        if f.ends_with(".txt") {
            if m_norm_txt(&x) != m_norm_txt(&y) {
                return Err(format!("{f}: text differs"));
            }
        } else if x.len().abs_diff(y.len()) > 16 + x.len() / 50 {
            // (machine code embeds addresses of the process: the length may differ by an imm8 / imm32 choice, the bytes by the addresses;
            // the instruction-level comparison with those masked is `scripts/m_identity.py`)
            return Err(format!(
                "{f}: machine code size differs: {} / {}",
                x.len(),
                y.len()
            ));
        }
    }
    Ok(la.len())
}

/// BUNDLE-M C1: the recorder's lockstep (`limits.lockstep`) is a cross-check, not an input: with it off every trace of every program is the
/// same IR, the same register allocation and the same micro-ops (the machine code is compared instruction by instruction, addresses masked,
/// by `scripts/m_identity.py`; two runs of one setting differ in its address-derived immediates), the same trace statistics and output. Every
/// program of this corpus in `always` and `on2`, limits `lockstep=1` against `lockstep=0` (the knob is the only difference; a trace that
/// exists on one side only is a difference). The twin programs are deterministic, so a mismatch is a real one; a program that records a
/// different number of traces from run to run is reported as flaky and compared once more. Mutants `nr_img_record_skip`,
/// `light_tnew_unregistered`, `light_charge_skip`.
#[test]
fn m_lockstep_identity() {
    let mut progs: Vec<&'static Prog> = selected(std::env::var_os("TR_CORE_ALL").is_none());
    // (a program that was measured nondeterministic run to run, independent of the lockstep: its trace set depends on timing)
    progs.retain(|p| p.name != "j2_gate_sides");
    // (pointer-keyed hash nodes sit at heap-address-dependent places: the trace set differs from run to run, docs/JIT_TRACE.md section 29)
    progs.retain(|p| p.name != "bb_tset_tkey");
    let mut jobs = Vec::new();
    let mut dirs = Vec::new();
    for p in &progs {
        for trace in ["always", "on2"] {
            // (`TR_CORE_LS_B=1` compares the knob with itself: the control that shows how much two runs of one setting differ)
            let other: u32 = std::env::var("TR_CORE_LS_B")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            for ls in [1, other] {
                let d = m_scratch(&format!("{}_{trace}_{ls}", p.name));
                // (the string hash seed is random per process: node indices of `HREFK` and the like follow it)
                let mut j = Job::new(p.name, trace)
                    .env("TR_CORE_DUMPDIR", d.to_str().unwrap())
                    .env("TR_CORE_SEED", "0");
                j.limits = format!("lockstep={ls},recnat=1,recany=1");
                jobs.push(j);
                dirs.push(d);
            }
        }
    }
    let res = run_all(jobs);
    let mut bad = Vec::new();
    let mut traces = 0;
    for (k, pair) in res.chunks(2).enumerate() {
        let (on, off) = (&pair[0], &pair[1]);
        let tag = format!("{} [{}]", on.0.prog, on.0.trace);
        if !on.1.ok || !off.1.ok {
            bad.push(format!("{tag}: a child failed"));
            continue;
        }
        if on.1.result != off.1.result {
            bad.push(format!("{tag}: output differs"));
        }
        let (a, b) = (&on.1.stats, &off.1.stats);
        let key = |s: &TStats| {
            (
                s.recorded,
                s.installed,
                s.flushes,
                s.blacklisted,
                s.refused,
                s.side_recorded,
                s.side_installed,
                s.aborts.clone(),
                s.side_aborts.clone(),
            )
        };
        let (da, db) = (&dirs[2 * k], &dirs[2 * k + 1]);
        match m_dumps_equal(da, db) {
            Ok(n) => traces += n,
            Err(e) => bad.push(format!("{tag}: {e}")),
        }
        if key(a) != key(b) {
            bad.push(format!(
                "{tag}: statistics differ: {} / {}",
                a.line(),
                b.line()
            ));
        }
    }
    if std::env::var_os("TR_CORE_KEEP").is_some() {
        eprintln!(
            "[m_lockstep_identity] dumps kept under {}",
            std::env::temp_dir().display()
        );
    } else {
        for d in &dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }
    assert!(bad.is_empty(), "lockstep on vs off:\n{}", bad.join("\n"));
    assert!(traces > 100, "the corpus produced only {traces} dump files");
}

/// C43 runner survivors: recorded `rawget(t, "str")` (absence proof) and `rawset` (result) in the trace modes, exit storms, budgets and
/// GC stress; traces must run. Detector of `rawget_str_absent_skip`, `rawset_result_nil`.
#[test]
fn rawfn_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for (opts, budget) in [
            ("", 0),
            ("+verify", 0),
            ("+exitstorm=3 +verify", 0),
            ("+exitstorm=7 +verify +randra=5", 0),
            ("", 17),
            ("-loop", 0),
        ] {
            let mut j = Job::new("rawfn_loops", trace).opts(opts);
            if budget != 0 {
                j = j.budget(budget);
            }
            j.limits = String::new();
            jobs.push(j);
        }
        let mut j = Job::new("rawfn_loops", trace).env("RUSTYNAIL_GC_STRESS", "2");
        j.limits = String::new();
        jobs.push(j);
    }
    let res = compare(jobs);
    for (j, o) in &res {
        // (5.4: `rawget` / `rawset` / `next` are not recorded as library calls, `CFunc` aborts the recording: only the output is compared there)
        if j.trace == "on2" && j.opts == "+verify" && !cfg!(rustynail_lua54) {
            assert!(
                o.stats.installed >= 1 && o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.tag(),
                o.stats.line()
            );
        }
    }
}

/// C43: the exit storm must not fail the guard behind the `RANDOM` helper (the generator has advanced; the exit re-executes the `CALL`).
/// Found as an "uvroll miscompile" of `f2_lib`: forwarding upvalue loads only changed how many guards one iteration holds, i.e. which guard
/// the N-th execution hit. Several storm periods (the old failures began at 17), (K3b: `f2*` and `uvsep` hard-wired on). Mutant `rand_storm_guard`.
#[test]
fn random_storm_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for n in [7, 17, 19, 20, 22, 23, 25, 27, 28, 30] {
            for limits in [""] {
                let mut j = Job::new("rand_storm", trace).opts(&format!("+exitstorm={n} +verify"));
                j.limits = limits.into();
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "on2" && j.opts == "+exitstorm=7 +verify" && !j.limits.contains("uvsep") {
            assert!(
                o.stats.installed >= 1 && o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.tag(),
                o.stats.line()
            );
        }
    }
}

/// BUNDLE-L: closure-identity reuse (`cloreuse=1`) in the callee guard of inlined calls: recursion / tail recursion through an upvalue whose closure is swapped for
/// a closure of the same prototype with other upvalues and back, in every mode (the output is the interpreter's), with the knob on and off. Mutant `cloreuse_guard_skip`.
#[test]
fn cloreuse_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in ["cloreuse=0", "cloreuse=1", "cloreuse=1,idfold=0"] {
            for opts in ["+verify", "+exitstorm=3 +verify", "+emurun +verify", ""] {
                jobs.push(Job::new("c64_cloreuse", trace).opts(opts).limits_s(lim));
            }
        }
    }
    jobs.push(Job::new("c64_cloreuse", "t1"));
    let res = compare(jobs);
    for (j, o) in &res {
        // (`idfold=0`: the program swaps the self upvalue of the recursion for another closure mid-run, so with E2 the region checks of the
        // function-entry traces fail in that phase and the entry-failure rule flushes them (docs/JIT_TRACE.md section 34.8); the knob's effect
        // on whether traces run is asserted without E2, the outputs with both)
        if j.trace == "always" && j.limits == "cloreuse=1,idfold=0" && j.opts == "+verify" {
            assert!(
                o.stats.installed >= 1 && o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.tag(),
                o.stats.line()
            );
        }
    }
}

/// Debugging aid, not a check of anything (does nothing unless `TR_ADHOC_FILE` is set): runs the Lua file `TR_ADHOC_FILE` as a
/// program of this harness and compares it with the interpreter. `TR_ADHOC_TRACE` (default `always`; `on2`, `on`), `TR_ADHOC_OPTS`
/// (the `+verify +exitstorm=7 ...` option string) and `TR_ADHOC_LIMITS` (a knob string such as `maxside=9,sidemin=2`) select the job; the
/// harness variables (`TR_CORE_UVSEP`, `TR_CORE_PROCESS`, ...) apply as to every job. Used to minimise miscompiles (docs/JIT_PARKED.md C43).
#[test]
fn adhoc_file() {
    let Ok(file) = std::env::var("TR_ADHOC_FILE") else {
        return;
    };
    let var = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let mut j = Job::new(&format!("@{file}"), &var("TR_ADHOC_TRACE", "always"))
        .opts(&var("TR_ADHOC_OPTS", ""));
    j.limits = var("TR_ADHOC_LIMITS", "");
    // `TR_ADHOC_ENV=K=V,K=V`: the job's child environment (`RUSTYNAIL_GC_STRESS` and `RUSTYNAIL_GC_VERIFY` are removed from the inherited one)
    for kv in var("TR_ADHOC_ENV", "").split(',').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').expect("TR_ADHOC_ENV: K=V,K=V");
        j = j.env(k, v);
    }
    if let Ok(b) = std::env::var("TR_ADHOC_BUDGET") {
        j = j.budget(b.parse().expect("TR_ADHOC_BUDGET: an integer"));
    }
    compare(vec![j]);
}

/// BUNDLE-F `stitch0`: a side recording of a function root that would stitch before its first bytecode is refused (it was an empty trace: an entry, an exit
/// at the same `CALL`, hot again, up to 16 deep). Same output as the interpreter in every mode; with the rule on there are fewer side traces and exits than
/// with it off. Mutant `stitch_side_empty`.
#[test]
fn bf_stitch0_programs() {
    let mut jobs = Vec::new();
    for lim in ["stitch0=0", "stitch0=1"] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
                ("-loop", 0),
            ] {
                let mut j = Job::new("bf_stitch_chain", trace)
                    .opts(opts)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1");
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("bf_stitch_chain", trace)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1")
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
            );
            jobs.push(
                Job::new("bf_stitch_chain", trace)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1")
                    .env("RUSTYNAIL_GC_STRESS", "1"),
            );
            jobs.push(
                Job::new("bf_stitch_chain", trace)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1")
                    .env("TR_CORE_GCMODE", "inc")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            jobs.push(
                Job::new("bf_stitch_chain", trace)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1")
                    .env("TR_CORE_GCMODE", "gen")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            jobs.push(
                Job::new("bf_stitch_chain", trace)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1")
                    .opts("+emurun +verify"),
            );
        }
    }
    jobs.push(Job::new("bf_stitch_chain", "t1"));
    let res = compare(jobs);
    let pick = |lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "bf_stitch_chain"
                    && j.trace == "on2"
                    && j.opts.is_empty()
                    && j.budget.is_none()
                    && j.env.len() == 1
                    && j.limits == lim
            })
            .map(|(_, o)| o)
    };
    let (off, on) = (
        pick("stitch0=0").expect("off job"),
        pick("stitch0=1").expect("on job"),
    );
    assert!(
        on.stats.side_installed < off.stats.side_installed,
        "no empty side traces with the rule on: off {} | on {}",
        off.stats.line(),
        on.stats.line()
    );
    assert!(
        on.stats.exits < off.stats.exits,
        "fewer exits with the rule on: off {} | on {}",
        off.stats.line(),
        on.stats.line()
    );
}

/// BUNDLE-F `fibdiet`: the slimmer native-recursion protocol (room check of the new frame from the register that holds its function index). Tree recursion,
/// the recursion to the stack-overflow limit (depth reached and error message), `pcall` around the recursion, a coroutine inside it and a count hook mid-run give
/// the interpreter's output in every mode, with the piece on and off, under the shipped process defaults (`TR_CORE_PROCESS=1`: the native recursion is a
/// process default). Mutant `fd_room_extent_off` (the check admits frames beyond the stack).
#[test]
fn bf_fibdiet_programs() {
    let mut jobs = Vec::new();
    for lim in ["fibdiet=0", "fibdiet=1"] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("", 17),
                ("-loop", 0),
            ] {
                let mut j = Job::new("bf_rec", trace)
                    .opts(opts)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1");
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new("bf_rec", trace)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1")
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
            );
            jobs.push(
                Job::new("bf_rec", trace)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1")
                    .env("RUSTYNAIL_GC_STRESS", "1"),
            );
            jobs.push(
                Job::new("bf_rec", trace)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1")
                    .env("TR_CORE_GCMODE", "inc")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            jobs.push(
                Job::new("bf_rec", trace)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1")
                    .env("TR_CORE_GCMODE", "gen")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            jobs.push(
                Job::new("bf_rec", trace)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1")
                    .opts("+emurun +verify"),
            );
        }
    }
    jobs.push(Job::new("bf_rec", "t1"));
    // the recursion to the overflow limit: the depth reached and the message equal the interpreter's (a check that is off by a slot moves the depth)
    for lim in ["fibdiet=0", "fibdiet=1"] {
        for trace in ["always", "on2", "on"] {
            for (opts, budget) in [("", 0), ("+verify", 0), ("", 17), ("-loop", 0)] {
                let mut j = Job::new("bf_rec_deep", trace)
                    .opts(opts)
                    .limits_s(lim)
                    .env("TR_CORE_PROCESS", "1");
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
        }
    }
    jobs.push(Job::new("bf_rec_deep", "t1"));
    compare(jobs);
}

/// BUNDLE-J (`centry`): Lua functions called from C (sort comparators, gsub callbacks, pcall'd functions) enter compiled code as C-entered function roots.
/// Every program computes what the interpreter computes with `centry=0/1/2` and `centrymin=0` (no weight rule) in both trace modes, with the lockstep,
/// exit storms, a small budget, GC stress and the emulator; the sort programs install a C-entered root.
#[test]
fn centry_programs_run_on_traces() {
    let mut jobs = Vec::new();
    for p in [
        "j1_sort_objects",
        "j1_callbacks",
        "j1_errors",
        "j1_gc_hooks",
    ] {
        for trace in ["always", "on2"] {
            for l in [
                "centry=2,centrymin=0",
                "centry=1,centrymin=0",
                "centry=2",
                "centry=0",
            ] {
                jobs.push(Job::new(p, trace).limits_s(l).opts("+verify"));
            }
            jobs.push(
                Job::new(p, trace)
                    .limits_s("centry=2,centrymin=0")
                    .opts("+exitstorm=3 +verify"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("centry=2,centrymin=0")
                    .opts("+exitstorm=7 +verify +randra=5"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("centry=2,centrymin=0")
                    .budget(17),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("centry=2,centrymin=0")
                    .opts("+emurun +verify"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("centry=2,centrymin=0")
                    .env("RUSTYNAIL_GC_STRESS", "2"),
            );
            jobs.push(
                Job::new(p, trace)
                    .limits_s("centry=2,centrymin=0")
                    .env("RUSTYNAIL_GC_STRESS", "1"),
            );
        }
        jobs.push(Job::new(p, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "j1_sort_objects"
            && j.trace == "always"
            && j.limits == "centry=2,centrymin=0"
            && j.opts == "+verify"
        {
            assert!(
                o.stats.installed >= 1,
                "{}: no trace installed: {}",
                j.prog,
                o.stats.line()
            );
        }
    }
}

/// Detector of the `centry` mutants `centry_fnmin_kept`, `centry_weight_ignored`, `centry_no_head`, `centry_not_promoted`: the smallest comparator (`a > b`: a handful
/// of bytecodes, no `CALL`) is a C-entered function root with `centrymin=0` (a trace is installed and entered for the calls from `table.sort`), and with the default
/// weight rule it is too light to repay the entry from C (the traces entered stay a small fraction of the calls).
#[test]
fn centry_small_comparator_is_a_root() {
    let res = compare(vec![
        Job::new("j1_small_cmp", "always")
            .limits_s("centry=2,centrymin=0")
            .opts("+verify"),
        Job::new("j1_small_cmp", "always")
            .limits_s("centry=2")
            .opts("+verify"),
        Job::new("j1_small_cmp", "always")
            .limits_s("centry=0")
            .opts("+verify"),
        Job::new("j1_small_cmp", "on2").limits_s("centry=2,centrymin=0"),
    ]);
    for (j, o) in &res {
        match (j.trace.as_str(), j.limits.as_str()) {
            ("always", "centry=2,centrymin=0") | ("on2", "centry=2,centrymin=0") => {
                assert!(
                    o.stats.installed >= 1,
                    "{} {}: no C-entered root installed: {}",
                    j.prog,
                    j.limits,
                    o.stats.line()
                );
                assert!(
                    o.stats.entered >= 1000,
                    "{} {}: the calls from C do not enter the root: {}",
                    j.prog,
                    j.limits,
                    o.stats.line()
                );
            }
            ("always", "centry=2") => {
                assert!(
                    o.stats.entered < 500,
                    "{}: the light root is entered from C (weight rule): {}",
                    j.prog,
                    o.stats.line()
                );
            }
            ("always", "centry=0") => {
                assert!(
                    o.stats.entered < 500,
                    "{}: entered from C with centry=0: {}",
                    j.prog,
                    o.stats.line()
                );
            }
            _ => {}
        }
    }
}

/// Detector of the `centry` mutant `centry_black_keeps_entering`: the C-entered head of a comparator that cannot be traced goes `Black`, and the calls from C then
/// stay in the interpreter (the entries stay a small fraction of the calls: 40 sorts of 60 elements make over 10000 comparator calls).
#[test]
fn centry_blacklisted_comparator_leaves_c_entry() {
    let res = compare(vec![
        Job::new("j1_loop_cmp", "always")
            .limits_s("centry=2,centrymin=0")
            .opts("+verify"),
        Job::new("j1_loop_cmp", "on2").limits_s("centry=2,centrymin=0"),
        Job::new("j1_loop_cmp", "always").limits_s("centry=0"),
    ]);
    for (j, o) in &res {
        if j.limits.starts_with("centry=2") {
            assert!(
                o.stats.c_registered >= 1,
                "{} {}: no C-entered prototype registered: {}",
                j.prog,
                j.trace,
                o.stats.line()
            );
            assert!(
                o.stats.blacklisted >= 1,
                "{} {}: the comparator head was not blacklisted: {}",
                j.prog,
                j.trace,
                o.stats.line()
            );
            assert!(
                o.stats.c_entries < 1500,
                "{} {}: {} calls from C entered compiled code after the head went black: {}",
                j.prog,
                j.trace,
                o.stats.c_entries,
                o.stats.line()
            );
        }
    }
}

/// Detector of the `centry` mutant `centry_wait_ignored`: a registered C-entered function is entered only from its `centrywait`-th hot event, so with a long wait the root
/// is entered for fewer of the calls than with none.
#[test]
fn centry_registration_waits_for_hot_calls() {
    let res = compare(vec![
        Job::new("j1_small_cmp", "always").limits_s("centry=2,centrymin=0,centrywait=0"),
        Job::new("j1_small_cmp", "always").limits_s("centry=2,centrymin=0,centrywait=400"),
    ]);
    let ent = |w: &str| {
        res.iter()
            .find(|(j, _)| j.limits.ends_with(w))
            .map(|(_, o)| o.stats.entered)
            .unwrap()
    };
    assert!(
        ent("centrywait=0") >= ent("centrywait=400") + 300,
        "a long wait does not delay the registration: {} vs {}",
        ent("centrywait=0"),
        ent("centrywait=400")
    );
}

/// BUNDLE-P P2 `f2ifl`: the `F2I` guard behind a `FFLOOR` is `cvttsd2si; cmp r, 1; jo`. Floor / ceil of floats at the edges of the integer range (NaN, +-inf, +-2^63,
/// -2^63 - 1024, 0.5, -0.5, huge values, integral floats) and of exactly -2^63 (the one conservative exit) give the interpreter's output in every trace mode with and
/// without the knob, plain and with `+verify`, the emulator, exit storms and budgets. `bp_floor_minint` exits at the guard with the knob (never without it).
/// Mutants `f2ifl_all` (the cheap guard also behind other conversions: `bp_floor` indexes with non-integral floats), `f2ifl_never` (the exit counts of
/// `bp_floor_minint` do not differ).
#[test]
fn bp_f2ifl_programs() {
    const LIMS: [&str; 2] = ["f2ifl=0", "f2ifl=1"];
    let mut jobs = Vec::new();
    for prog in ["bp_floor", "bp_floor_minint"] {
        for trace in ["always", "on2", "on"] {
            for lim in LIMS {
                for (opts, budget) in [
                    ("", 0),
                    ("+verify", 0),
                    ("+exitstorm=3 +verify", 0),
                    ("", 17),
                    ("-loop", 0),
                ] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(lim);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_GC_STRESS", "2"),
                );
                jobs.push(Job::new(prog, trace).limits_s(lim).opts("+emurun +verify"));
            }
        }
        jobs.push(Job::new(prog, "t1"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts == "+verify" && j.env.is_empty() {
            assert!(
                o.stats.entered >= 1,
                "{}: traces did not run: {}",
                j.tag(),
                o.stats.line()
            );
        }
    }
    // the conservative exit: the floor of exactly -2^63 leaves the trace with the knob, and only with it
    let find = |lim: &str| {
        res.iter()
            .find(|(k, _)| {
                k.prog == "bp_floor_minint"
                    && k.trace == "always"
                    && k.opts == "+verify"
                    && k.limits == lim
                    && k.env.is_empty()
            })
            .map(|(_, o)| o.stats.exits)
            .expect("job")
    };
    let (off, on) = (find("f2ifl=0"), find("f2ifl=1"));
    assert!(on > off, "f2ifl=1 exits {on} not above f2ifl=0 exits {off}");
}

/// BUNDLE-Q `t1q`: tier-1 `EQ` of objects (bit 0: same payload, both metatables absent / flagged without `__eq`, `jit_cmp` for the rest) and `MOD` / `MODK` with a float
/// operand (bit 1: `jit_fmod`). `bq_eq` (same table, distinct tables with and without metatables, `__eq` returning true / false / 1 / nil / "x", `__eq` on one operand
/// only (both orders), `__eq` added / removed / replaced after the absence was cached, `setmetatable` changing the answer, erroring and yielding `__eq`, functions,
/// coroutines, userdata (io files), long strings, NaN, numbers) and `bq_mod` (every sign combination, zeros, `-0.0`, inf, NaN, huge values, integer / float mixes, a
/// zero divisor of both kinds, `minint % -1`) give the interpreter's output in every trace mode and in tier 1 alone, with the bits 0 / 1 / 2 / 3, plain and `+verify`,
/// exit storms, budgets, GC stress, stack moves and the emulator. In tier 1 alone compiled code executes more bytecodes (fewer exits) with the bit than without it.
/// Mutants `t1q_eq_same_false`, `t1q_eq_nomm_true`, `t1q_eq_second_mm_skip` (`bq_eq`), `t1q_mod_sign_skip`, `t1q_mod_negzero`, `t1q_mod_inf_fix` (`bq_mod`).
#[test]
fn bq_t1q_programs() {
    let mut jobs = Vec::new();
    for prog in ["bq_eq", "bq_mod"] {
        for trace in ["t1", "always", "on2", "on"] {
            for lim in ["t1q=0", "t1q=1", "t1q=2", "t1q=3"] {
                jobs.push(Job::new(prog, trace).limits_s(lim));
                if trace != "t1" {
                    jobs.push(Job::new(prog, trace).opts("+verify").limits_s(lim));
                }
            }
            if trace != "t1" {
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s("t1q=3"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+emurun +verify")
                        .limits_s("t1q=3"),
                );
                jobs.push(Job::new(prog, trace).budget(17).limits_s("t1q=3"));
            }
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s("t1q=3"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "1")
                    .limits_s("t1q=3"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .limits_s("t1q=3"),
            );
        }
        jobs.push(Job::new(prog, "t1"));
        jobs.push(Job::new(prog, "on"));
    }
    let res = compare(jobs);
    let find = |prog: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == prog
                    && j.trace == "t1"
                    && j.limits == lim
                    && j.opts.is_empty()
                    && j.env.is_empty()
                    && j.budget.is_none()
            })
            .map(|(_, o)| o.insns)
            .expect("job")
    };
    // (`Out::insns` = bytecodes executed by compiled code: the answered cases and the float modulo no longer leave tier 1 to the interpreter)
    for (prog, bit) in [("bq_eq", "t1q=1"), ("bq_mod", "t1q=2")] {
        let (off, on) = (find(prog, "t1q=0"), find(prog, bit));
        eprintln!("{prog} [t1] compiled-code instructions: t1q=0 {off}, {bit} {on}");
        assert!(
            on > off,
            "{prog}: {bit} runs {on} compiled-code instructions, t1q=0 runs {off}"
        );
    }
    assert!(
        find("bq_eq", "t1q=3") >= find("bq_eq", "t1q=1")
            && find("bq_mod", "t1q=3") >= find("bq_mod", "t1q=2")
    );
}

/// BUNDLE-S S2 `amt`: array reads / stores of tables that have a metatable are recorded (a non-nil element: raw access; a nil element: the flag guard of `__index` /
/// `__newindex`). `bs_amt` (no `__index`, Lua and table `__index`, holes punched and refilled mid-loop, `__index` added / removed / replaced after the absence
/// was cached, `setmetatable(t, nil)`, mixed tables in one loop, zero / negative / huge / float / string keys, stores over existing and nil slots with a `__newindex`
/// that is added / removed / replaced, erroring, redirecting and rawset-ing `__newindex`, a yielding `__index` in a coroutine) gives the interpreter's output in every trace
/// mode, with `amt` 0 and 1, plain and `+verify`, exit storms, budgets, GC stress, stack moves and the emulator; with `amt=1` the `MetaTable` aborts of the array
/// accesses are gone (fewer than with `amt=0`). Mutants `amt_get_nil_skip`, `amt_set_nil_skip`, `amt_set_old_skip`.
#[test]
fn bs_amt_programs() {
    let mut jobs = Vec::new();
    for prog in ["bs_amt"] {
        for trace in ["always", "on2", "on"] {
            for lim in ["amt=0", "amt=1"] {
                for (opts, budget) in [
                    ("", 0),
                    ("+verify", 0),
                    ("+exitstorm=3 +verify", 0),
                    ("", 17),
                    ("-loop +verify", 0),
                ] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(lim);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_GC_STRESS", "2"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s(lim)
                        .env("RUSTYNAIL_GC_STRESS", "1"),
                );
                jobs.push(Job::new(prog, trace).limits_s(lim).opts("+emurun +verify"));
            }
        }
        jobs.push(Job::new(prog, "t1"));
        jobs.push(Job::new(prog, "on"));
    }
    let res = compare(jobs);
    let find = |lim: &str| {
        res.iter()
            .find(|(k, _)| {
                k.prog == "bs_amt"
                    && k.trace == "always"
                    && k.opts == "+verify"
                    && k.limits == lim
                    && k.env.is_empty()
            })
            .map(|(_, o)| o.stats.aborts.get("MetaTable").copied().unwrap_or(0))
            .expect("job")
    };
    let (off, on) = (find("amt=0"), find("amt=1"));
    eprintln!("bs_amt MetaTable aborts: amt=0 {off}, amt=1 {on}");
    assert!(
        off > on,
        "amt=1 MetaTable aborts {on} not below amt=0 aborts {off}"
    );
}

/// BUNDLE-S S1 `t1q` bits 2 / 3: tier-1 table reads whose `__index` is a Lua function and stores whose `__newindex` is a Lua function run the handler as an in-place frame
/// of compiled code (`jit_get` / `jit_set` push it, `jit_mm_ret` finishes the instruction). `bs_ixmm` (getfield / gettable / geti / self / gettabup through function
/// `__index`, chains of tables ending in a function, handlers returning none / many values, erroring, yielding, tracebacks and `debug` calls from the handler, a hook
/// installed from the handler, the metatable / the handler / the table mutated mid-loop, runaway recursion, strings / numbers / userdata not affected, odd keys, and the
/// same for `__newindex` in all four store instructions) gives the interpreter's output in every trace mode and in tier 1 alone, with the bits 0 / 4 / 8 / 12 / 15, plain
/// and `+verify`, exit storms, budgets, GC stress, stack moves and the emulator. In tier 1 alone compiled code executes more bytecodes (fewer exits) with the bits.
/// Mutants `s1_self_skip`, `s1_get_dst_off`, `s1_savedpc_skip`, `s1_count_skip`, `s1_pay_skip`, `s1_land_skip`, `s1_obj_orig`.
#[test]
fn bs_ixmm_programs() {
    let mut jobs = Vec::new();
    for prog in ["bs_ixmm"] {
        for trace in ["t1", "always", "on2", "on"] {
            for lim in ["t1q=1", "t1q=5", "t1q=9", "t1q=13", "t1q=15"] {
                jobs.push(Job::new(prog, trace).limits_s(lim));
                if trace != "t1" {
                    jobs.push(Job::new(prog, trace).opts("+verify").limits_s(lim));
                }
            }
            if trace != "t1" {
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s("t1q=13"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+emurun +verify")
                        .limits_s("t1q=13"),
                );
            }
            jobs.push(Job::new(prog, trace).budget(17).limits_s("t1q=13"));
            jobs.push(Job::new(prog, trace).budget(1000).limits_s("t1q=13"));
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s("t1q=13"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "1")
                    .limits_s("t1q=13"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .limits_s("t1q=13"),
            );
        }
        jobs.push(Job::new(prog, "t1"));
        jobs.push(Job::new(prog, "on"));
    }
    // (with `t15_oracle` the instruction count of the compiled run equals the interpreter's: the pre-paid counts of the block are given back and paid again)
    #[cfg(feature = "t15_oracle")]
    for prog in ["bs_ixmm"] {
        for b in [None, Some(3), Some(17), Some(200)] {
            for trace in ["always", "on2"] {
                let mut j = Job::new(prog, trace).limits_s("t1q=13");
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    let find = |lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "bs_ixmm"
                    && j.trace == "t1"
                    && j.limits == lim
                    && j.opts.is_empty()
                    && j.env.is_empty()
                    && j.budget.is_none()
            })
            .map(|(_, o)| o.insns)
            .expect("job")
    };
    // (`Out::insns` = bytecodes executed by compiled code: the metamethod frames no longer leave tier 1)
    let base = find("t1q=1");
    for lim in ["t1q=5", "t1q=9", "t1q=13"] {
        let on = find(lim);
        eprintln!("bs_ixmm [t1] compiled-code instructions: t1q=1 {base}, {lim} {on}");
        assert!(
            on > base,
            "{lim} runs {on} compiled-code instructions, t1q=1 runs {base}"
        );
    }
}

/// BUNDLE-V V1 `t1q` bits 4 / 5: tier-1 arithmetic / bitwise / unary metamethods (`Cold::ArithMm`) run the Lua handler as an in-place frame with private (flagged) continuation
/// entries (bit 4), and `TAILCALL` / the general `RETURN` (several or open results, vararg frames) inside a metamethod frame stay in compiled code (bit 5; a native tail callee
/// finishes the caller's instruction through `jit_mm_pop`). `bv_mm` (every arithmetic and bitwise operator with a table on either side and with constants, handlers that tail
/// call a Lua function / a vararg function / natives / `__call` tables and chains, handlers returning 0 / 1 / many / odd values, erroring handlers with tracebacks, `debug` calls and
/// hooks from handlers, yields (also through a tail-called `coroutine.yield`), metatables mutated by the handler, deep and runaway recursion, `__lt` / `__le` / `__eq` / `__len` / `__concat`
/// handlers with tail calls, the vararg `__call` constructor, closures created by handlers) gives the interpreter's output in every trace mode and in tier 1 alone, with the bits
/// 0 / 4 / 5 / 4+5 on top of 13, plain and `+verify`, exit storms, budgets, GC stress, stack moves and the emulator. Mutants: see `tr::mutants` (`bv_*`).
#[test]
fn bv_mm_programs() {
    let mut jobs = Vec::new();
    for prog in ["bv_mm"] {
        for trace in ["t1", "always", "on2", "on"] {
            for lim in [
                "t1q=13", "t1q=29", "t1q=45", "t1q=77", "t1q=125", "t1q=112", "t1q=1",
            ] {
                jobs.push(Job::new(prog, trace).limits_s(lim));
                if trace != "t1" {
                    jobs.push(Job::new(prog, trace).opts("+verify").limits_s(lim));
                }
            }
            if trace != "t1" {
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s("t1q=125"),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+emurun +verify")
                        .limits_s("t1q=125"),
                );
            }
            jobs.push(Job::new(prog, trace).budget(17).limits_s("t1q=125"));
            jobs.push(Job::new(prog, trace).budget(1000).limits_s("t1q=125"));
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s("t1q=125"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "1")
                    .limits_s("t1q=125"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .limits_s("t1q=125"),
            );
        }
        jobs.push(Job::new(prog, "t1"));
        jobs.push(Job::new(prog, "on"));
    }
    #[cfg(feature = "t15_oracle")]
    for prog in ["bv_mm"] {
        for b in [None, Some(3), Some(17), Some(200)] {
            for trace in ["always", "on2"] {
                let mut j = Job::new(prog, trace).limits_s("t1q=125");
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    let find = |lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "bv_mm"
                    && j.trace == "t1"
                    && j.limits == lim
                    && j.opts.is_empty()
                    && j.env.is_empty()
                    && j.budget.is_none()
            })
            .map(|(_, o)| o.insns)
            .expect("job")
    };
    // (`Out::insns` = bytecodes executed by compiled code: the metamethod frames no longer leave tier 1)
    let base = find("t1q=13");
    for lim in ["t1q=29", "t1q=125"] {
        let on = find(lim);
        eprintln!("bv_mm [t1] compiled-code instructions: t1q=13 {base}, {lim} {on}");
        assert!(
            on > base,
            "{lim} runs {on} compiled-code instructions, t1q=13 runs {base}"
        );
    }
}

/// BUNDLE-V V2 `upbar`: `SETUPVAL` of a collectable value into a real upvalue cell is recorded as `USTORE` + `TBAR` (aux 1: the forward barrier on the `UpVal`), instead
/// of aborting `Nyi(Setupval)`. `bv_upbar` (LRU list with head / tail upvalues, stored kinds, an upvalue that aliases a register of the loop's frame, open upvalues
/// shared between coroutines, closed upvalues, stores from metamethods; `collectgarbage("step")` in the loops) gives the interpreter's output in every trace mode with
/// `upbar` 0 / 1, plain and `+verify`, exit storms, GC stress 1 / 2 in both collectors (`GC_VERIFY`), stack moves and the emulator. Mutant `upbar_skip` (no barrier).
#[test]
fn bv_upbar_programs() {
    let mut jobs = Vec::new();
    for prog in ["bv_upbar"] {
        for trace in ["always", "on2", "on"] {
            for lim in ["upbar=0", "upbar=1"] {
                jobs.push(Job::new(prog, trace).limits_s(lim));
                jobs.push(Job::new(prog, trace).opts("+verify").limits_s(lim));
            }
            jobs.push(
                Job::new(prog, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s("upbar=1"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .opts("+emurun +verify")
                    .limits_s("upbar=1"),
            );
            jobs.push(Job::new(prog, trace).budget(17).limits_s("upbar=1"));
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s("upbar=1"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "1")
                    .limits_s("upbar=1"),
            );
            // (`Heap::verify` after every step: a black upvalue that holds a white value, the missing barrier, is reported at once)
            jobs.push(
                Job::new(prog, trace)
                    .env("TR_CORE_GCMODE", "inc")
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_GC_VERIFY", "1")
                    .limits_s("upbar=1"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("TR_CORE_GCMODE", "gen")
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_GC_VERIFY", "1")
                    .limits_s("upbar=1"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("TR_CORE_GCMODE", "inc")
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s("upbar=1"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("TR_CORE_GCMODE", "gen")
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s("upbar=1"),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .limits_s("upbar=1"),
            );
        }
        jobs.push(Job::new(prog, "t1"));
        jobs.push(Job::new(prog, "on"));
    }
    let res = compare(jobs);
    let setupval_aborts = |lim: &str| -> usize {
        res.iter()
            .find(|(j, _)| {
                j.prog == "bv_upbar"
                    && j.trace == "always"
                    && j.limits == lim
                    && j.opts.is_empty()
                    && j.env.is_empty()
                    && j.budget.is_none()
            })
            .map(|(_, o)| {
                o.stats
                    .aborts
                    .iter()
                    .filter(|(k, _)| k.starts_with("Nyi"))
                    .map(|(_, n)| *n as usize)
                    .sum()
            })
            .expect("job")
    };
    eprintln!(
        "bv_upbar Nyi(Setupval) aborts: upbar=0 {}, upbar=1 {}",
        setupval_aborts("upbar=0"),
        setupval_aborts("upbar=1")
    );
}

/// Y5: the forward barrier of an upvalue store (`upbar`: `USTORE` + `TBAR` aux 1, helper `jit_tr_barrier` with `b` = 1) in real runs. The inline test calls the
/// helper only for a black upvalue and a white value, a case the hand-built asm test (`tr_asm::hand_upvalue_tbar_calls_the_barrier_exactly_for_black_upvalues_and_white_values`)
/// proves in isolation and `bv_upbar` reaches only a handful of times. `y5_upbar_black`: a 40000-table heap (the incremental mark phase spans many steps; the
/// generational cell and closure become old) and a loop that stores a fresh table into two closed cells, in both collector modes: the child's `[trace] barrier
/// helper calls` line must show upvalue barrier calls (`barrier_upvalue` > 0), and the output must equal the interpreter's. `y5_upbar_black_small` runs under
/// GC stress with `Heap::verify` after every step (a white table referenced from a black cell is reported at once). Mutants `upbar_skip`, `upbar_asm_skip`.
#[test]
fn y5_upbar_black_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for gm in ["inc", "gen"] {
            jobs.push(
                Job::new("y5_upbar_black", trace)
                    .env("TR_CORE_GCMODE", gm)
                    .limits_s("upbar=1"),
            );
            jobs.push(
                Job::new("y5_upbar_black", trace)
                    .env("TR_CORE_GCMODE", gm)
                    .opts("+verify")
                    .limits_s("upbar=1"),
            );
            jobs.push(
                Job::new("y5_upbar_black", trace)
                    .env("TR_CORE_GCMODE", gm)
                    .limits_s("upbar=0"),
            );
            for stress in ["1", "2"] {
                jobs.push(
                    Job::new("y5_upbar_black_small", trace)
                        .env("TR_CORE_GCMODE", gm)
                        .env("RUSTYNAIL_GC_STRESS", stress)
                        .env("RUSTYNAIL_GC_VERIFY", "1")
                        .limits_s("upbar=1"),
                );
            }
            jobs.push(
                Job::new("y5_upbar_black_small", trace)
                    .env("TR_CORE_GCMODE", gm)
                    .env("RUSTYNAIL_GC_VERIFY", "1")
                    .limits_s("upbar=1"),
            );
        }
        jobs.push(
            Job::new("y5_upbar_black", trace)
                .budget(17)
                .limits_s("upbar=1"),
        );
        jobs.push(
            Job::new("y5_upbar_black", trace)
                .opts("+exitstorm=3 +verify")
                .limits_s("upbar=1"),
        );
    }
    jobs.push(Job::new("y5_upbar_black", "t1"));
    let res = compare(jobs);
    for gm in ["inc", "gen"] {
        let o = res
            .iter()
            .find(|(j, _)| {
                j.prog == "y5_upbar_black"
                    && j.trace == "always"
                    && j.limits == "upbar=1"
                    && j.opts.is_empty()
                    && j.budget.is_none()
                    && j.env.iter().any(|(k, v)| k == "TR_CORE_GCMODE" && v == gm)
            })
            .map(|(_, o)| o)
            .expect("job");
        eprintln!(
            "y5_upbar_black [{gm}] barrier helper calls: table {} upvalue {}",
            o.stats.barrier_table, o.stats.barrier_upvalue
        );
        assert!(o.stats.barrier_upvalue > 0, "y5_upbar_black [{gm}]: no real run reached the upvalue barrier (black upvalue, white value): {}", o.stats.line());
    }
}

/// Y2: the exit storm does not fail the guard behind a `TSET` (`table.insert` / `t[#t + 1] = v` in a trace): found by `tr_oracle::oracle_exits` on
/// `bench/programs/table_array` with `+exitstorm=7 +randra=5` (a spurious exit after the store resumed at the `CALL`: the element was stored twice).
/// `y2_insert_storm` gives the interpreter's output in every trace mode under storms of several periods and RA seeds. Test-only machinery (a real
/// failure of that guard means nothing was stored); the exemption is `asm::guard_label`'s `alloc_guard`.
#[test]
fn y2_tset_storm_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for opts in [
            "+exitstorm=7 +randra=5",
            "+exitstorm=7",
            "+exitstorm=3 +verify",
            "+exitstorm=5 +randra=5 +verify",
            "+exitstorm=11 +randra=5",
            "+exitstorm=2 +randra=9 -loop",
        ] {
            jobs.push(Job::new("y2_insert_storm", trace).opts(opts));
        }
    }
    compare(jobs);
}

/// BUNDLE-VA: `table.move` of a range of the same table (overlapping, copy order forward / backward) is unrolled in the trace as interleaved element
/// loads and stores. A guard that fails between two stores (a later source element changes type: natural, no storm needed) exits to the `CALL`, which the
/// interpreter re-runs from the start over the half-moved elements: the result differs unless the loads (and their guards) all come before the first
/// store. `va_tmove_overlap` gives the interpreter's output in the trace modes, plain and under storms (`br_lib` `+exitstorm=7` found it).
/// Mutant `tmove_no_preread`.
#[test]
fn va_tmove_overlap_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for opts in [
            "",
            "+verify",
            "-fwd -cse",
            "+exitstorm=7",
            "-fold -cse +exitstorm=7",
            "+exitstorm=3 +verify",
        ] {
            jobs.push(Job::new("va_tmove_overlap", trace).opts(opts));
        }
    }
    compare(jobs);
}

/// BUNDLE-TM: the unrolled `table.move` over ONE table emits the bounds / metatable guards of all destination elements before the first store. With
/// the optimiser not merging them (`-cse`, or a destination index no source index covers) a guard sat between two stores, and a failing one (every guard
/// fails every N-th execution under `+exitstorm`) made the interpreter re-run the `CALL` over the half-moved table (`br_lib` `m2`, `1,3,3,3,3,4,4,8,9,10`).
/// `tm_tmove_guards` gives the interpreter's output in the trace modes under storms with and without the passes. Mutant `tmove_interleaved_guards`.
#[test]
fn tm_tmove_guards_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2", "on"] {
        for opts in [
            "",
            "+verify",
            "-cse",
            "-fold -cse",
            "+exitstorm=7",
            "-cse +exitstorm=7",
            "-fold -cse +exitstorm=7",
            "-fold -cse +exitstorm=3 +verify",
            "-cse +exitstorm=5 +emurun",
        ] {
            jobs.push(Job::new("tm_tmove_guards", trace).opts(opts));
        }
    }
    compare(jobs);
}

/// BUNDLE-P P1 / C45 `rearmside` + `rearmclean`: a rearmed tick enters a young head (fewer than `REARM_MIN_ENTRIES` entries of its root trace) when its family already has
/// `rearmside` installed side traces and (`rearmclean=1`) the family is clean: no failed side recording, no unrolled callee loop. `bp_rearm_young_clean` (a loop with a four-class
/// dispatch: one side trace per class; the family never fails a side recording) gives the interpreter's output in every trace mode, with the knob at 0 / 1 / 2 / 64, clean
/// test on and off, plain and `+verify`, exit storms, budgets, GC stress and the emulator; with the production tick period (`on`) the knob makes the rearmed tick enter
/// the head (`rearm_enters` above the R1 run's). `bp_rearm_young_dirty` is the same loop whose family had a failed side recording: with the clean test on it is entered
/// exactly as often as with `rearmside=0`, with it off (`rearmclean=0`) it is entered (so the test is what keeps it out). Mutants `rearmside_never`, `rearmside_any`,
/// `rearmclean_ignores_faults`, `rearmclean_ignores_la` (`bp_rearm_young_la`), `rearmclean_default_ignored` (the rule itself: `tr_policy::bp_rearmside_rule`).
#[test]
fn bp_rearmside_programs() {
    let mut jobs = Vec::new();
    // the `while` loop of `bp_rearm_young_la` is only unrolled into the caller's trace (not traced as a root of its own first) behind the start gate of a process (`wgate`)
    let lim_of = |prog: &str, l: &str| {
        if prog == "bp_rearm_young_la" {
            format!("{l},wgate=30000")
        } else {
            l.to_string()
        }
    };
    for prog in [
        "bp_rearm_young_clean",
        "bp_rearm_young_dirty",
        "bp_rearm_young_la",
    ] {
        for trace in ["always", "on2", "on"] {
            for lim in [
                "rearmside=0",
                "rearmside=1",
                "rearmside=2",
                "rearmside=2,rearmclean=0",
                "rearmside=64",
            ] {
                jobs.push(
                    Job::new(prog, trace)
                        .opts("+verify")
                        .limits_s(&lim_of(prog, lim)),
                );
                jobs.push(Job::new(prog, trace).limits_s(&lim_of(prog, lim)));
            }
            jobs.push(
                Job::new(prog, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(&lim_of(prog, "rearmside=2")),
            );
            jobs.push(
                Job::new(prog, trace)
                    .opts("+exitstorm=7 +verify +randra=5")
                    .limits_s(&lim_of(prog, "rearmside=1,rearmclean=0")),
            );
            jobs.push(
                Job::new(prog, trace)
                    .budget(17)
                    .limits_s(&lim_of(prog, "rearmside=2")),
            );
            jobs.push(
                Job::new(prog, trace)
                    .opts("+emurun +verify")
                    .limits_s(&lim_of(prog, "rearmside=2")),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(&lim_of(prog, "rearmside=2")),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_GC_STRESS", "1")
                    .limits_s(&lim_of(prog, "rearmside=2")),
            );
            jobs.push(
                Job::new(prog, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .limits_s(&lim_of(prog, "rearmside=2")),
            );
        }
        jobs.push(Job::new(prog, "t1"));
    }
    let res = compare(jobs);
    let find = |prog: &str, lim: &str| {
        let lim = lim_of(prog, lim);
        res.iter()
            .find(|(j, _)| {
                j.prog == prog
                    && j.trace == "on"
                    && j.limits == lim
                    && j.opts.is_empty()
                    && j.env.is_empty()
                    && j.budget.is_none()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    // the clean twin: the production default (rearmside=2, rearmclean=1) enters the young head
    let (off, on, plain) = (
        find("bp_rearm_young_clean", "rearmside=0"),
        find("bp_rearm_young_clean", "rearmside=2"),
        find("bp_rearm_young_clean", "rearmside=2,rearmclean=0"),
    );
    eprintln!("bp_rearm_young_clean [on] rearmside=0: armed {} entered {} | rearmside=2: armed {} entered {} | rearmclean=0: entered {}", off.rearm_arms, off.rearm_enters, on.rearm_arms, on.rearm_enters, plain.rearm_enters);
    assert!(
        on.rearm_enters > off.rearm_enters,
        "rearmside=2 enters the clean young head: {} vs {}",
        on.rearm_enters,
        off.rearm_enters
    );
    assert_eq!(
        on.side_failed, 0,
        "the clean twin has no failed side recording"
    );
    assert_eq!(on.rearm_unclean, (0, 0), "the clean twin is never refused");
    // the faulty twin: kept out by the clean test, entered without it
    let (off, on, plain) = (
        find("bp_rearm_young_dirty", "rearmside=0"),
        find("bp_rearm_young_dirty", "rearmside=2"),
        find("bp_rearm_young_dirty", "rearmside=2,rearmclean=0"),
    );
    eprintln!("bp_rearm_young_dirty [on] rearmside=0: entered {} | rearmside=2: entered {} | rearmclean=0: entered {} (failed side recordings {})", off.rearm_enters, on.rearm_enters, plain.rearm_enters, on.side_failed);
    assert!(
        on.side_failed > 0,
        "the faulty twin has a failed side recording"
    );
    assert_eq!(
        on.rearm_enters, off.rearm_enters,
        "a family with a failed side recording is not entered young: {} vs {}",
        on.rearm_enters, off.rearm_enters
    );
    assert!(
        plain.rearm_enters > off.rearm_enters,
        "without the clean test the faulty family is entered: {} vs {}",
        plain.rearm_enters,
        off.rearm_enters
    );
    assert!(
        on.rearm_unclean.0 > 0,
        "the refusals are counted: {:?}",
        on.rearm_unclean
    );
    assert_eq!(plain.rearm_unclean, (0, 0), "rearmclean=0 refuses nothing");
    // the loopany twin: refused for the unrolled callee loop (mutant `rearmclean_ignores_la`)
    let (on, plain) = (
        find("bp_rearm_young_la", "rearmside=2"),
        find("bp_rearm_young_la", "rearmside=2,rearmclean=0"),
    );
    eprintln!(
        "bp_rearm_young_la [on] rearmside=2: entered {} unclean {:?} | rearmclean=0: entered {}",
        on.rearm_enters, on.rearm_unclean, plain.rearm_enters
    );
    assert!(
        on.rearm_unclean.1 > 0,
        "a family that unrolled a callee loop is refused: {:?}",
        on.rearm_unclean
    );
    assert_eq!(plain.rearm_unclean, (0, 0), "rearmclean=0 refuses nothing");
}

// ---- BUNDLE-N: RETF (docs/JIT_PARKED.md C38) ------------------------------------------------------------------------------------------------

const NR_PROGNAMES: &[&str] = &[
    "n_retf_basic",
    "n_retf_tail",
    "n_retf_multret",
    "n_retf_ccaller",
    "n_retf_two_sites",
    "n_retf_mm",
    "n_retf_getlocal",
    "n_retf_hook",
    "n_retf_vararg_caller",
    "n_retf_closeret",
    "n_retf_coro",
    "n_retf_deep",
    "n_retf_gc",
    "n_retf_results",
    "n_retf_upvalue_alias",
    "n_retf_mr_hot",
    "n_retf_continue",
    "n_retf_untraced",
    "n_retf_relink",
    "n_retf_recursion",
    "n_retf_two_levels",
    "n_retf_after_exits",
    "n_retf_types",
    "n_retf_upvals",
    "n_retf_poly",
    "n_retf_swap",
    "n_retf_failafter",
    "n_retf_relink2",
];

/// BUNDLE-N: every `n_retf_*` program in the whole matrix (trace modes, exit storms, random allocation, budgets, GC stress 1 / 2 in both collector
/// modes, stack moves, the emulator) with `retf=1`, `retf=0` (the control) and the process default (retf=3).
#[test]
fn nr_matrix() {
    let only = std::env::var("TR_CORE_ONLY").ok();
    for p in NR_PROGNAMES
        .iter()
        .filter(|p| only.as_ref().is_none_or(|o| p.contains(o.as_str())))
    {
        assert!(!compare(ba_jobs(
            p,
            &[
                "retf=1,retfmax=1",
                "retf=1,retfmax=2",
                "retf=3,retfmax=2",
                "retf=7,retfmax=3",
                "retf=0",
                ""
            ]
        ))
        .is_empty());
    }
}

/// BUNDLE-N: a callee loop that exits often gets a side trace that pops into the caller (`retf` counts the installed traces with a `RETF`), and the
/// run's output equals the interpreter's; with the knob off there is none. Mutants `retf_slot_remap_off`, `retf_results_dest_off`,
/// `retf_known_unshifted`, `retf_model_slots_unshifted`, `retf_multret_top_unmapped`, `retf_root_func_stale` (the lockstep aborts the recording
/// or the output changes).
#[test]
fn nr_retf_traces_are_installed() {
    let mk = |l: &str| Job::new("n_retf_hot", "always").opts("+verify").limits_s(l);
    let r = run_all(vec![
        mk("retf=1,retfmax=1,lazyci=0,dynunroll=0"),
        mk("retf=0"),
    ]);
    assert!(r[0].1.ok && r[1].1.ok, "{}", r[0].1.stderr);
    // (5.4 pops only from a `RETURN0`, see `retf54_sift_program`)
    assert_eq!(
        r[0].1.stats.retf >= 1,
        cfg!(not(rustynail_lua54)),
        "RETF trace installed: {}",
        r[0].1.stats.line()
    );
    assert_eq!(r[1].1.stats.retf, 0);
    assert_eq!(r[0].1.result, r[1].1.result);
    for p in [
        "n_retf_basic",
        "n_retf_tail",
        "n_retf_two_sites",
        "n_retf_mr_hot",
        "n_retf_continue",
        "n_retf_two_levels",
    ] {
        let r = run_all(vec![Job::new(p, "always")
            .opts("+verify")
            .limits_s("retf=1,retfmax=1,lazyci=0,dynunroll=0")]);
        assert!(r[0].1.ok, "{p}: {}", r[0].1.stderr);
        // (5.4 pops only from a `RETURN0` of a loop family: these programs return results; `retf54_sift_program` has the 5.4 shape)
        if cfg!(rustynail_lua54) {
            assert_eq!(r[0].1.stats.retf, 0, "{p}: {}", r[0].1.stats.line());
        } else {
            assert!(
                r[0].1.stats.retf >= 1,
                "{p}: no RETF trace installed: {}",
                r[0].1.stats.line()
            );
        }
    }
}

/// A side trace of a loop inside a callee that returns nothing pops into the caller's loop (`tests/vm/tables_26_retf_sift.lua`), on 5.4
/// too: the interpreter's output in lockstep, under exit storms and GC stress, with a `RETF` trace installed.
#[test]
fn retf54_sift_program() {
    let prog = format!(
        "@{}/../../tests/vm/tables_26_retf_sift.lua",
        env!("CARGO_MANIFEST_DIR")
    );
    let lim = "retf=179,retfmax=1,lazyci=0,dynunroll=0";
    let mut jobs = vec![Job::new(&prog, "always").opts("+verify").limits_s(lim)];
    for trace in ["always", "on2"] {
        jobs.push(Job::new(&prog, trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new(&prog, trace).opts("+exitstorm=7 +verify +randra=5"));
        jobs.push(Job::new(&prog, trace).env("RUSTYNAIL_GC_STRESS", "2"));
    }
    // a segmented side trace under the oracle and another register allocation: the detector of `dlink_oracle_first` on 5.4, where the
    // programs of `s93_latent_stale_slot` form none
    jobs.push(Job::new(&prog, "always").opts("+verify -fwd +randra=13"));
    let res = compare(jobs.into_iter().map(|j| j.seed(0)).collect());
    let (j, o) = &res[0];
    assert!(
        o.stats.retf >= 1,
        "{}: no RETF trace: {}",
        j.prog,
        o.stats.line()
    );
}

/// BUNDLE-N-B (N3a/N3b): the programs that need the recording to go on in the caller (types of the caller's registers, the caller's closure, two levels, caller loop
/// heads, the re-pushed callee) under `retf=7`, with exit storms and `+verify` (the segment oracle), against the knob off. RETF traces must be installed.
/// Mutants of the continued recording: `retf_known_unshifted`, `retf_func_ref_stale`, `retf_model_func_stale`, `retf_entry_hoist`, `retf_entry_checks_past`,
/// `retf_untraced_aborts`, `retf_second_return_aborts`, `relink_jumps_to_land`, `relink_savedpc_off`.
#[test]
fn nr_n3_programs() {
    // (section 75.7: `dynunroll=0`, the trace shapes asserted here are those of an `InnerLoop` refusal)
    let lim = "retf=7,retfmax=3,lazyci=0,dynunroll=0"; // (RETF never pops into a possibly lazy-aware caller: these programs have loop-free callers)
    for p in [
        "n_retf_types",
        "n_retf_upvals",
        "n_retf_continue",
        "n_retf_two_levels",
        "n_retf_relink",
        "n_retf_untraced",
        "n_retf_upvalue_alias",
        "n_retf_recursion",
        "n_retf_poly",
        "n_retf_swap",
        "n_retf_failafter",
        "n_retf_relink2",
    ] {
        let jobs = vec![
            Job::new(p, "always").opts("+verify").limits_s(lim),
            Job::new(p, "always")
                .opts("+exitstorm=3 +verify")
                .limits_s(lim),
            Job::new(p, "always")
                .opts("+exitstorm=7 +randra=5 +verify")
                .limits_s(lim),
            Job::new(p, "always").opts("+verify").limits_s("retf=0"),
        ];
        let r = run_all(jobs);
        let off = r.last().unwrap().1.clone();
        assert!(off.ok, "{p}: {}", off.stderr);
        for (j, o) in &r[..3] {
            assert!(o.ok, "{p} [{}]: {}", j.opts, o.stderr);
            assert_eq!(
                o.result, off.result,
                "{p} [{}]: output differs from the knob-off run",
                j.opts
            );
        }
        if cfg!(rustynail_lua54) {
            // (5.4: these programs return results, which do not pop)
            assert_eq!(r[0].1.stats.retf, 0, "{p}: {}", r[0].1.stats.line());
        } else if !matches!(
            p,
            "n_retf_upvalue_alias" | "n_retf_recursion" | "n_retf_relink2" | "n_retf_failafter"
        ) {
            assert!(
                r[0].1.stats.retf >= 1,
                "{p}: no RETF trace installed: {}",
                r[0].1.stats.line()
            );
        }
    }
}

/// N3b (`retf` bit 1): the frame-linking exit of a side trace (the "re-push" into a callee loop trace) is an inline stub: it rebuilds the frames itself and jumps through
/// the head's dispatch cell. Programs `c38_side`, `c38_side2` with `sidenest=1,retf=2` (no RETF recorded): same output as the interpreter in every mode, and
/// the callee's loop trace is entered as often as with the handler path. Mutants `relink_jumps_to_land` (the stub lands in tier 1 behind the head: the loop trace
/// is entered less), `relink_savedpc_off`.
#[test]
fn n3b_relink_stub_programs() {
    let mut jobs = Vec::new();
    for p in ["c38_side", "c38_side2"] {
        for trace in ["always", "on2"] {
            for lim in ["sidenest=1,retf=0", "sidenest=1,retf=2"] {
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .opts("+exitstorm=3 +randra=5")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
            }
        }
    }
    let res = compare(jobs);
    let find = |p: &str, trace: &str, lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == p
                    && j.trace == trace
                    && j.limits == lim
                    && j.opts == "+verify"
                    && j.env.is_empty()
            })
            .map(|(_, o)| o.stats.clone())
            .expect("job")
    };
    for p in ["c38_side", "c38_side2"] {
        for trace in ["always", "on2"] {
            let (h, st) = (
                find(p, trace, "sidenest=1,retf=0"),
                find(p, trace, "sidenest=1,retf=2"),
            );
            eprintln!("{p} [{trace}] handler: {} | stub: {}", h.line(), st.line());
            if p == "c38_side" {
                assert!(
                    st.side_links >= 1,
                    "{p} [{trace}]: no linking side trace: {}",
                    st.line()
                );
                assert!(
                    20 * st.entered >= 19 * h.entered,
                    "{p} [{trace}]: the loop trace is entered less through the stub: {} vs {}",
                    st.entered,
                    h.entered
                );
            }
        }
    }
}

/// K5 (`slotlive`): a store into a slot that the trace already proved non-nil (a typed load of the same slot, or a store of a non-nil value) needs no
/// `__newindex` guard and no old-value check. Same output as the interpreter in every mode for the programs that try to break the fact (a nil written in
/// between through another reference that is another table when the trace is recorded, through a variable key or index, a table loaded again after a store
/// changed the field it comes from, another index of the same array, a metatable installed in the loop), with the rule on and off; and the traces of the
/// effect program have fewer metatable / flag loads with it. Detector of `slotlive_nil_between`, `slotlive_index_off` and `slotlive_hload_stale`.
#[test]
fn k5_slotlive_programs() {
    let progs = [
        "k5_01_slotlive_hash",
        "k5_02_slotlive_array",
        "k5_03_slotlive_effect",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            for lim in ["slotlive=1", "slotlive=0"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s(lim),
                );
                jobs.push(
                    Job::new(p, trace)
                        .opts("+exitstorm=7 +verify +randra=5")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).opts("-loop").limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .opts("-fwd -cse -loop -sink")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
            }
        }
    }
    compare(jobs);
    // the effect: the metatable / flag loads of the traces of the effect program
    let count = |lim: &str| -> usize {
        let d = m_scratch(&format!("k5_{}", lim.replace('=', "")));
        let mut j = Job::new("k5_03_slotlive_effect", "always")
            .env("TR_CORE_DUMPDIR", d.to_str().unwrap())
            .env("TR_CORE_SEED", "0");
        j.limits = lim.to_string();
        let res = run_all(vec![j]);
        assert!(res[0].1.ok, "{lim}: child failed");
        let mut n = 0;
        for e in std::fs::read_dir(&d).expect("dump dir").flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !(name.starts_with("trace-") && name.ends_with(".txt")) {
                continue;
            }
            let text = std::fs::read_to_string(e.path()).expect("dump");
            for l in text.lines().take_while(|l| !l.starts_with("S0 ")) {
                let w: Vec<&str> = l.split_whitespace().collect();
                // `FLOAD <ty> %t <field>`: field 2 = metatable, 3 = flags
                if let Some(k) = w.iter().position(|x| *x == "FLOAD") {
                    if matches!(w.last(), Some(&"2") | Some(&"3")) && w.len() > k + 3 {
                        n += 1;
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&d);
        n
    };
    let (on, off) = (count("slotlive=1"), count("slotlive=0"));
    eprintln!("k5 metatable / flag loads: slotlive=1 {on}, slotlive=0 {off}");
    assert!(on < off, "slotlive removes guards: {on} vs {off}");
}

/// K7: the loop optimiser never makes a PHI of an `AREF` (an address is a base and an index, not a value; the assembler refuses an unfused `AREF`).
/// The heap sift-down with `s = l` (the next iteration's `h[i]` is the previous iteration's `h[l]`) used to abort `Compile(asm-unsupported)` in
/// `always`; with the body `AREF` re-emitted it compiles. Same output as the interpreter in every mode, and no `Compile(asm-` abort in `always`.
/// Detector of `aref_phi_cse`.
#[test]
fn k7_aref_phi_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        jobs.push(Job::new("k7_01_aref_phi", trace));
        jobs.push(Job::new("k7_01_aref_phi", trace).opts("+verify"));
        jobs.push(Job::new("k7_01_aref_phi", trace).opts("+exitstorm=3 +verify"));
        jobs.push(Job::new("k7_01_aref_phi", trace).opts("+exitstorm=7 +verify +randra=5"));
        jobs.push(Job::new("k7_01_aref_phi", trace).opts("-loop"));
        jobs.push(Job::new("k7_01_aref_phi", trace).budget(17));
        jobs.push(Job::new("k7_01_aref_phi", trace).env("RUSTYNAIL_GC_STRESS", "2"));
        jobs.push(Job::new("k7_01_aref_phi", trace).opts("+emurun +verify"));
        jobs.push(Job::new("k7_01_aref_phi", trace).limits_s("aidx=0"));
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.trace == "always" && j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() {
            let bad: Vec<_> = o
                .stats
                .aborts
                .keys()
                .filter(|k| k.starts_with("Compile(asm"))
                .collect();
            assert!(
                bad.is_empty(),
                "{}: asm refusals {:?}: {}",
                j.prog,
                bad,
                o.stats.line()
            );
        }
    }
}

/// S1 (`lazystub`, docs/JIT_TRACE.md section 31): exit stubs assembled at the first exit (the handler assembles the stub, patches the branches to it and
/// resumes in it with the registers of the exit). Twins: every job runs with `lazystub=1` and `lazystub=0` (every stub with the trace); both equal the
/// interpreter, and since a deferred exit runs exactly the stub the eager assembly would have emitted, the twins take the same exits and install the same
/// traces (exit counts, installs, side traces). Programs: `s1_lazy_exits` (first exits with live floats / integers, inlined frames, sunk tables, hot
/// exits), frame materialising stubs (`h2_fmat`), sunk-frame stubs with side traces (`sinkf_side`, `j1_sinkf`), register-carrying exits
/// (`r1_nbody_pairs`), frame-cell side traces (`s1_frame_sides`), `r14` allocated (`xregs=3`), chain re-orders over frame-cell `mat_stub` exits
/// (`s1_dbl_chain`, P3 `chainre`: the double-counting snapshots must be told to the installer by the deferred stubs too). Every job pins the
/// string-hash seed (section 33: the exits of `sinkf_side` under `+exitstorm=7` follow the seed, and the twins ran with two random seeds); the
/// storm job of `sinkf_side` also runs at seed 13, whose formation takes 105 more exits. Detector of `lazystub_resume_xmm`, `lazystub_resume_v8`,
/// `lazystub_reloadk`, `lazystub_dbl_skip` (through `s1_dbl_chain`: 1 vs 5 re-orders), `lazystub_site_rel_pos`. One exception to the counter identity:
/// `s1_frame_sides` with the shipped `heatside` under `+exitstorm=7 +randra=5` forms after the process's memory layout (a malloc tunable or the
/// verbose level moves it as much as the stubs do), so only its output is compared; since section 111-I also its `heatside=0` twin.
#[test]
fn s1_lazystub_programs() {
    let progs: [(&str, &str); 10] = [
        ("s1_lazy_exits", ""),
        ("s1_lazy_exits", "xregs=3"),
        ("h2_fmat", ""),
        ("sinkf_side", ""),
        ("j1_sinkf", ""),
        ("r1_nbody_pairs", ""),
        // (the shipped `heatside` and `heatside=0`: the counters of the shipped job under `+exitstorm=7 +randra=5` are not compared, see `layout_sensitive`)
        ("s1_frame_sides", ""),
        ("s1_frame_sides", "heatside=0"),
        ("p2_xregs", "xregs=3"),
        (
            "s1_dbl_chain",
            // (section 52: `resink` off: the chain of side traces this program builds is the one of the eager / deferred double-counting stubs)
            "chainre=95,chainn=1000,ncallee=1,chaindepth=0,maxside=64,resink=0",
        ),
    ];
    let mut jobs = Vec::new();
    for (prog, extra) in progs {
        for trace in ["always", "on2"] {
            // (E6 `dlink` bit 0 links exits only with deferred stubs and a linked exit is not counted: both twins run without it)
            for lz in ["lazystub=1,dlink=2", "lazystub=0,dlink=2"] {
                let lim = if extra.is_empty() {
                    lz.to_string()
                } else {
                    format!("{lz},{extra}")
                };
                for (opts, budget) in [
                    ("", 0),
                    ("+verify", 0),
                    ("+exitstorm=3 +verify", 0),
                    ("+exitstorm=7 +verify +randra=5", 0),
                    ("", 17),
                ] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(&lim);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
                jobs.push(
                    Job::new(prog, trace)
                        .env("RUSTYNAIL_GC_STRESS", "2")
                        .limits_s(&lim),
                );
                jobs.push(
                    Job::new(prog, trace)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                        .limits_s(&lim),
                );
                if prog == "sinkf_side" {
                    jobs.push(
                        Job::new(prog, trace)
                            .opts("+exitstorm=7 +verify +randra=5")
                            .limits_s(&lim)
                            .seed(13),
                    );
                }
            }
        }
    }
    let jobs = jobs
        .into_iter()
        .map(|j| if j.seed.is_none() { j.seed(0) } else { j })
        .collect();
    let res = compare(jobs);
    let key = |j: &Job| {
        format!(
            "{}|{}|{}|{:?}|{:?}|{:?}|{}",
            j.prog,
            j.trace,
            j.opts,
            j.budget,
            j.env,
            j.seed,
            j.limits.replace("lazystub=1", "").replace("lazystub=0", "")
        )
    };
    let mut eager: BTreeMap<String, TStats> = BTreeMap::new();
    for (j, o) in &res {
        if j.limits.contains("lazystub=0") {
            assert_eq!(o.stats.dstubs, 0, "{}: lazystub=0 deferred stubs", j.tag());
            eager.insert(key(j), o.stats.clone());
        }
    }
    let mut built = 0;
    for (j, o) in &res {
        if !j.limits.contains("lazystub=1") {
            continue;
        }
        let s = &o.stats;
        assert_eq!(
            s.dstub_failed,
            0,
            "{}: deferred stubs not assembled: {}",
            j.tag(),
            s.line()
        );
        assert!(s.dstub_patched <= s.dstubs, "{}", j.tag());
        built += s.dstubs;
        let e = &eager[&key(j)];
        // The formation of `s1_frame_sides` under `+exitstorm=7 +randra=5` follows the process's memory layout, not the stubs: with the shipped
        // `heatside` the eager twin forms with exits 112294 / 189 side traces and the lazy one with 110530 / 184, but the eager twin alone gives
        // 110530 at `TR_CORE_VERBOSE=2` or `MALLOC_TOP_PAD_=1048576`, and `GLIBC_TUNABLES=glibc.malloc.tcache_count=0` swaps the two (lazy 112294,
        // eager 110530); `heatside=0` moves the same way under that tunable (106987 / 108332). No semantic change, so only the output (checked
        // against the interpreter by `compare`) is required of the shipped job; its `heatside=0` twin keeps the counter identity (it holds at the
        // default layout). Section 111-I: after the merge of 111A and 111B the `heatside=0` twin moved too (lazy 105053 exits / 197 side traces,
        // eager 98830 / 204; `MALLOC_TOP_PAD_=1048576`: 91946 / 205 against 88356 / 206; `glibc.malloc.tcache_count=0`: equal), so neither twin of
        // this program under `+exitstorm=7` compares counters; the other option sets of `s1_frame_sides` still do.
        let layout_sensitive = j.prog == "s1_frame_sides" && j.opts.contains("+exitstorm=7");
        if layout_sensitive {
            continue;
        }
        // the twins behave alike: the same exits, the same traces, the same chain re-orders
        assert_eq!(
            (
                s.exits,
                s.installed,
                s.side_installed,
                s.recorded,
                s.chain_flushes
            ),
            (
                e.exits,
                e.installed,
                e.side_installed,
                e.recorded,
                e.chain_flushes
            ),
            "{}: lazystub=1 and lazystub=0 differ\n  lazy  {}\n  eager {}",
            j.tag(),
            s.line(),
            e.line()
        );
        if j.prog == "s1_lazy_exits"
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.budget.is_none()
        {
            assert!(
                s.dstubs >= 1,
                "{}: no deferred stub was assembled: {}",
                j.tag(),
                s.line()
            );
            assert!(
                s.code_bytes < e.code_bytes,
                "{}: trace code {} B lazy, {} B eager",
                j.tag(),
                s.code_bytes,
                e.code_bytes
            );
        }
        if j.prog == "s1_dbl_chain" && j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() {
            // (the detector of `lazystub_dbl_skip` needs deferred frame-cell stubs on a re-ordered chain)
            assert!(
                s.chain_flushes >= 1 && s.dstubs >= 1 && s.stub_frames >= 1,
                "{}: no chain re-order over deferred frame stubs: {}",
                j.tag(),
                s.line()
            );
        }
    }
    assert!(built > 0, "no deferred stub was assembled in any job");
}

/// P1 (`presize`, docs/JIT_TRACE.md section 32): `p1_presize` (the seed-0 script `tests/vm_seed0/p1_presize_order.lua`, whose interpreter output
/// `tr_presize` checks against the reference) in every trace mode with `+verify`, exit storms (the guard of the presizing `NEWREF` is exempt: it
/// fails only when the helper did nothing), count budgets, GC stress 1 / 2 (generational and incremental), the stack-move stress, the
/// emulator, without sinking, and with `presize=0` (the twin: no group): every run prints the interpreter's layouts. With the knob on, groups are
/// presized (two keys always, more keys when the recorded interpreter layout equals the presized one). Detector of `p1_image_check_skip` (a
/// group of 3+ keys whose growth layout differs is presized: `pairs` order), `p1_window_any` (a guard inside the group: its exit leaves a
/// presized table, a later integer key goes to the hash part), `p1_memo_any` (the `__newindex` guard of the second store is left out across a
/// `setmetatable`), `p1_memo_dunder` (left out after a `__newindex` store into a table that is its own metatable) and `presize_no_free`
/// (the accounted bytes drift: the heap's leak check at the end).
#[test]
fn p1_presize_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in ["presize=1", "presize=0"] {
            for (opts, budget) in [
                ("", 0),
                ("+verify", 0),
                ("+exitstorm=3 +verify", 0),
                ("+exitstorm=7 +verify +randra=5", 0),
                ("-sink", 0),
                ("", 17),
            ] {
                let mut j = Job::new("p1_presize", trace).opts(opts).limits_s(lim);
                if budget != 0 {
                    j = j.budget(budget);
                }
                jobs.push(j);
            }
            for gc in ["1", "2"] {
                jobs.push(
                    Job::new("p1_presize", trace)
                        .env("RUSTYNAIL_GC_STRESS", gc)
                        .limits_s(lim),
                );
                jobs.push(
                    Job::new("p1_presize", trace)
                        .env("RUSTYNAIL_GC_STRESS", gc)
                        .env("RUSTYNAIL_GC_MODE", "inc")
                        .limits_s(lim),
                );
            }
            jobs.push(
                Job::new("p1_presize", trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .limits_s(lim),
            );
        }
        jobs.push(Job::new("p1_presize", trace).opts("+emurun"));
    }
    // (the seed pinned per job: `set_var` leaked it into the children of the tests running at the same time)
    let res = compare(jobs.into_iter().map(|j| j.seed(0)).collect());
    for (j, o) in &res {
        if j.limits.contains("presize=0") {
            assert_eq!(o.stats.presized, 0, "{}: presize=0 presized", j.tag());
        } else if j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() {
            assert!(
                o.stats.presized >= 4,
                "{}: too few presized groups: {}",
                j.tag(),
                o.stats.presized
            );
        }
    }
}

/// E1 (`recunroll`, docs/JIT_TRACE.md section 34): up-recursion unrolling. The recursion programs (shapes, depth to `stack overflow`, errors and
/// tracebacks at depth, `pcall` at every level, coroutines yielding inside the recursion, hooks installed from inside it, a finalizer) in every
/// trace mode with unrolling off, adaptive, and fixed at `k = 2 / 3 / 4`, under `+verify`, exit storms, budgets 3 / 17 / 200, GC stress 1 / 2 in
/// both collector modes and stack-move stress: same output as the interpreter. The fixed-`k` runs install unrolled traces (the stats line).
/// Detector of the frame mutants `h9_inl_push_skip`, `h9_inl_savedpc_off`, `h9_inl_bump_off`, `h9_maxci_short`.
#[test]
fn e1_unroll_programs() {
    let progs = [
        "e1_01_unroll_shapes",
        "e1_02_unroll_depth_errors",
        "e1_03_unroll_coro_hooks",
        "h7_02_rec_shapes",
        "h7_04_rec_depth_limit",
        "k6_01_leaf_heavy_recursion",
        "k6_04_deep_errors_coroutines",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        let heavy = p.contains("depth") || p.contains("deep");
        for trace in ["always", "on2"] {
            for lim in [
                "recunroll=0",
                "recunroll=1",
                "recunroll=2,unrollk=2",
                "recunroll=2",
                "recunroll=2,unrollk=4",
            ] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            if heavy {
                continue;
            }
            for lim in ["recunroll=2", "recunroll=2,unrollk=4"] {
                jobs.push(
                    Job::new(p, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s(lim),
                );
                for b in [3, 17, 200] {
                    jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
                }
                for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                    let mut j = Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", gc)
                        .limits_s(lim);
                    if mode == "inc" {
                        j = j.env("RUSTYNAIL_GC_MODE", "inc");
                    }
                    jobs.push(j);
                }
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                        .limits_s(lim),
                );
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.limits == "recunroll=0" {
            assert_eq!(
                o.stats.unroll_installed,
                0,
                "{}: unrolled with recunroll=0",
                j.tag()
            );
        }
    }
    for p in ["e1_01_unroll_shapes", "h7_02_rec_shapes"] {
        for trace in ["always", "on2"] {
            let o = res
                .iter()
                .find(|(j, _)| {
                    j.prog == p
                        && j.trace == trace
                        && j.limits == "recunroll=2"
                        && j.opts.is_empty()
                        && j.env.is_empty()
                        && j.budget.is_none()
                })
                .map(|(_, o)| o)
                .expect("job");
            assert!(
                o.stats.unroll_installed >= 2,
                "{p} {trace}: unrolled traces {}",
                o.stats.unroll_installed
            );
        }
    }
}

/// E1 (docs/JIT_TRACE.md section 34.2): the adaptive policy. Method recursion is not unrolled (`e1_04_unroll_method_only`: no unrolled trace with
/// `recunroll=1`; detector of `h9_shape_any`); the code-growth rule with a tiny budget (`unrollcode=1`) demotes the unrolled prototypes and their
/// families are flushed at a later hot exit through the handler (detectors of `h9_code_rule_never`, `h9_doom_never`); outputs equal the
/// interpreter's throughout.
#[test]
fn e1_unroll_policy_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for opts in ["", "+verify"] {
            for lim in ["recunroll=1", "recunroll=2"] {
                jobs.push(
                    Job::new("e1_04_unroll_method_only", trace)
                        .opts(opts)
                        .limits_s(lim),
                );
            }
            for p in ["e1_01_unroll_shapes", "k6_01_leaf_heavy_recursion"] {
                for lim in ["recunroll=1,unrollcode=1", "recunroll=1"] {
                    jobs.push(Job::new(p, trace).opts(opts).limits_s(lim));
                }
            }
        }
        jobs.push(
            Job::new("e1_01_unroll_shapes", trace)
                .env("RUSTYNAIL_GC_STRESS", "2")
                .limits_s("recunroll=1,unrollcode=1"),
        );
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog == "e1_04_unroll_method_only" && j.limits == "recunroll=1" {
            assert_eq!(
                o.stats.unroll_installed,
                0,
                "{}: method recursion unrolled",
                j.tag()
            );
        }
        if j.prog == "e1_01_unroll_shapes" && j.limits.contains("unrollcode=1") && j.env.is_empty()
        {
            assert!(
                o.stats.unroll_demoted >= 1,
                "{}: no demotion by the code-growth rule",
                j.tag()
            );
            assert!(
                o.stats.unroll_flushed >= 1,
                "{}: no doomed family flushed",
                j.tag()
            );
        }
        if j.prog == "e1_01_unroll_shapes" && j.limits == "recunroll=1" {
            assert!(
                o.stats.unroll_installed >= 2,
                "{}: adaptive mode installed {}",
                j.tag(),
                o.stats.unroll_installed
            );
        }
    }
}

/// E2 (`idfold`, docs/JIT_TRACE.md section 34): region-scoped callee identity. Every way the self upvalue or the function value can change
/// (the main chunk, `debug.setupvalue` from a leaf while frames of the old region are suspended, `debug.upvaluejoin`, a global, many closures of
/// one prototype, crossed self upvalues, `__call` / `__index` replaced, upvalue stores inside the family, a field switched to another closure)
/// and the recursion programs, with folding off / on, alone and with unrolling, under `+verify`, exit storms, budgets, GC stress 1 / 2 in both
/// collector modes and stack-move stress: same output as the interpreter. Folded traces are installed and the family rule fires.
/// Detector of `idfold_outer_unchecked`, `idfold_rootret_inner`, `idfold_ustore_family`, `idfold_push_proto`.
#[test]
fn e2_idfold_programs() {
    let progs = [
        "e2_01_idfold_callee_switch",
        "k6_02_path_switch",
        "e1_01_unroll_shapes",
        "e1_02_unroll_depth_errors",
        "e1_03_unroll_coro_hooks",
        "h7_02_rec_shapes",
        "h7_03_rec_closures_varargs",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        let heavy = p.contains("depth");
        for trace in ["always", "on2"] {
            for lim in [
                "idfold=0,recunroll=0",
                "idfold=1,recunroll=0",
                "idfold=1,recunroll=1",
                "idfold=1,recunroll=2",
            ] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            if heavy {
                continue;
            }
            for lim in ["idfold=1,recunroll=0", "idfold=1,recunroll=2"] {
                jobs.push(
                    Job::new(p, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s(lim),
                );
                for b in [3, 17] {
                    jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
                }
                for (gc, mode) in [("1", "gen"), ("2", "gen"), ("2", "inc")] {
                    let mut j = Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", gc)
                        .limits_s(lim);
                    if mode == "inc" {
                        j = j.env("RUSTYNAIL_GC_MODE", "inc");
                    }
                    jobs.push(j);
                }
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                        .limits_s(lim),
                );
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.limits.starts_with("idfold=0") {
            assert_eq!(
                o.stats.idfold_traces,
                0,
                "{}: folded with idfold=0",
                j.tag()
            );
        }
        if j.prog == "e2_01_idfold_callee_switch"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.budget.is_none()
            && j.limits.starts_with("idfold=1")
        {
            assert!(
                o.stats.idfold_traces >= 2,
                "{}: folded traces {}",
                j.tag(),
                o.stats.idfold_traces
            );
            assert!(
                o.stats.idfold_ustore >= 1,
                "{}: the family rule never fired",
                j.tag()
            );
        }
    }
}

/// E4 (`lazyloop`, docs/JIT_TRACE.md section 35): recursion families with loops. `e4_01` (permute, queens, trees, while / break / generic-for
/// loops around the self-call, a helper called in the loop, the self upvalue switched, many closures) and `e4_02` (stack overflow depth and
/// message, errors and tracebacks at depth, pcall at every level, yields, hooks installed from inside, getinfo, a finalizer, a metatable changed
/// during method recursion) x `lazyloop` 0 / 1 / 2 (2: E1 may unroll them), `+verify`; for `lazyloop=1`: exit storm, budgets 3 / 17 / 200, GC
/// stress 1 / 2 in both collector modes, stack-move stress; `e4_03` (loop-first families), `e4_04` (a callee's `RETF` side traces beside
/// lazy-aware callers with loops), `k6_02`, `deep_recursion`. Asserts that lazy-aware candidates exist with the knob on (`e4_01`) and none with
/// it off. (The decision rule itself: `tr_policy::e4_policy`; which root compiles first depends on the trace mode.)
#[test]
fn e4_lazyloop_programs() {
    let progs = [
        "e4_01_lazy_loop_shapes",
        "e4_02_lazy_loop_errors",
        "e4_03_lazy_loop_policy",
        "e4_04_lazy_loop_retf",
        "k6_02_path_switch",
        "deep_recursion",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        let heavy = p.contains("errors") || p.contains("deep");
        for trace in ["always", "on2"] {
            for lim in ["lazyloop=0", "lazyloop=1", "lazyloop=2"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            let lim = "lazyloop=1";
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            for b in [3, 17, 200] {
                if heavy && b != 17 {
                    continue;
                }
                jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
            }
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                if heavy && gc == "1" {
                    continue;
                }
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .limits_s(lim),
            );
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.limits == "lazyloop=0" {
            assert_eq!(
                o.stats.lazyloop_on,
                0,
                "{}: lazy-aware with lazyloop=0",
                j.tag()
            );
        }
        let plain = j.opts.is_empty() && j.env.is_empty() && j.budget.is_none();
        if j.prog == "e4_01_lazy_loop_shapes" && plain && j.limits == "lazyloop=1" {
            assert!(
                o.stats.lazyloop_on >= 2,
                "{}: lazy-aware candidates {}",
                j.tag(),
                o.stats.lazyloop_on
            );
        }
    }
}

/// E6 (`dlink`, docs/JIT_TRACE.md section 36.3): direct exit-to-side links in lazy-aware recursion families and the budget register across native
/// transfers. `e6_01` (fib with a live value at the leaf guard, a tree whose leaves take four paths, method recursion with a loop, a side trace that inlines
/// a `load`ed function collected between rounds (the side trace is flushed alone and re-attached: the unlink), the region left by a C call in a leaf, a
/// count hook installed from inside, errors from depth), the recursion programs of E1 / E4 / E5 x `dlink` 0 / 1 / 2 / 3, `+verify`; for `dlink=3`:
/// exit storm, budgets 3 / 17 / 200, GC stress 1 / 2 in both collector modes, stack-move stress, `lazypoison=1`; with the oracle feature the
/// instruction-count identity (TR5: the folded refund) at budgets none / 3 / 17. Asserts direct links with the knob on (and unlinks in `e6_01`) and
/// none with it off.
#[test]
fn e6_dlink_programs() {
    let progs = [
        "e6_01_dlink",
        "e1_01_unroll_shapes",
        "e4_01_lazy_loop_shapes",
        "e5_01_method_identity",
        "e6_00_lazy_side_entry",
        "deep_recursion",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        let heavy = p.contains("deep");
        for trace in ["always", "on2"] {
            // (section 50: `slink=0`, so that the links counted are E6's)
            for lim in [
                "dlink=0,slink=0",
                "dlink=1,slink=0",
                "dlink=2,slink=0",
                "dlink=3,slink=0",
            ] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            let lim = "dlink=3,slink=0";
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new(p, trace).limits_s("dlink=3,lazypoison=1,slink=0"));
            for b in [3, 17, 200] {
                if heavy && b != 17 {
                    continue;
                }
                jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
            }
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                if heavy && gc == "1" {
                    continue;
                }
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            if !heavy {
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                        .limits_s(lim),
                );
            }
            #[cfg(feature = "t15_oracle")]
            for b in [None, Some(3), Some(17)] {
                if heavy {
                    continue;
                }
                let mut j = Job::new(p, trace).limits_s(lim);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.limits.starts_with("dlink=0") || j.limits.starts_with("dlink=2") {
            assert_eq!(
                o.stats.dlink_attached,
                0,
                "{}: direct links with dlink bit 0 off",
                j.tag()
            );
        }
        let plain = j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() && !j.ident;
        if j.prog == "e6_01_dlink" && plain && j.limits == "dlink=3,slink=0" {
            assert!(
                o.stats.dlink_attached >= 2,
                "{}: direct links {}",
                j.tag(),
                o.stats.dlink_attached
            );
            assert!(
                o.stats.dlink_unlinked >= 1,
                "{}: no direct link was undone",
                j.tag()
            );
        }
    }
}

/// Section 50 (`slink`, docs/JIT_TRACE.md section 50): register-passing side links for traces that are not lazy-aware. Bit 0 records the side trace with
/// the exit map's registers as carried loads and re-points the parent's branches at a carry link entry (it stores what is not carried and joins the carry
/// entry); bit 1 re-points them at a plain link entry (the exit map's stores, the refund, behind the side trace's budget load). The `s50_*` programs (frameful
/// and frameless exits, spill slots, every value class, errors / hooks / collections / yields behind links, a side trace flushed under a live parent) and
/// the R1 / S1 / E6 programs whose exits link, in `always` / `on2` x `slink` 0 / 1 / 2, `+verify`, exit storms, budgets, GC stress 1 / 2 in both collector
/// modes, stack-move stress (`+tracemove`), `regcarry=0` / `regcarry=2` and `lazystub=0` (no patch sites: no links); with the oracle feature the
/// instruction-count identity. Asserts links with a bit set and none without. Detector of `slink_store_skip`, `slink_tag_skip`, `slink_refund_off`.
#[test]
fn s50_slink_programs() {
    let progs = [
        "s50_frame_sides",
        "s50_spill_values",
        "s50_observers",
        "s50_coro_flush",
        "r1_nbody_pairs",
        "r1_type_flip",
        "r1_error_locals",
        "r1_many_slots",
        "s1_frame_sides",
        "e6_01_dlink",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            for lim in ["slink=0", "slink=1", "slink=2"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .opts("+exitstorm=3 +verify")
                        .limits_s(lim),
                );
                jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
            }
            for lim in ["slink=1", "slink=2"] {
                jobs.push(Job::new(p, trace).budget(3).limits_s(lim));
                for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                    let mut j = Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", gc)
                        .limits_s(lim);
                    if mode == "inc" {
                        j = j.env("RUSTYNAIL_GC_MODE", "inc");
                    }
                    jobs.push(j);
                }
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                        .opts("+tracemove")
                        .limits_s(lim),
                );
                for extra in ["regcarry=0", "regcarry=2", "lazystub=0", "sidemin=0"] {
                    jobs.push(Job::new(p, trace).limits_s(&format!("{lim},{extra}")));
                }
                #[cfg(feature = "t15_oracle")]
                for b in [None, Some(3), Some(17)] {
                    let mut j = Job::new(p, trace).limits_s(lim);
                    j.budget = b;
                    j.ident = true;
                    jobs.push(j);
                }
            }
        }
    }
    let res = compare(jobs);
    let mut linked = std::collections::BTreeMap::<String, u64>::new();
    for (j, o) in &res {
        let plain = j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() && !j.ident;
        if plain && j.prog.starts_with("s50_") && j.prog != "s50_spill_values" {
            *linked
                .entry(format!("{} {}", j.prog, j.limits))
                .or_default() += o.stats.dlink_attached;
        }
        if j.limits.contains("lazystub=0") {
            assert_eq!(
                o.stats.dlink_attached,
                0,
                "{}: links without patch sites",
                j.tag()
            );
        }
    }
    for (k, n) in &linked {
        if k.ends_with("slink=0") {
            assert_eq!(
                *n, 0,
                "{k}: links with slink=0 (no lazy-aware family in the s50 programs)"
            );
        } else if k.ends_with("slink=1") || k.ends_with("slink=2") {
            assert!(*n > 0, "{k}: no side link was attached");
        }
    }
}

/// Section 51 (`rapol`, docs/JIT_TRACE.md section 51): the policy levers of the trace register allocator change which values live in registers,
/// spill slots and `rbp` (Belady victims in loop bodies, values spilled across helper calls, `V9` allocatable). The programs of
/// `tests/tr_core/s51_progs.rs` (loop pressure with rotations and invariants, values across helper calls, PHI cycles) and the pressure programs of
/// R1 / section 50, under every lever alone and all together, `always` / `on2`, `+verify`, exit storms with `+randra`, budgets, GC stress 1 / 2 in
/// both collector modes, stack moves, `xregs=3`; with the oracle feature the instruction-count identity.
#[test]
fn s51_rapol_programs() {
    let progs = [
        "s51_loop_pressure",
        "s51_call_values",
        "s51_phi_rotate",
        "s50_spill_values",
        "r1_many_slots",
        "r1_nbody_pairs",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            for lim in ["rapol=0", "rapol=1", "rapol=2", "rapol=4", "rapol=7"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
                jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
            }
            let lim = "rapol=7";
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify +randra=5")
                    .limits_s(lim),
            );
            jobs.push(Job::new(p, trace).budget(3).limits_s(lim));
            jobs.push(Job::new(p, trace).limits_s("rapol=7,xregs=3"));
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .opts("+tracemove")
                    .limits_s(lim),
            );
            #[cfg(feature = "t15_oracle")]
            for b in [None, Some(3), Some(17)] {
                let mut j = Job::new(p, trace).limits_s(lim);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog.starts_with("s51_")
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
        {
            assert!(o.stats.installed > 0, "{}: nothing traced", j.tag());
        }
    }
}

/// Section 52 (`sinkmm`, docs/JIT_TRACE.md section 52.2): exits with sunk tables inside metamethod frames take the sunk-frame stub on their attached path
/// (side trace attached: slot stores, the helper, the jump through the cell; no side trace: the handler, or the helper's own frame rebuild when a flush
/// took the side trace away). `s52_mm_frames` (classic-style `__call` constructors and arithmetic metamethods, receivers of two classes, an error and a
/// traceback inside a metamethod behind such an exit, a count hook, a coroutine, a method replaced between rounds) and the SINK-F programs, knob off /
/// on, in `always` / `on2`, `+verify`, exit storms, budgets, GC stress 1 / 2 in both collector modes, the stack-move stress; the stub really is taken.
/// Detector of `sinkmm_unatt_inline`.
#[test]
fn s52_sinkmm_programs() {
    const BASE: &str = "sinkmt=1,sinkside=2,sinkstub=1,resink=0";
    let mut jobs = Vec::new();
    for p in [
        "s52_mm_frames",
        "sinkf_side",
        "j1_sinkf",
        "sink_alias_frames",
    ] {
        for trace in ["always", "on2"] {
            for mm in ["sinkmm=0", "sinkmm=1"] {
                let lim = format!("{BASE},{mm}");
                for opts in ["", "+verify", "+exitstorm=3 +verify"] {
                    jobs.push(Job::new(p, trace).opts(opts).limits_s(&lim));
                }
                jobs.push(Job::new(p, trace).budget(17).limits_s(&lim));
            }
            let lim = format!("{BASE},sinkmm=1");
            jobs.push(Job::new(p, trace).budget(3).limits_s(&lim));
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(&lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .opts("+tracemove")
                    .limits_s(&lim),
            );
            jobs.push(Job::new(p, trace).limits_s(&format!("{lim},sinkroot=2")));
        }
    }
    let res = compare(jobs);
    let (mut on, mut off) = (0, 0);
    for (j, o) in &res {
        if j.prog == "s52_mm_frames"
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.budget.is_none()
        {
            if j.limits.ends_with("sinkmm=1") {
                on += o.stats.stub_frames;
            } else if j.limits.ends_with("sinkmm=0") {
                off += o.stats.stub_frames;
            }
        }
    }
    assert!(
        on > off,
        "s52_mm_frames: the metamethod-frame stub was never taken ({on} vs {off})"
    );
}

/// Section 52 (`resink`, docs/JIT_TRACE.md section 52.3): side traces that start at an exit with sunk tables replay them (allocation and field stores
/// from the exit area's replay words) and sink them again, or revert the replay when a replayed table escapes. `s52_resink_paths` (field values of every
/// kind, aliases, two tables per exit, escapes into an array / a weak table / an upvalue, a late branch flip: side traces of side traces, `pairs` order
/// of a materialised table) and `s52_resink_observers` (an error with the table live read by `debug.getlocal`, a hook installed from inside, a
/// coroutine yield, `__index` / `__gc` on the metatable, collections in the loop, a callee replaced between rounds), the section-52 and SINK-F
/// programs, knob off / on, `always` / `on2`, `+verify`, exit storms, budgets, GC stress 1 / 2 in both collector modes, the stack-move stress, the
/// handler path only (`sinkstub=0`), without `sinkmm`; replays really are kept. Detector of `resink_copy_skip`, `resink_flag_ignored`,
/// `resink_rcell_skip` and `resink_revert_slot_off`.
#[test]
fn s52_resink_programs() {
    const ON: &str = "sinkmt=1,sinkside=2,sinkstub=1,sinkmm=1,resink=1";
    let mut jobs = Vec::new();
    for p in [
        "s52_resink_paths",
        "s52_resink_observers",
        "s52_resink_count",
        "s52_mm_frames",
        "sinkf_side",
        "j1_sinkf",
        "sink_alias_frames",
    ] {
        for trace in ["always", "on2"] {
            for opts in ["", "+verify", "+exitstorm=3 +verify"] {
                jobs.push(Job::new(p, trace).opts(opts).limits_s(ON));
            }
            jobs.push(Job::new(p, trace).limits_s("sinkmt=1,sinkside=2,sinkstub=1,resink=0"));
            jobs.push(Job::new(p, trace).budget(17).limits_s(ON));
            jobs.push(Job::new(p, trace).budget(3).limits_s(ON));
            jobs.push(Job::new(p, trace).limits_s(&format!("{ON},sinkstub=0")));
            jobs.push(Job::new(p, trace).limits_s(&format!("{ON},sinkmm=0")));
            jobs.push(Job::new(p, trace).limits_s(&format!("{ON},lazystub=0")));
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(ON);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .opts("+tracemove")
                    .limits_s(ON),
            );
            jobs.push(Job::new(p, trace).limits_s(&format!("{ON},sinkroot=2")));
            // (two pinned string-hash seeds: `s52_resink_paths` prints a materialised table in `pairs` order, which follows the seed)
            let mut j = Job::new(p, trace).limits_s(ON);
            j.seed = Some(2);
            jobs.push(j);
        }
    }
    for j in jobs.iter_mut().filter(|j| j.seed.is_none()) {
        j.seed = Some(1);
    }
    let res = compare(jobs);
    let mut kept = 0;
    for (j, o) in &res {
        if j.prog.starts_with("s52_resink")
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
            && j.budget.is_none()
            && j.limits == ON
        {
            kept += o.stats.resink_sides;
        }
        if j.limits.ends_with("resink=0") {
            assert_eq!(
                o.stats.resink_sides,
                0,
                "{}: replays with the knob off",
                j.tag()
            );
        }
    }
    assert!(
        kept >= 2,
        "s52_resink_*: no side trace kept its replayed tables sunk ({kept})"
    );
}

/// Section 202BK (docs/JIT_TRACE.md): a frameless side trace that replays its parent's sunk tables and needs more room (stack, spare `CallInfo` nodes)
/// than the parent's entry checks promised checks it at its first `BUDGET`, failing through that snapshot (which materialises the replayed tables from the
/// replay words), not through the entry-failure path (tier 1 on stale slots). `z202_resink_room` and `e6_00_lazy_side_entry` with the fence of `sinkside=3`
/// lifted (`sinkside=4`) and with it, `+verify`, exit storms, budgets, GC stress in both collector modes, the lazy knobs off. Detector of
/// `resink_room_entry_fail` (and of `lz_side_entry_programs`, whose `e6_00` runs the default knobs).
#[test]
fn z202_resink_room_programs() {
    let mut jobs = Vec::new();
    for p in ["z202_resink_room", "e6_00_lazy_side_entry"] {
        for trace in ["always", "on2"] {
            for lim in [
                "sinkside=4,resink=1",
                "sinkside=3,resink=1",
                "sinkside=1,resink=1",
                "sinkside=4,resink=1,lazyloop=0,midfold=0,recunroll=0,idfold=0",
                "sinkside=4,resink=1,lazypoison=1",
                "sinkside=4,resink=1,sinkstub=0",
                "sinkside=4,resink=0",
            ] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                for opts in ["+verify", "+exitstorm=3 +verify"] {
                    jobs.push(Job::new(p, trace).opts(opts).limits_s(lim));
                }
            }
            jobs.push(
                Job::new(p, trace)
                    .budget(17)
                    .limits_s("sinkside=4,resink=1"),
            );
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s("sinkside=4,resink=1");
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
        }
    }
    for j in jobs.iter_mut().filter(|j| j.seed.is_none()) {
        j.seed = Some(1);
    }
    compare(jobs);
}

/// Section 191AZ (`sinkside=3`; 202BK: `sinkside=4`, the fence lifted; docs/JIT_TRACE.md section 191AZ): a side trace that replays its parent's sunk tables sinks them again whatever its end (exit,
/// frame link, `RETF` segments), so the parent's exit enters it without materialising them. `z191_cd12` (`awfy/cd` with 12 frames) and `z191_observers`
/// (the same shape with an `__index` function, an error with the table live, `debug.getlocal`, a coroutine yield, a count hook, `__gc` objects) and the
/// section-52 programs against the interpreter, with `+verify`, exit storms, budgets, GC stress in both collector modes, the handler path only and
/// without `sinkmm`. On `z191_cd12` the knob really keeps more replays than `sinkside=2`, materialises fewer tables, and covers the segmented side
/// traces without `sinkseg`. Detector of `sinkside3_off` and `sinkside3_seg_off`.
#[test]
fn z191_resink_ends_programs() {
    const ON: &str = "sinkmt=1,sinkside=4,sinkstub=1,sinkmm=1,resink=1";
    let mut jobs = Vec::new();
    for p in [
        "z191_cd12",
        "z191_observers",
        "s52_resink_paths",
        "s52_resink_observers",
        "s52_resink_count",
        "s52_mm_frames",
        "sinkf_side",
        "j1_sinkf",
        "sink_alias_frames",
    ] {
        let heavy = p == "z191_cd12";
        for trace in ["always", "on2"] {
            for opts in ["", "+verify", "+exitstorm=3 +verify"] {
                jobs.push(Job::new(p, trace).opts(opts).limits_s(ON));
            }
            jobs.push(Job::new(p, trace).limits_s("sinkmt=1,sinkside=2,sinkstub=1,resink=1"));
            jobs.push(Job::new(p, trace).limits_s(&format!("{ON},sinkseg=1")));
            jobs.push(Job::new(p, trace).limits_s(&format!("{ON},sinkstub=0")));
            jobs.push(Job::new(p, trace).limits_s(&format!("{ON},sinkmm=0")));
            if !heavy {
                jobs.push(Job::new(p, trace).budget(17).limits_s(ON));
                jobs.push(Job::new(p, trace).budget(3).limits_s(ON));
            }
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                if heavy && gc == "1" {
                    continue;
                }
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(ON);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
        }
    }
    for trace in ["always", "on2"] {
        for opts in ["", "+verify"] {
            jobs.push(Job::new("z191_ret_pop", trace).opts(opts).limits_s(ON));
        }
    }
    for j in jobs.iter_mut().filter(|j| j.seed.is_none()) {
        j.seed = Some(1);
    }
    let res = compare(jobs);
    // the popping side trace keeps the table sunk (`sinkside3_seg_off`: it is materialised at every call): the detector on 5.4, where
    // `z191_cd12` forms no segmented side trace
    for (j, o) in res
        .iter()
        .filter(|(j, _)| j.prog == "z191_ret_pop" && j.opts.is_empty())
    {
        assert!(
            o.stats.retf >= 1 && o.stats.resink_sides >= 1 && o.stats.materialised < 100,
            "{}: the popping side trace materialises: {}",
            j.tag(),
            o.stats.line()
        );
    }
    let plain = |lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.prog == "z191_cd12"
                    && j.trace == "always"
                    && j.opts.is_empty()
                    && j.env.is_empty()
                    && j.limits == lim
            })
            .map(|(_, o)| (o.stats.resink_sides, o.stats.materialised))
            .expect("z191_cd12 plain job")
    };
    let (s3, m3) = plain(ON);
    let (s2, m2) = plain("sinkmt=1,sinkside=2,sinkstub=1,resink=1");
    let (sseg, _) = plain(&format!("{ON},sinkseg=1"));
    assert!(
        s3 > s2,
        "z191_cd12: sinkside=3 keeps {s3} replays, sinkside=2 {s2}"
    );
    assert!(
        m3 < m2,
        "z191_cd12: sinkside=3 materialises {m3} tables, sinkside=2 {m2}"
    );
    assert!(
        s3 >= sseg,
        "z191_cd12: sinkside=3 keeps {s3} replays, with sinkseg=1 {sseg} (the segmented side traces)"
    );
}

/// E9 (`t1call`, docs/JIT_TRACE.md section 37): the tier-1 call protocol. Frames the tier-1 `CALL` pushes carry `CIST_T1RET` and their site's resume
/// cell, and their tier-1 return jumps through the cell. `e9_01` mixes them with frames other pushers make on the same nodes (the general helper,
/// metamethods, C functions, coroutines), several sites per callee with every result count, tail calls inside marked frames, hooks installed from
/// inside, tracebacks, errors, stack overflow, a callee replaced while marked frames are suspended, and a recursive loop function that tier 1.5
/// recompiles while outer activations wait at their call (`TR_CORE_T15`: the cells are rewritten, older activations return into the new version).
/// Tier 1 alone (`t1`: the knob applies when named) and with traces (`always`, `on2`), knob off / on, budgets, GC stress in both collector modes,
/// stack-move stress, `+verify`; with the oracle feature the instruction-count identity. Detector of `t1_jret_site_next`, `t1_jret_ignore_mark`,
/// `t1_jret_no_setk`.
#[test]
fn e9_t1call_programs() {
    let mut jobs = Vec::new();
    for p in ["e9_01_t1call", "e6_01_dlink", "deep_recursion"] {
        let heavy = p.contains("deep");
        for trace in ["t1", "always", "on2"] {
            for lim in ["t1call=0", "t1call=1"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).limits_s(lim).env("TR_CORE_T15", "1"));
            }
            let lim = "t1call=1";
            if trace != "t1" {
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            for b in [3, 17, 200] {
                if heavy && b != 17 {
                    continue;
                }
                jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
            }
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                if heavy && gc == "1" {
                    continue;
                }
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            // (stack-move stress moves the stack at every growth: `e9_01`'s stack overflow case is quadratic in tier 1 alone, with the knob
            // off as well; `e6_01` covers tier 1 under it)
            if !heavy && !(trace == "t1" && p == "e9_01_t1call") {
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                        .limits_s(lim),
                );
            }
            #[cfg(feature = "t15_oracle")]
            for b in [None, Some(3), Some(17)] {
                if heavy {
                    continue;
                }
                let mut j = Job::new(p, trace).limits_s(lim);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let _ = compare(jobs);
}

/// T4 (`t4`, docs/JIT_TRACE.md section 46): the guards of a native return at the end of the trace (bit 0: a failure exits in front of the `RETURN`
/// with the body done) and side traces at the start snapshot of such traces (bit 1). `t4_01` (cd's red-black insert called by a method, entered
/// through `pcall` and coroutine bodies, a coroutine whose body is the recursion, callers with other wanted counts, values of the body live at the
/// exit, return / count hooks installed between rounds and from inside, errors and tracebacks, deep recursion with collections, finalizers) and the
/// recursion programs of E1 / E4 / E5 / E6 x `t4` 0 / 1 / 3, `+verify`; for `t4=3`: exit storm, budgets 3 / 17 / 200, GC stress 1 / 2 in both
/// collector modes, stack-move stress, `lazypoison=1`, every E-knob off; with the oracle feature the instruction-count identity (TR5: the late exit
/// refunds the `RETURN` only). Asserts late native returns with bit 0 and none without it, start-snapshot side traces in `t4_01` with bit 1. The
/// detector of `t4_late_start_snap` (the late guards fail through the start snapshot: tier 1 runs the body a second time).
#[test]
fn t4_late_ret_programs() {
    let progs = [
        "t4_01_late_ret",
        "e1_01_unroll_shapes",
        "e4_01_lazy_loop_shapes",
        "e5_01_method_identity",
        "e6_01_dlink",
        "deep_recursion",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        let heavy = p.contains("deep");
        for trace in ["always", "on2"] {
            for lim in ["t4=0", "t4=1", "t4=3"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            let lim = "t4=3";
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new(p, trace).limits_s("t4=3,lazypoison=1"));
            jobs.push(
                Job::new(p, trace)
                    .limits_s("t4=3,recunroll=0,idfold=0,lazyloop=0,midfold=0,dlink=0"),
            );
            for b in [3, 17, 200] {
                if heavy && b != 17 {
                    continue;
                }
                jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
            }
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                if heavy && gc == "1" {
                    continue;
                }
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            if !heavy {
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                        .limits_s(lim),
                );
            }
            #[cfg(feature = "t15_oracle")]
            for b in [None, Some(3), Some(17)] {
                if heavy {
                    continue;
                }
                let mut j = Job::new(p, trace).limits_s(lim);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.limits == "t4=0" {
            assert_eq!(o.stats.ret_late, 0, "{}: late returns with t4=0", j.tag());
            assert_eq!(
                o.stats.ret_start_sides,
                0,
                "{}: start-snapshot side traces with t4=0",
                j.tag()
            );
        }
        if j.limits == "t4=1" {
            assert_eq!(
                o.stats.ret_start_sides,
                0,
                "{}: start-snapshot side traces without bit 1",
                j.tag()
            );
        }
        let plain = j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() && !j.ident;
        if j.prog == "t4_01_late_ret" && plain && (j.limits == "t4=1" || j.limits == "t4=3") {
            assert!(
                o.stats.ret_late >= 4,
                "{}: late returns {}",
                j.tag(),
                o.stats.ret_late
            );
        }
        if j.prog == "t4_01_late_ret" && plain && j.limits == "t4=3" && j.trace == "always" {
            assert!(
                o.stats.ret_start_sides >= 1,
                "{}: start-snapshot side traces {}",
                j.tag(),
                o.stats.ret_start_sides
            );
        }
    }
}

/// T9 (`innerlink`, docs/JIT_TRACE.md section 47): nested-loop trace linking. Bit 0: a root recording links into the root trace of a callee's counted
/// loop (data-dependent bounds) behind its recorded `FORPREP`; bit 1: the side traces of that loop's exits pop into the caller (`RETF`, on 5.4 too)
/// where the caller's loop around the call has a root trace, at any length, and the exits blacklisted before the link existed try again; bit 2:
/// also for loops of deeper frames; bit 3: in side recordings (after their `RETF`, or into a head a root trace links into). `t9_01` (the deltablue shape, a function outer, steps
/// other than 1 and zero-trip loops, errors inside the linked loop and in the caller after the pop, a coroutine yielding from the inner loop, count
/// hooks installed between rounds and from inside, stack growth inside the inner loop, collections, a recursive builder, metamethod and vararg
/// loops, a traceback from inside, exits blacklisted before the link, a function-entry outer, the shortest continuation), `t1_01` and `k3_01`
/// (loop-return shapes of earlier handles) x `innerlink` 0 / 1 / 3 / 11 / 15, `+verify`; for 15: exit storm, budgets 3 / 17 / 200, GC stress 1 / 2
/// in both collector modes, stack-move stress; with the oracle feature the instruction-count identity. Asserts links with bit 0 and none without,
/// return-half traces and woken exits with bit 1 and none without. The detector of `innerlink_prep_never`, `innerret_never`, `innerret_no_wake`.
#[test]
fn t9_innerlink_programs() {
    let mut jobs = Vec::new();
    for p in ["t9_01_innerlink", "t1_01_retfsel", "k3_01_frame_loop_exits"] {
        for trace in ["always", "on2"] {
            for lim in [
                "innerlink=0",
                "innerlink=1",
                "innerlink=3",
                "innerlink=11",
                "innerlink=15",
            ] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            let lim = "innerlink=15";
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            for b in [3, 17, 200] {
                jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
            }
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .limits_s(lim),
            );
            #[cfg(feature = "t15_oracle")]
            for b in [None, Some(3), Some(17)] {
                let mut j = Job::new(p, trace).limits_s(lim);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    let (mut woken, mut rets) = (0, 0);
    for (j, o) in &res {
        if j.limits == "innerlink=0" {
            assert_eq!(
                o.stats.inner_links,
                0,
                "{}: links with innerlink=0",
                j.tag()
            );
        }
        if j.limits == "innerlink=0" || j.limits == "innerlink=1" {
            assert_eq!(
                o.stats.inner_rets,
                0,
                "{}: return-half traces without bit 1",
                j.tag()
            );
            assert_eq!(
                o.stats.inner_woken,
                0,
                "{}: woken exits without bit 1",
                j.tag()
            );
        }
        let plain = j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() && !j.ident;
        if j.prog == "t9_01_innerlink" && plain && j.limits != "innerlink=0" {
            assert!(
                o.stats.inner_links >= 4,
                "{}: links {}",
                j.tag(),
                o.stats.inner_links
            );
        }
        if j.prog == "t9_01_innerlink"
            && plain
            && j.limits != "innerlink=0"
            && j.limits != "innerlink=1"
        {
            assert!(
                o.stats.inner_rets >= 1,
                "{}: return-half traces {}",
                j.tag(),
                o.stats.inner_rets
            );
            rets += o.stats.inner_rets;
            woken += o.stats.inner_woken;
        }
    }
    assert!(
        woken >= 4,
        "t9_01_innerlink: woken exits {woken} over the plain jobs with bit 1"
    );
    assert!(
        rets >= 8,
        "t9_01_innerlink: return-half traces {rets} over the plain jobs with bit 1"
    );
}

/// docs/JIT_TRACE.md section 36.1 (the lazy-chain defect of 35.8): a side trace of a lazy-aware family entered by an exit of its parent inside the
/// parent's region checks the room of the frames it inlines beyond its parent's promise; a failing check must complete the lazy frames before tier 1
/// runs (it landed in tier 1 with them incomplete: the interpreter returned into frames whose `callstatus` / `kcache` were 0, the `kcache`
/// assertion of `run_mode` in these debug builds). Collections make the spare-node check fail: GC stress 1 / 2 in both collector modes, `always` and
/// `on2`, the shipped knobs, every E-knob off (the defect predates E1-E5) and `lazypoison=1` (lazy pushes clear `kcache` / `callstatus`, so an
/// uncompleted frame is visible in a reused `CallInfo` node too), plus `e5_01` (where the defect was found), `+verify`, budget 17. The detector of
/// mutant `lazy_sidefail_no_leave` (the leave skipped).
#[test]
fn lz_side_entry_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        // the observation the `kcache` assertion no longer makes: the frames are completed by a later leave before the interpreter gets there
        jobs.push(Job::new("lz_side_results", trace).limits_s("lazypoison=1"));
    }
    for p in ["e6_00_lazy_side_entry", "e5_01_method_identity"] {
        for trace in ["always", "on2"] {
            for lim in [
                "",
                "lazyloop=0,midfold=0,recunroll=0,idfold=0",
                "lazypoison=1",
                "lazypoison=1,midfold=2",
            ] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                    let mut j = Job::new(p, trace)
                        .env("RUSTYNAIL_GC_STRESS", gc)
                        .limits_s(lim);
                    if mode == "inc" {
                        j = j.env("RUSTYNAIL_GC_MODE", "inc");
                    }
                    jobs.push(j);
                }
            }
            jobs.push(Job::new(p, trace).opts("+verify").limits_s("lazypoison=1"));
            jobs.push(Job::new(p, trace).budget(17).limits_s("lazypoison=1"));
        }
    }
    compare(jobs);
}

/// E5 (`midfold`, docs/JIT_TRACE.md section 35.4): method recursion. `e5_01` (permute / towers shapes, inheritance, instances that override the
/// method, a subclass through the same sites, the class method rebound by a leaf, `setmetatable` / `__index` replaced, another receiver passed to
/// the running closure, another closure of the prototype called on the receiver, register 0 reassigned, an `__index` function) and `e5_02`
/// (overflow depth and message, errors and method tracebacks, pcall at every level, yields, hooks installed from inside, getinfo, setlocal of
/// a suspended receiver), plus `e1_04` (towers) and `e4_01` x `midfold` 0 / 1 (loop families) / 2 (every method family), `+verify`; for
/// `midfold=2`: exit storm, budgets 3 / 17 / 200, GC stress 1 / 2 in both collector modes, stack-move stress. Asserts folded traces and the
/// family rule firing in `e5_01` with `midfold=2`, none with it off.
#[test]
fn e5_midfold_programs() {
    let progs = [
        "e5_01_method_identity",
        "e5_02_method_errors",
        "e1_04_unroll_method_only",
        "e4_01_lazy_loop_shapes",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        let heavy = p.contains("errors");
        for trace in ["always", "on2"] {
            for lim in ["midfold=0", "midfold=1", "midfold=2"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            // (section 113C: with forwarding while recording the driver loops of `e5_01` fit a deep recording, and the stores of cases 5 and
            // 6 are recorded in traces of the main chunk, which is no family: `deepins=160` is the formation in which the family's own side
            // traces meet them)
            if p == "e5_01_method_identity" {
                jobs.push(Job::new(p, trace).limits_s("midfold=2,deepins=160"));
                jobs.push(
                    Job::new(p, trace)
                        .opts("+verify")
                        .limits_s("midfold=2,deepins=160"),
                );
            }
            let lim = "midfold=2";
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            for b in [3, 17, 200] {
                if heavy && b != 17 {
                    continue;
                }
                jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
            }
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                // (`e5_01` under full collections in `always` mode met the lazy-chain defect of docs/JIT_TRACE.md section 35.8, fixed in 36.1:
                // the job runs again)
                if heavy && gc == "1" {
                    continue;
                }
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            // (the overflow cases of `e5_02` take minutes under stack-move stress)
            if !heavy {
                jobs.push(
                    Job::new(p, trace)
                        .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                        .limits_s(lim),
                );
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.limits == "midfold=0" {
            assert_eq!(
                o.stats.midfold_traces,
                0,
                "{}: folded with midfold=0",
                j.tag()
            );
        }
        let plain = j.opts.is_empty() && j.env.is_empty() && j.budget.is_none();
        if j.prog == "e5_01_method_identity" && plain && j.limits == "midfold=2" {
            assert!(
                o.stats.midfold_traces >= 4,
                "{}: folded traces {}",
                j.tag(),
                o.stats.midfold_traces
            );
        }
        if j.prog == "e5_01_method_identity" && plain && j.limits == "midfold=2,deepins=160" {
            assert!(
                o.stats.midfold_refused >= 1,
                "{}: the family rule never fired",
                j.tag()
            );
        }
    }
}

/// docs/JIT_TRACE.md section 38 (`deepprobe`): a deep site (a loop whose recording stopped at the recursion limit, J2-2) drops its first closed root
/// recordings as probes and compiles one of its longest. `e10_01` (the `bench/jit-trace/rec_loop` shape: fib / ack of varying depth from one loop;
/// depths with an even period; a rare deep iteration; a recursion deeper than any limit; a callee switched while the site probes; errors from depth;
/// tables and floats through the recursion), `e10_02` (three sites with known counts: tries dropped until a deep iteration comes round, a uniform
/// site, a site whose recording aborts after it became deep) and `j2_deep` x `always` / `on2` x `deepprobe` 0 / 3 / 12, `+verify`; for the shipped
/// value: exit storm, budgets 3 / 17 / 200, GC stress 1 / 2 in both collector modes, stack-move stress. Pins the number of dropped recordings of
/// `e10_02` in `always` mode (12 probes and 2 tries at the first site, 3 probes at the uniform one, none at the aborting one) and asserts none
/// without the knob. Detector of `deepprobe_never`, `deepprobe_any_try`, `deepprobe_uniform_keep` (`deepprobe_abort_keeps` is caught by
/// `tr_policy::dp_policy`; the third site of `e10_02` does not separate it in the jobs' configuration).
#[test]
fn dp_deep_probe_programs() {
    let mut jobs = Vec::new();
    for p in ["e10_01_deep_probe", "e10_02_deep_probe_tries", "j2_deep"] {
        for trace in ["always", "on2"] {
            for lim in ["deepprobe=0", "deepprobe=3", "deepprobe=12"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            let lim = "deepprobe=12";
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            for b in [3, 17, 200] {
                jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
            }
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .limits_s(lim),
            );
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.limits == "deepprobe=0" {
            assert_eq!(
                o.stats.deep_probes,
                0,
                "{}: dropped recordings with deepprobe=0",
                j.tag()
            );
        }
        let plain = j.opts.is_empty() && j.env.is_empty() && j.budget.is_none();
        if j.prog == "e10_02_deep_probe_tries"
            && plain
            && j.trace == "always"
            && j.limits == "deepprobe=12"
        {
            assert_eq!(
                (o.stats.deep_sites, o.stats.deep_probes),
                (3, 17),
                "{}: deep sites / dropped recordings ({})",
                j.tag(),
                o.stats.line()
            );
        }
        if j.prog == "e10_01_deep_probe" && plain && j.limits == "deepprobe=12" {
            assert!(
                o.stats.deep_probes >= 12,
                "{}: the rec_loop site did not probe ({})",
                j.tag(),
                o.stats.line()
            );
        }
    }
}

/// docs/JIT_TRACE.md section 39.1 (T1, `retfsel`): side traces of a function-entry family pop the root frame where the caller's loop around the call
/// has a root trace and the popped prototype is not part of a recursion below. `t1_01_retfsel` (the lexer shape: a scanner returning tokens to a
/// hot caller loop, the caller loop inside a repeatedly called function, an error raised in the caller after the pop under `pcall`, a coroutine
/// driver that yields, collections in the continuation) and `t1_02_retfsel_recursion` (a backtracking search and a mutual recursion whose sides
/// would pop into their own recursion) x `always` / `on2` x `retfsel` 0 / 1, `+verify`; for the shipped value: exit storm, budgets 3 / 17 / 200, GC
/// stress 1 / 2 in both collector modes, stack-move stress, the emulator; every job against the interpreter. On 5.5 `t1_01` installs RETF traces
/// with the selector in `always` mode and none without it, `t1_02` none in either (RETF is inert on 5.4: none anywhere). Detector of `retfsel_never` (`t1_01`) and
/// `retfsel_recursion_ok` (`t1_02`); `retfsel_untraced_ok` and `retfsel_outer_loop` are caught by `tr_policy::t1_retfsel_policy`.
#[test]
fn t1_retfsel_programs() {
    let mut jobs = Vec::new();
    for p in ["t1_01_retfsel", "t1_02_retfsel_recursion"] {
        for trace in ["always", "on2"] {
            for lim in ["retfsel=0", "retfsel=1"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
            }
            let lim = "retfsel=1";
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
            for b in [3, 17, 200] {
                jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
            }
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .limits_s(lim),
            );
        }
    }
    let res = compare(jobs);
    // installed RETF traces of the plain / `+verify` jobs by (program, mode, opts) and knob value (the `retf` bit 0 traces of loop families
    // exist with and without the selector: the selector's share is the difference)
    let mut n: std::collections::HashMap<(String, String, String), [u64; 2]> = Default::default();
    for (j, o) in &res {
        if cfg!(rustynail_lua54) {
            assert_eq!(
                o.stats.retf,
                0,
                "{}: RETF is inert on 5.4 ({})",
                j.tag(),
                o.stats.line()
            );
        }
        if j.env.is_empty() && j.budget.is_none() && (j.opts.is_empty() || j.opts == "+verify") {
            let k = usize::from(j.limits == "retfsel=1");
            n.entry((j.prog.to_string(), j.trace.to_string(), j.opts.to_string()))
                .or_default()[k] = o.stats.retf;
        }
    }
    if !cfg!(rustynail_lua54) {
        for ((p, trace, opts), [off, on]) in &n {
            if p == "t1_02_retfsel_recursion" {
                assert_eq!(
                    on, off,
                    "{p} [{trace} {opts}]: the selector popped inside a recursion"
                );
            } else if trace == "always" {
                assert!(
                    on > off,
                    "{p} [{trace} {opts}]: no RETF trace from the selector ({on} vs {off})"
                );
            }
        }
    }
}

/// docs/JIT_TRACE.md section 44.1 (T6, `t6` bit 0): the fused constructor of tier 1. `t6_01_ctor` (record, nil-valued, metatable and many generated key
/// sets; the iteration order of every table is part of the output) in tier 1 with traces on but nothing hot (`t1x`), and in `always` / `on2`, with
/// `ctor` 0 / 1, `+verify`; for the shipped value also the emulator, budgets 3 / 17 / 200 (the instruction count is the interpreter's), GC stress 1 / 2
/// in both collector modes and stack-move stress; every job against the interpreter. Detector of `ctor_black_skip`, `ctor_nil_value`, `ctor_flags_skip`,
/// `ctor_mainpos_off`, `ctor_collide`, `ctor_any_reg`, `ctor_dup_key`.
#[test]
fn t6_ctor_programs() {
    let p = "t6_01_ctor";
    let mut jobs = Vec::new();
    for trace in ["t1x", "always", "on2"] {
        for lim in ["t6=0", "t6=1"] {
            jobs.push(Job::new(p, trace).limits_s(lim));
            jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
        }
        let lim = "t6=1";
        jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
        for b in [3, 17, 200] {
            jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
        }
        for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
            let mut j = Job::new(p, trace)
                .env("RUSTYNAIL_GC_STRESS", gc)
                .limits_s(lim);
            if mode == "inc" {
                j = j.env("RUSTYNAIL_GC_MODE", "inc");
            }
            jobs.push(j);
        }
        jobs.push(
            Job::new(p, trace)
                .env("RUSTYNAIL_GC_STRESS", "2")
                .env("RUSTYNAIL_GC_VERIFY", "1")
                .limits_s(lim),
        );
        jobs.push(
            Job::new(p, trace)
                .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                .limits_s(lim),
        );
    }
    // (the program prints keys in `pairs` order, which follows the string-hash seed: pinned per job; a second seed changes which keys collide)
    let mut all: Vec<Job> = jobs.into_iter().map(|j| j.seed(0)).collect();
    for trace in ["t1x", "always"] {
        for seed in [5, 11, 23] {
            all.push(Job::new("t6_01_ctor", trace).limits_s("t6=1").seed(seed));
        }
    }
    compare(all);
}

/// docs/JIT_TRACE.md section 44.1 (T6, `t6` bit 1): `math.min` / `math.max` of one integer and one float inline in tier 1 (`t6_02_minmax`: every pair of
/// 36 values with NaN, signed zeros, infinities and integers around 2^53 / 2^63, the benchmark shapes, mixed call sites, errors) in tier 1 with traces on but
/// nothing hot (`t1x`) and in `always` / `on2`, with `t6` 0 / 1 / 3, `+verify`, the emulator, budgets 3 / 17 / 200, GC stress 1 / 2; every job against the
/// interpreter. Detector of `t6_mm_big_skip`, `t6_mm_conv_skip`.
#[test]
fn t6_minmax_programs() {
    let p = "t6_02_minmax";
    let mut jobs = Vec::new();
    for trace in ["t1x", "always", "on2"] {
        for lim in ["t6=0", "t6=1", "t6=3"] {
            jobs.push(Job::new(p, trace).limits_s(lim));
            jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
        }
        let lim = "t6=3";
        jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
        for b in [3, 17, 200] {
            jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
        }
        for gc in ["1", "2"] {
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim),
            );
        }
    }
    compare(jobs);
}

/// docs/JIT_TRACE.md section 54 (R2, `t1g`): the tier-1 generic-`for` paths (`r2_01_genfor`: pairs / next / ipairs over hash, array and mixed tables, modifications
/// during the traversal, an invalid key to `next`, other light C function / C closure / Lua / `__pairs` iterators, closures capturing loop variables, to-be-closed
/// variables in blocks and loops, a long traversal with a collection in the middle) in tier 1 with traces on but nothing hot (`t1x`), with traces off (`off`) and in
/// `always` / `on2`, with `t1g` 0 / 1 / 2 / 3, `+verify`, the emulator, budgets 3 / 17 / 200, GC stress 1 / 2 in both collector modes and stack-move stress; every
/// job against the interpreter, three more string-hash seeds. Detector of `t1g_close_tbc_skip`, `t1g_close_level_skip`, `t1g_next_fn_skip`.
#[test]
fn r2_genfor_programs() {
    let p = "r2_01_genfor";
    let mut jobs = Vec::new();
    for trace in ["t1x", "off", "always", "on2"] {
        for lim in ["t1g=0", "t1g=1", "t1g=2", "t1g=3"] {
            jobs.push(Job::new(p, trace).limits_s(lim));
        }
        let lim = "t1g=3";
        jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
        jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
        for b in [3, 17, 200] {
            jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
        }
        for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
            let mut j = Job::new(p, trace)
                .env("RUSTYNAIL_GC_STRESS", gc)
                .limits_s(lim);
            if mode == "inc" {
                j = j.env("RUSTYNAIL_GC_MODE", "inc");
            }
            jobs.push(j);
        }
        jobs.push(
            Job::new(p, trace)
                .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                .limits_s(lim),
        );
    }
    let mut all: Vec<Job> = jobs.into_iter().map(|j| j.seed(0)).collect();
    for trace in ["t1x", "always"] {
        for seed in [5, 11, 23] {
            all.push(Job::new(p, trace).limits_s("t1g=3").seed(seed));
        }
    }
    compare(all);
}

/// docs/JIT_TRACE.md section 44.2 (T8, `libcall` bit 10): `string.find` with a real pattern, no captures, recorded as the `FINDP` library op (`t8_01_findp`: a
/// lexer loop, one result wanted, init values, empty matches, capture patterns that stay calls, a pattern that changes from capture-free to a capture, malformed
/// patterns under `pcall`, long strings, tail calls) in `always` / `on2`, with `libcall` 1023 (off) / 2047, `+verify`, the emulator, exit storm, budgets, GC
/// stress 1 / 2 in both collector modes; every job against the interpreter. With the bit on `always` installs more traces than with it off. Detector of
/// `findp_init_skip`, `findp_caps_skip`, `findp_end_off`, `findp_outcome_skip`.
#[test]
fn t8_findp_programs() {
    let p = "t8_01_findp";
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in ["libcall=1023", "libcall=2047"] {
            jobs.push(Job::new(p, trace).limits_s(lim));
            jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
        }
        let lim = "libcall=2047";
        jobs.push(
            Job::new(p, trace)
                .opts("+exitstorm=3 +verify")
                .limits_s(lim),
        );
        jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
        for b in [3, 17, 200] {
            jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
        }
        for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
            let mut j = Job::new(p, trace)
                .env("RUSTYNAIL_GC_STRESS", gc)
                .limits_s(lim);
            if mode == "inc" {
                j = j.env("RUSTYNAIL_GC_MODE", "inc");
            }
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    let mut n: std::collections::HashMap<(String, String), [u64; 2]> = Default::default();
    for (j, o) in &res {
        if j.env.is_empty() && j.budget.is_none() && j.opts.is_empty() {
            let k = usize::from(j.limits == "libcall=2047");
            n.entry((j.prog.to_string(), j.trace.to_string()))
                .or_default()[k] = o.stats.installed;
        }
    }
    for ((p, trace), [off, on]) in &n {
        if trace == "always" {
            assert!(
                on > off,
                "{p} [{trace}]: the pattern find installs no more traces than the stitched call ({on} vs {off})"
            );
        }
    }
}

/// docs/JIT_TRACE.md section 44.2 (T8, `libcall` bit 11): `string.match` with no capture or one string capture recorded as `FINDM` + `SUB` (`t8_02_findm`: a lexer
/// loop, captures in the middle / empty / at the end, several and position captures that stay calls, init values, a pattern that changes its capture count,
/// malformed patterns under `pcall`, results used as keys, tail calls, long results) in `always` / `on2`, with `libcall` 2047 (off) / 4095, `+verify`, the emulator,
/// exit storm, budgets, GC stress 1 / 2 in both collector modes; every job against the interpreter. With the bit on `always` installs more traces than with it
/// off. Detector of `findm_span_off`, `findm_caps_skip`, `findm_outcome_skip`.
#[test]
fn t8_findm_programs() {
    let p = "t8_02_findm";
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in ["libcall=2047", "libcall=4095"] {
            jobs.push(Job::new(p, trace).limits_s(lim));
            jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
        }
        let lim = "libcall=4095";
        jobs.push(
            Job::new(p, trace)
                .opts("+exitstorm=3 +verify")
                .limits_s(lim),
        );
        jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
        for b in [3, 17, 200] {
            jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
        }
        for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
            let mut j = Job::new(p, trace)
                .env("RUSTYNAIL_GC_STRESS", gc)
                .limits_s(lim);
            if mode == "inc" {
                j = j.env("RUSTYNAIL_GC_MODE", "inc");
            }
            jobs.push(j);
        }
    }
    let res = compare(jobs);
    let mut n: std::collections::HashMap<(String, String), [u64; 2]> = Default::default();
    for (j, o) in &res {
        if j.env.is_empty() && j.budget.is_none() && j.opts.is_empty() {
            let k = usize::from(j.limits == "libcall=4095");
            n.entry((j.prog.to_string(), j.trace.to_string()))
                .or_default()[k] = o.stats.installed;
        }
    }
    for ((p, trace), [off, on]) in &n {
        if trace == "always" {
            assert!(
                on > off,
                "{p} [{trace}]: the pattern match installs no more traces than the stitched call ({on} vs {off})"
            );
        }
    }
}

/// docs/JIT_TRACE.md section 43.1 (TR24c, `restarts`): a root recording whose iteration ends with a slot of another type than its first read
/// checked restarts in place from the new types. `tr24c_01_restarts` (an integer accumulator that becomes a float, a slot nil in the first iteration,
/// a type that flips every iteration, a string / number slot with an error raised in a later iteration under `pcall`, an allocation with collections)
/// x `always` / `on2` x `restarts` 0 / 1 / 2, `+verify`; for `restarts=1`: exit storm, emulator, budgets 3 / 17 / 200, GC stress 1 / 2 in both
/// collector modes, stack-move stress; every job against the interpreter. In `always` mode `restarts=0` restarts nothing and `restarts=1` / `2` do
/// (the count is bounded by the knob per recording). Detector of `restarts_never` and `restarts_unbounded`; `restarts_reset_partial` is caught by
/// the recorder tests (`tr_record`).
#[test]
fn tr24c_restarts_programs() {
    let p = "tr24c_01_restarts";
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in ["restarts=0", "restarts=1", "restarts=2"] {
            jobs.push(Job::new(p, trace).limits_s(lim));
            jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
        }
        let lim = "restarts=1";
        jobs.push(
            Job::new(p, trace)
                .opts("+exitstorm=3 +verify")
                .limits_s(lim),
        );
        jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
        for b in [3, 17, 200] {
            jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
        }
        for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
            let mut j = Job::new(p, trace)
                .env("RUSTYNAIL_GC_STRESS", gc)
                .limits_s(lim);
            if mode == "inc" {
                j = j.env("RUSTYNAIL_GC_MODE", "inc");
            }
            jobs.push(j);
        }
        jobs.push(
            Job::new(p, trace)
                .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                .limits_s(lim),
        );
    }
    let res = compare(jobs);
    let mut n: std::collections::HashMap<(String, String), [u64; 3]> = Default::default();
    for (j, o) in &res {
        if j.env.is_empty() && j.budget.is_none() && j.opts.is_empty() {
            let k = match j.limits.as_str() {
                "restarts=0" => 0,
                "restarts=1" => 1,
                _ => 2,
            };
            n.entry((j.prog.to_string(), j.trace.to_string()))
                .or_default()[k] = o.stats.restarts;
        }
    }
    for ((p, trace), [r0, r1, r2]) in &n {
        assert_eq!(*r0, 0, "{p} [{trace}]: restarts=0 restarted");
        if trace == "always" {
            assert!(*r1 > 0, "{p} [{trace}]: restarts=1 never restarted");
            assert!(
                *r2 >= *r1,
                "{p} [{trace}]: restarts=2 restarted less ({r2} < {r1})"
            );
        }
    }
}

/// docs/JIT_TRACE.md section 49 (C1): the compile-speed levers (since section 137K the only paths: the old paths, `cspeed=0` and the in-process
/// `ccheck` comparison are deleted; `scripts/ext-oracle.sh` compares recordings and compiles with the previous binary). Every program of the
/// corpus, `always` and `on2`, gives the interpreter's results; GC stress 1 / 2 and `+verify` on the programs that must trace, and those install
/// traces. Detector of the mutants of the levers' paths that change what a program computes or make its compiles fail.
#[test]
fn c1_cspeed_identical_code() {
    let mut jobs = Vec::new();
    for p in selected(false) {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p.name, trace));
        }
    }
    for p in MUST_TRACE {
        jobs.push(Job::new(p, "always").opts("+verify"));
        for gc in ["1", "2"] {
            jobs.push(Job::new(p, "always").env("RUSTYNAIL_GC_STRESS", gc));
        }
    }
    let res = compare(jobs);
    // (every program that must trace installs a trace in `always` mode: a compile that the encoder refuses falls back silently, mutant
    // `enc2_label_shift`)
    for p in MUST_TRACE {
        assert!(
            res.iter()
                .any(|(j, o)| j.prog == *p && o.stats.installed > 0),
            "{p}: no trace installed"
        );
    }
}

/// docs/JIT_TRACE.md section 111B-P (`lazyexit`): exit descriptions built at their first use (the exit handler, a deferred stub, a link entry)
/// from the data kept with the trace, against descriptions built with the trace (`lazyexit=0`) and with eager stubs (`lazystub=0`: every inline
/// stub reads its description at compile time), in every mode. Mutants `lzexit_stale_loc`, `lzexit_gprs_none`. (Section 137K: the `ccheck`
/// comparison of the heads and descriptions over the corpus is deleted.)
#[test]
fn s111_lazyexit_programs() {
    assert_eq!(TrLimits::parse("lazyexit=1").0.lazyexit, 1);
    assert_eq!(TrLimits::parse("lazyexit=0").0.lazyexit, 0);
    assert_eq!(TrLimits::parse("lazyexit=9").0.lazyexit, 1);
    assert_eq!(
        TrLimits::default().lazyexit,
        rn_jit::tr::cache::LAZYEXIT_PROCESS
    );
    let progs = [
        "s87_fuse_arith",
        "s76_side_fail",
        "rec_fib",
        "h1_towers_piles",
        "b5_sink",
        "j1_sort_objects",
        "s1_frame_sides",
        "e6_01_dlink",
        "nest_frame",
    ];
    let res = compare(b1_jobs(
        &progs,
        &["lazyexit=1", "lazyexit=1,lazystub=0", "lazyexit=0"],
    ));
    assert!(!res.is_empty());
}

/// docs/JIT_TRACE.md section 111B-P (`denc`): the compact generic exit stubs as one micro-op written from a byte template, against the two /
/// three micro-ops of the general emitters (`denc=0`), in every mode. Mutant `denc_defer_tag_lost`. (Section 137K: the `ccheck` comparison of
/// the bytes over the corpus is deleted.)
#[test]
fn s111_denc_programs() {
    assert_eq!(TrLimits::parse("denc=1").0.denc, 1);
    assert_eq!(TrLimits::parse("denc=0").0.denc, 0);
    assert_eq!(TrLimits::parse("denc=5").0.denc, 1);
    assert_eq!(TrLimits::default().denc, rn_jit::tr::cache::DENC_PROCESS);
    let progs = ["s76_side_fail", "h1_towers_piles", "s1_frame_sides"];
    let res = compare(b1_jobs(&progs, &["denc=1", "denc=0"]));
    assert!(!res.is_empty());
}

/// docs/JIT_TRACE.md section 112: the levers `LOOP2`, `BE2`, `ENC2`, `SINK2`, `FWD2` and section 113C's `LOOP3` (since section 137K the only
/// paths): the programs give the reference results in every mode and over the corpus. Mutants of the levers' paths that change what a program
/// computes (`loop2_*`, `be2_fcfuse_never`, `enc2_label_shift`, `sink2_last_user_miss`, `loop3_snap_unset`, ...).
#[test]
fn s112_levers_programs() {
    let progs = [
        "h1_towers_piles",
        "s76_side_fail",
        "s87_fuse_fields",
        "b5_sink",
        "j1_sort_objects",
        "s1_frame_sides",
        "rec_tree",
    ];
    let mut jobs = b1_jobs(&progs, &[""]);
    for p in selected(false) {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p.name, trace));
        }
    }
    assert!(!compare(jobs).is_empty());
    // the key filter of the forwarding log (`FWD2`) passes over accesses of *other* constant keys only: a field stored and read back, and one
    // read twice, are still forwarded while recording (`fwd2_same_key_skip` loses both: same output, so the recorder's counts are read)
    let res = compare(vec![
        Job::new("s112_fwd_field", "always").env("TR_CORE_VERBOSE", "2")
    ]);
    let line = res[0]
        .1
        .stderr
        .lines()
        .find(|l| l.starts_with("[trace] record-time forwarding:"))
        .expect("forwarding census");
    assert!(
        !line.contains(" 0 loads from stores") && !line.contains(" 0 loads merged"),
        "{line}"
    );
}

/// docs/JIT_TRACE.md section 136G: the recorder's constant memos (field keys, small integers) and the small-keys cover's walk of the `HREFK`
/// chain, each checked in debug builds against the lookup it replaces (`konst`, the scan of the whole recording): programs with many field
/// keys, integer constants and covered misses, in every mode; the forwarding's fast lookup of an `HREFK` load, checked against the general
/// lookup. Mutants `fkey_memo_bits_ignored`, `kint_memo_value_ignored`, `skcover_walk_first_only`, `rfwd_hrefk_fast_dyn` (the debug checks
/// fail in the child).
#[test]
fn s136g_rec_memos() {
    let progs = [
        "s136g_fields",
        "s93_smallkeys",
        "s114_recmemo",
        "s113_rfwd",
        "s87_fuse_fields",
        "j1_sort_objects",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace));
        }
    }
    assert!(!compare(jobs).is_empty());
}

/// docs/JIT_TRACE.md section 135C.2 (`stubn`): a deferred exit stub assembled at the n-th exit of its snapshot, the earlier exits restored by the
/// handler: the programs give the reference results, and with `stubn=16` fewer stubs are assembled than with `stubn=1` over the corpus.
/// Mutant `stubn_wait_ignored`.
#[test]
fn s135c_stubn_programs() {
    let mut jobs = Vec::new();
    for p in MUST_TRACE
        .iter()
        .copied()
        .chain(["h1_towers_piles", "s1_frame_sides"])
    {
        for n in ["stubn=1", "stubn=16"] {
            jobs.push(Job::new(p, "always").limits_s(n));
        }
    }
    let (mut one, mut many) = (0, 0);
    for (j, o) in &compare(jobs) {
        if j.limits == "stubn=1" {
            one += o.stats.dstubs;
        } else {
            many += o.stats.dstubs;
        }
    }
    assert!(one > 0, "no deferred stub was assembled");
    assert!(many < one, "stubn=16 assembled {many} stubs, stubn=1 {one}");
}

/// docs/JIT_TRACE.md section 136X.3: the exits made from the IR and allocation kept with the trace (`EXIT3`: per snapshot only its landing
/// address and frames at compile time, the heads, descriptions and stack-tag lists at their first question, the shape hash at the flush that
/// needs it): the programs give the reference results in every mode. (Section 137K: the lever and its `ccheck` comparison are deleted.)
#[test]
fn s136x_kept_exits() {
    let progs = [
        "h1_towers_piles",
        "b5_sink",
        "j1_sort_objects",
        "s1_frame_sides",
    ];
    let mut jobs = b1_jobs(&progs, &[""]);
    for p in MUST_TRACE {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace));
        }
    }
    assert!(!compare(jobs).is_empty());
}

/// docs/JIT_TRACE.md section 136X.2: the exits restored by the handler before their deferred stub is assembled are counted as that stub counts them and
/// decide its links at the first exit, so the trace sets do not depend on when the stubs are assembled: with `stubn=1` (every stub at its first exit)
/// and `stubn=16` / `stubn=255` the programs record, install, flush and blacklist the same traces, report the same hot exits and take the same exits.
/// Mutant `stubn_count_plain`. Section 139: the jobs run without address-space randomisation (`TR_CORE_NOASLR`): with it, a program whose
/// formation follows heap addresses could pass the same-limits check by chance and then differ in another mode (one failure seen under load).
#[test]
fn s136x_stubn_formation() {
    let mut progs: Vec<&str> = MUST_TRACE.to_vec();
    progs.extend(["h1_towers_piles", "s1_frame_sides"]);
    progs.extend(selected(false).iter().map(|p| p.name));
    // (`stubn=01` is `stubn=1` again: a program whose two runs with the same limits differ is not compared)
    let modes = ["stubn=1", "stubn=01", "stubn=16", "stubn=255"];
    let mut jobs = Vec::new();
    for p in &progs {
        for n in modes {
            // (seeded: some programs draw random numbers)
            jobs.push(
                Job::new(p, "always")
                    .limits_s(n)
                    .seed(0)
                    .env("RUSTYNAIL_SEED", "0")
                    .env("TR_CORE_NOASLR", "1"),
            );
        }
        // (the same limits with the verbose log, which allocates: a program whose trace set follows the collector's pacing (a placed stub charges
        // code memory too) is not compared either)
        jobs.push(
            Job::new(p, "always")
                .limits_s("stubn=001")
                .seed(0)
                .env("RUSTYNAIL_SEED", "0")
                .env("TR_CORE_NOASLR", "1")
                .env("TR_CORE_VERBOSE", "2"),
        );
    }
    let key = |s: &TStats| {
        (
            [s.recorded, s.installed, s.entered, s.flushes, s.rerecord],
            [
                s.blacklisted,
                s.refused,
                s.ineffective,
                s.hot_type,
                s.hot_other,
            ],
            [s.exits, s.side_recorded, s.side_installed],
        )
    };
    let out = compare(jobs);
    let (mut sides, mut waited, mut skipped) = (0, 0, 0);
    for p in &progs {
        let of = |n: &str| {
            out.iter()
                .find(|(j, _)| j.prog == *p && j.limits == n)
                .map(|(_, o)| o)
                .unwrap_or_else(|| panic!("{p} [{n}] missing"))
        };
        let one = of("stubn=1");
        if key(&one.stats) != key(&of("stubn=01").stats)
            || key(&one.stats) != key(&of("stubn=001").stats)
        {
            skipped += 1;
            continue;
        }
        sides += one.stats.side_installed;
        for n in &modes[2..] {
            let o = of(n);
            waited += u64::from(o.stats.dstubs < one.stats.dstubs);
            assert_eq!(
                key(&one.stats),
                key(&o.stats),
                "{p}: the trace set with {n} differs from stubn=1"
            );
        }
    }
    assert!(sides > 0, "no side trace was installed");
    assert!(waited > 0, "stubn never made a stub wait");
    assert!(
        skipped * 4 < progs.len(),
        "{skipped} of {} programs are not deterministic",
        progs.len()
    );
}

/// docs/JIT_TRACE.md section 135C.1: the loop pass that adopts the recording as its pre-roll (`LOOP4`: constants, snapshots and frame links taken
/// as they are, the end laid out in one pass): the programs give the reference results in every mode and over the corpus. Mutant
/// `loop4_snap_moved`. (Section 137K: the old pass and the `ccheck` comparison are deleted.)
#[test]
fn s135c_loop4_programs() {
    let progs = ["h1_towers_piles", "b5_sink", "j1_sort_objects", "rec_tree"];
    let mut jobs = b1_jobs(&progs, &[""]);
    for p in MUST_TRACE {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace));
        }
    }
    for p in selected(false) {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p.name, trace));
        }
    }
    assert!(!compare(jobs).is_empty());
}

/// docs/JIT_TRACE.md section 134C.1: the new allocator core (`RA2`, `tr::ra2`) of looped roots and unfused traces: the programs give the reference
/// results in every mode and over the corpus. Mutant `ra2_hint_ignored`. (Section 137K: the lever and the `ccheck` comparison with the old
/// allocator are deleted; `ra::allocate_hinted` stays as the fallback of the configurations the core does not reproduce.)
#[test]
fn s134c_ra2_programs() {
    let progs = ["h1_towers_piles", "b5_sink", "j1_sort_objects", "rec_tree"];
    let mut jobs = b1_jobs(&progs, &[""]);
    for p in MUST_TRACE {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p, trace));
        }
    }
    for p in selected(false) {
        for trace in ["always", "on2"] {
            jobs.push(Job::new(p.name, trace));
        }
    }
    assert!(!compare(jobs).is_empty());
}

/// Section 114C: the recorder's memos (the header guards of a hash access per table reference and forwarding epoch; the constants) on programs
/// whose loops change the tables they read between two reads, and name more constants than the memo has entries. Debug builds compare every
/// memo hit with the old path (`Rec::hash_ref_k`, `TraceIr::konst`) and the step table with the old count (`Rec::on_step`).
#[test]
fn s114_rec_programs() {
    let progs = [
        "s114_recmemo",
        "s113_rfwd",
        "s76_side_fail",
        "s87_fuse_fields",
        "j1_sort_objects",
    ];
    let mut jobs = b1_jobs(&progs, &["nofwd=1", "nofwd=0"]);
    for trace in ["always", "on2"] {
        jobs.push(Job::new("s114_recmemo", trace).opts("-cse"));
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
}

/// docs/JIT_TRACE.md section 113C: forwarding while recording (`nofwd=1`: the recorder's builder looks loads, stores, header loads,
/// bounds guards and dynamic-mask `HREFV`s up in the indexed memory log before it appends them; an op that is not header-safe is a
/// barrier, a key insertion into a table allocated on the trace forgets that table only) against the pass on the finished recording
/// (`nofwd=0`: the copy through a second builder), in every mode (the in-place pass that ran as the oracle, and found nothing to replace in
/// 1671 recordings of the benchmark corpus, is deleted: 113C.2; section 137K: the `ccheck` corpus run too). Mutants `rfwd_kill_skip`, `rfwd_no_barrier`, `midx_group_store_ignored`, `rfwd_elided_snap_late`
/// (`rfwd_escape_never`: `tr_loop::rfwd_barriers_on_hand_made_recordings`; `rfwd_consts_as_recorded`:
/// `identical_regeneration_is_not_installed`).
#[test]
fn s113_rfwd_programs() {
    assert_eq!(TrLimits::parse("nofwd=0").0.nofwd, 0);
    assert_eq!(TrLimits::parse("nofwd=9").0.nofwd, 1);
    assert_eq!(TrLimits::default().nofwd, rn_jit::tr::cache::NOFWD_PROCESS);
    assert_eq!(rn_jit::tr::cache::NOFWD_PROCESS, 1);
    let progs = [
        "s113_rfwd",
        "s75_oframe",
        "h1_towers_piles",
        "s76_side_fail",
        "s87_fuse_fields",
        "s79_selfst",
        "b5_sink",
        "j1_sort_objects",
        "s1_frame_sides",
        "rec_tree",
    ];
    let mut jobs = b1_jobs(&progs, &["nofwd=1", "nofwd=0"]);
    // (without CSE the `AREF` of a replaced array load is no `AREF` of the access that replaced it: it stays without a user)
    for trace in ["always", "on2"] {
        jobs.push(Job::new("s113_rfwd", trace).opts("-cse"));
        jobs.push(Job::new("s113_rfwd", trace).opts("-cse -loop"));
        jobs.push(Job::new("s79_selfst", trace).opts("-cse"));
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    // no compile of them is refused by the back end (the dead instructions of a recording are not swept)
    for (j, o) in &res {
        if j.opts.starts_with("-cse") {
            assert!(
                !o.stats.aborts.keys().any(|k| k.starts_with("Compile"))
                    && !o.stats.side_aborts.keys().any(|k| k.starts_with("Compile")),
                "{} [{} {}]: aborts {:?} {:?}",
                j.prog,
                j.trace,
                j.limits,
                o.stats.aborts,
                o.stats.side_aborts
            );
        }
    }
}

/// docs/JIT_TRACE.md section 113D (`be2`): the direct encoding of a fused trace (bit 0: its body while it is selected, bit 1: everything
/// around the body of a side trace, linked without a micro-op program) against the micro-op list and `x86::emit_ex`: the programs give the
/// reference results with `be2` 0 / 1 / 3 in every mode, and no compile fails to link (section 137K: the `ccheck` comparison with the
/// micro-op path is deleted). Mutants `be2_enc_drop_store`, `be2_link_fix_base`,
/// `be2_enc_disp32`. (The encoders themselves: `benc::tests`.)
#[test]
fn s113_be2_programs() {
    assert_eq!(TrLimits::parse("be2=1").0.be2, 1);
    assert_eq!(TrLimits::parse("be2=0").0.be2, 0);
    assert_eq!(TrLimits::parse("be2=99").0.be2, 15);
    assert_eq!(TrLimits::default().be2, rn_jit::tr::cache::BE2_PROCESS);
    let progs = [
        "s76_side_fail",
        "h1_towers_piles",
        "s87_fuse_fields",
        "s1_frame_sides",
        "rec_tree",
    ];
    let res = compare(b1_jobs(&progs, &["be2=15", "be2=3", "be2=0"]));
    assert!(!res.is_empty());
    let mut jobs = Vec::new();
    for p in progs.iter().copied().chain(MUST_TRACE.iter().copied()) {
        for trace in ["always", "on2"] {
            for lim in ["be2=15", "be2=3", "be2=1"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
            }
            // (small pools: evictions, spills, reloads and patched exit maps in the directly encoded body)
            jobs.push(Job::new(p, trace).limits_s("be2=15,asmfuse=2"));
        }
    }
    for p in selected(false) {
        jobs.push(Job::new(p.name, "always").limits_s("be2=15"));
    }
    for (j, o) in &compare(jobs) {
        assert!(
            !o.stats.aborts.contains_key("Compile(x86)")
                && !o.stats.side_aborts.contains_key("Compile(x86)"),
            "{} [{} {}]: a compile failed to link",
            j.prog,
            j.trace,
            j.limits
        );
    }
}

/// docs/JIT_TRACE.md section 200BI (`fastemit`): the lean emitters of the fused pass's simple guard / load ops against the interpreter, with the
/// small register pools of `asmfuse=2`, and in `check` mode (bit 8: every fast-path op is emitted the generic way too and the bytes are compared;
/// a difference panics). Mutants `fastemit_cmp_cc`, `fastemit_fload_off`, `fastemit_sload_tag`, and the ones of the later families.
#[test]
fn s200_fastemit_programs() {
    assert_eq!(TrLimits::parse("fastemit=7").0.fastemit, 7);
    assert_eq!(TrLimits::parse("fastemit=263").0.fastemit, 263);
    assert_eq!(TrLimits::parse("fastemit=9999").0.fastemit, 0x1ff);
    assert_eq!(
        TrLimits::default().fastemit,
        rn_jit::tr::cache::FASTEMIT_PROCESS
    );
    let progs = [
        "s76_side_fail",
        "h1_towers_piles",
        "s87_fuse_fields",
        "s1_frame_sides",
        "rec_tree",
    ];
    let mut jobs = Vec::new();
    for p in progs.iter().copied().chain(MUST_TRACE.iter().copied()) {
        for trace in ["always", "on2"] {
            for lim in ["fastemit=127", "fastemit=383", "fastemit=511"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
            }
            jobs.push(Job::new(p, trace).limits_s("fastemit=127,asmfuse=2"));
        }
    }
    for p in selected(false) {
        jobs.push(Job::new(p.name, "always").limits_s("fastemit=127"));
    }
    for (j, o) in &compare(jobs) {
        assert!(
            !o.stats.aborts.contains_key("Compile(x86)")
                && !o.stats.side_aborts.contains_key("Compile(x86)"),
            "{} [{} {}]: a compile failed to link",
            j.prog,
            j.trace,
            j.limits
        );
    }
}

/// docs/JIT_TRACE.md section 209BR (`fastemit` bit 64): the lean `TNEW` emitter against the generic one. The programs that allocate tables inline
/// (`s111_tnew`, `s111_tnew_pace`, `s182_tnewarr`, `s182_tnewarr_mid`, the sinking programs, the raytrace program) in every trace mode with the
/// bit on (127), in check mode (383: both emitters, bytes / references / bindings / labels asserted equal), with an exit storm, budgets and GC
/// stress 1 / 2, `tnewfast` 7 / 3 / 1; every job against the interpreter. Counts the `TNEW`s the lean emitter took in check mode. Mutants
/// `fastemit_tnew_class`, `fastemit_tnew_label`, `fastemit_tnew_hdr`, `fastemit_tnew_save`.
#[test]
fn s209_tnew_fastemit() {
    assert_eq!(rn_jit::tr::cache::FASTEMIT_PROCESS & 64, 64);
    let mut jobs = Vec::new();
    for prog in [
        "s111_tnew",
        "s111_tnew_pace",
        "s182_tnewarr",
        "s182_tnewarr_mid",
        "s111_mattpl",
        "s108_numwiden_rt",
    ] {
        for trace in ["always", "on2"] {
            for l in [
                "fastemit=127",
                "fastemit=383",
                "fastemit=383,tnewfast=3",
                "fastemit=383,tnewfast=1",
            ] {
                for (opts, budget) in [("", 0), ("+verify", 0), ("+exitstorm=3", 0), ("", 17)] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(l);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
            }
            // (the pace program counts the collections of the interpreter: no GC stress)
            for gc in ["1", "2"].into_iter().filter(|_| prog != "s111_tnew_pace") {
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s("fastemit=383")
                        .env("RUSTYNAIL_GC_STRESS", gc),
                );
            }
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    for (j, o) in &res {
        assert!(
            !o.stats.aborts.contains_key("Compile(x86)")
                && !o.stats.side_aborts.contains_key("Compile(x86)"),
            "{} [{} {}]: a compile failed to link",
            j.prog,
            j.trace,
            j.limits
        );
    }
}

/// docs/JIT_TRACE.md section 212BU (`fastemit` bit 128): the lean `TNEW` emitter in the generic (non-fused) walk (loop roots, segments, preludes) against
/// the generic emitter and the interpreter. The allocation programs in every trace mode with the bit on (255), in check mode (511: both emitters, bytes /
/// references / bindings / labels asserted equal), with an exit storm, `+verify`, budgets, GC stress 1 / 2, the fused pass off (`asmfuse=0`: every trace
/// takes the generic walk), `tnewfast` 7 / 3 / 1, small register pools. Mutant `fastemit_tnew_old_live` (the call site has no live registers) and the
/// four `fastemit_tnew_*` of 209BR (the emitter is shared).
#[test]
fn s212_tnew_old_fastemit() {
    assert_eq!(rn_jit::tr::cache::FASTEMIT_PROCESS & 128, 128);
    assert_eq!(TrLimits::parse("fastemit=511").0.fastemit, 511);
    let mut jobs = Vec::new();
    for prog in [
        "s111_tnew",
        "s111_tnew_pace",
        "s182_tnewarr",
        "s182_tnewarr_mid",
        "s111_mattpl",
        "s108_numwiden_rt",
        "rec_tree",
        "h1_towers_piles",
    ] {
        for trace in ["always", "on2"] {
            for l in [
                "fastemit=255,asmfuse=0",
                "fastemit=511,asmfuse=0",
                "fastemit=511,asmfuse=0,tnewfast=3",
                "fastemit=511,asmfuse=0,tnewfast=1",
                "fastemit=511,fusecov=0",
                "fastemit=255",
            ] {
                for (opts, budget) in [("", 0), ("+verify", 0), ("+exitstorm=3", 0), ("", 17)] {
                    let mut j = Job::new(prog, trace).opts(opts).limits_s(l);
                    if budget != 0 {
                        j = j.budget(budget);
                    }
                    jobs.push(j);
                }
            }
            for gc in ["1", "2"].into_iter().filter(|_| prog != "s111_tnew_pace") {
                jobs.push(
                    Job::new(prog, trace)
                        .limits_s("fastemit=511,asmfuse=0")
                        .env("RUSTYNAIL_GC_STRESS", gc),
                );
            }
        }
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    for (j, o) in &res {
        assert!(
            !o.stats.aborts.contains_key("Compile(x86)")
                && !o.stats.side_aborts.contains_key("Compile(x86)"),
            "{} [{} {}]: a compile failed to link",
            j.prog,
            j.trace,
            j.limits
        );
    }
}

/// docs/JIT_TRACE.md section 53 (`memtune`): the process allocator set-up parses, is off by default (53.5) and can be switched on (it changes when
/// memory goes back to the kernel, never what a program computes).
#[test]
fn f53_memtune_knob() {
    assert_eq!(TrLimits::default().memtune, 1);
    assert_eq!(rn_jit::tr::cache::MEMTUNE_PROCESS, 1);
    assert_eq!(TrLimits::parse("memtune=1").0.memtune, 1);
    assert_eq!(TrLimits::parse("memtune=0").0.memtune, 0);
    assert_eq!(TrLimits::parse("memtune=7").0.memtune, 1);
    assert!(TrLimits::parse("memtune=0").1.is_empty());
}

/// docs/JIT_TRACE.md section 53 (`codemap`): the dual-mapped code arena (traces installed, deferred stubs placed and exits patched without
/// `mprotect`) against the single mapping: the programs that must trace and the side-trace / deferred-stub programs of the corpus, `always` and
/// `on2`, `codemap` 1 / 0, with an exit storm, `+verify` and GC stress 1 / 2 in both collector modes on the shipped value; every job against the
/// interpreter. (The arena's own tests in `mem.rs` cover packing, patching, freeing and `fork`.)
#[test]
fn f53_codemap_programs() {
    assert_eq!(TrLimits::default().codemap, 1);
    assert_eq!(TrLimits::parse("codemap=0").0.codemap, 0);
    let mut jobs = Vec::new();
    for p in MUST_TRACE {
        for trace in ["always", "on2"] {
            for lim in ["codemap=1", "codemap=0"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
            }
        }
        jobs.push(
            Job::new(p, "always")
                .opts("+exitstorm=3 +verify")
                .limits_s("codemap=1"),
        );
        for gc in ["1", "2"] {
            for mode in ["gen", "inc"] {
                let mut j = Job::new(p, "always")
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s("codemap=1");
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
        }
    }
    compare(jobs);
}

/// docs/JIT_TRACE.md section 39.2 (T3, `heatside`): exits of a full family that keep coming back get side traces beyond `maxside`. `t3_01_heatside`
/// (a 40-way branch chain in one hot loop, a chain whose late branches stop being taken, an error raised in a late branch under `pcall` and a
/// collection in another) x `always` / `on2` x `heatside` 0 / 48, `+verify`; for the shipped value: exit storm, emulator, budgets 3 / 17 / 200, GC
/// stress 1 / 2 in both collector modes, stack-move stress; every job against the interpreter. In `always` mode (deterministic counts) the shipped
/// rule grants side traces and `heatside=0` none; the family cap (`heatside=4`), the state budget (`heatbudget=3`: exactly 3), the wait
/// (`heatwait=255`) and the depth limit (`heatdepth=0`) each grant fewer than the shipped values. Detector of `heatside_never`, `heatside_cap_ignored`,
/// `heatside_budget_ignored`, `heatwait_ignored`, `heatdepth_ignored`.
#[test]
fn t3_heatside_programs() {
    let p = "t3_01_heatside";
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in ["heatside=0", "heatside=48"] {
            jobs.push(Job::new(p, trace).limits_s(lim));
            jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
        }
        let lim = "heatside=48";
        jobs.push(
            Job::new(p, trace)
                .opts("+exitstorm=3 +verify")
                .limits_s(lim),
        );
        jobs.push(Job::new(p, trace).opts("+emurun +verify").limits_s(lim));
        for b in [3, 17, 200] {
            jobs.push(Job::new(p, trace).budget(b).limits_s(lim));
        }
        for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
            let mut j = Job::new(p, trace)
                .env("RUSTYNAIL_GC_STRESS", gc)
                .limits_s(lim);
            if mode == "inc" {
                j = j.env("RUSTYNAIL_GC_MODE", "inc");
            }
            jobs.push(j);
        }
        jobs.push(
            Job::new(p, trace)
                .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                .limits_s(lim),
        );
    }
    for lim in ["heatside=4", "heatbudget=3", "heatwait=255", "heatdepth=0"] {
        jobs.push(Job::new(p, "always").limits_s(lim));
    }
    let res = compare(jobs);
    let granted = |lim: &str| {
        res.iter()
            .find(|(j, _)| {
                j.trace == "always"
                    && j.opts.is_empty()
                    && j.env.is_empty()
                    && j.budget.is_none()
                    && j.limits == lim
            })
            .map(|(_, o)| o.stats.heat_granted)
            .expect("job")
    };
    for (j, o) in &res {
        if j.limits == "heatside=0" {
            assert_eq!(
                o.stats.heat_granted,
                0,
                "{}: grants with the rule off ({})",
                j.tag(),
                o.stats.line()
            );
        }
    }
    let full = granted("heatside=48");
    assert!(
        full >= 8,
        "the shipped rule grants side traces beyond the cap: {full}"
    );
    assert_eq!(granted("heatbudget=3"), 3, "the state budget");
    for lim in ["heatside=4", "heatwait=255", "heatdepth=0"] {
        let g = granted(lim);
        assert!(
            g < full,
            "{lim}: {g} grants, not fewer than the shipped {full}"
        );
    }
}

/// N1 (docs/JIT_TRACE.md section 41): the loop-body diet. Constant index offsets folded into the array accesses (`ixfuse`), the counted-loop back-edge
/// (`cloop`) and the carried negated index (`nidx`), each alone, all together and all off, against the interpreter in every checking mode.
/// Mutants `ixfuse_*`, `cloop_*`, `nidx_*`.
#[test]
fn n1_programs() {
    let mut jobs = Vec::new();
    for lim in [
        "ixfuse=1,cloop=0,nidx=0",
        "ixfuse=0,cloop=1,nidx=0",
        "ixfuse=0,cloop=0,nidx=1",
        "ixfuse=1,cloop=1,nidx=1",
        "ixfuse=1,cloop=1,nidx=1,aidx=1",
        "ixfuse=0,cloop=0,nidx=0",
    ] {
        for trace in ["always", "on2"] {
            for p in [
                "n1_offsets",
                "n1_steps",
                "n1_limits",
                "n1_exits",
                "n1_matrix",
                "n1_fill",
                "n1_negidx",
            ] {
                for opts in [
                    "",
                    "+verify",
                    "+exitstorm=3",
                    "+exitstorm=1 +verify",
                    "+randra=5 +verify",
                    "+emurun +verify",
                    "-loop",
                ] {
                    let mut j = Job::new(p, trace).opts(opts);
                    j.limits = lim.into();
                    jobs.push(j);
                }
            }
        }
        for p in ["n1_offsets", "n1_exits", "n1_matrix"] {
            let mut j = Job::new(p, "always")
                .opts("+verify")
                .env("RUSTYNAIL_GC_STRESS", "2");
            j.limits = lim.into();
            jobs.push(j);
            let mut j = Job::new(p, "always").budget(17);
            j.limits = lim.into();
            jobs.push(j);
        }
    }
    compare(jobs);
}

/// Section 154G (`ivreduce`): the loop variable of a counted loop with a carried negated index is restored at exits as `0 - ne` (a `SNAP_NEG` entry),
/// and the float-array load addresses through the negated index alone (`F_NOIDX`: no register for the loop variable; the cold NaN path rebuilds the
/// tag index). Both knob values x the N1 knobs, against the interpreter in every checking mode. Mutants `ivr_*`.
#[test]
fn g154_ivreduce_programs() {
    let mut jobs = Vec::new();
    for lim in [
        "ivreduce=1",
        "ivreduce=0",
        "ivreduce=1,aidx=1",
        "ivreduce=1,budhoist=0,pollk=0",
        "ivreduce=1,cloop=0",
        "ivreduce=1,nidx=0",
    ] {
        for trace in ["always", "on2"] {
            for p in [
                "g154_float_exits",
                "g154_iv_loops",
                "n1_exits",
                "n1_negidx",
                "n1_matrix",
                "n1_offsets",
            ] {
                for opts in [
                    "",
                    "+verify",
                    "+exitstorm=3",
                    "+exitstorm=1 +verify",
                    "+randra=5 +verify",
                    "+emurun +verify",
                    "-loop",
                ] {
                    let mut j = Job::new(p, trace).opts(opts);
                    j.limits = lim.into();
                    jobs.push(j);
                }
            }
        }
        for p in ["g154_float_exits", "g154_iv_loops"] {
            let mut j = Job::new(p, "always")
                .opts("+verify")
                .env("RUSTYNAIL_GC_STRESS", "2");
            j.limits = lim.into();
            jobs.push(j);
            for b in [3, 17] {
                let mut j = Job::new(p, "always").budget(b);
                j.limits = lim.into();
                jobs.push(j);
            }
        }
    }
    // on 5.4 this is the program whose loop keeps the rewrite (the build without it fails), so the detector there of `ivr_flag_dropped`,
    // `ivr_stub_no_neg` and `ivr_rust_no_neg`: the programs above drop it, as no loop of theirs saves a PHI without float-array loads
    for trace in ["always", "on2"] {
        jobs.push(Job::new("s116_farr", trace));
        jobs.push(Job::new("s116_farr", trace).opts("+exitstorm=3 +verify"));
    }
    compare(jobs);
}

/// Section 157K (`internfast`): the front cache of the string table behind `string.sub` results of 2..8 bytes. The program against the interpreter with the
/// cache on and off, in the checking modes and under GC stress 1 and 2 (a cached string that dies must leave the cache; one found dead but unswept must be
/// revived). Detectors of the mutants `sfc_stale_entry`, `sfc_len_skip`, `sfc_hit_no_revive`.
#[test]
fn i157_internfast_programs() {
    let mut jobs = Vec::new();
    for knob in ["1", "0"] {
        for trace in ["always", "on2"] {
            for opts in ["", "+verify", "+exitstorm=3", "+emurun +verify"] {
                jobs.push(
                    Job::new("i157_sub_cache", trace)
                        .opts(opts)
                        .env("RUSTYNAIL_INTERNFAST", knob),
                );
            }
        }
        for stress in ["1", "2"] {
            jobs.push(
                Job::new("i157_sub_cache", "always")
                    .opts("+verify")
                    .env("RUSTYNAIL_GC_STRESS", stress)
                    .env("RUSTYNAIL_INTERNFAST", knob),
            );
        }
    }
    compare(jobs);
}

/// Section 154G stage 2 (`ivreduce2`): `aidx` with a policy. The programs against the interpreter in the checking modes; the dump of the loop trace has a
/// complemented index in the body (`NEG` / `BNOT`) for the invariant column index of a matrix product and none for an index made in the body and used once.
/// Detector of `ivr2_single_ok`.
#[test]
fn g154_ivreduce2_programs() {
    let mut jobs = Vec::new();
    for lim in [
        "ivreduce2=1",
        "ivreduce2=3",
        "ivreduce2=1,ivreduce=0",
        "ivreduce2=1,nidx=0",
        "ivreduce2=1,aidx=1",
    ] {
        for trace in ["always", "on2"] {
            for p in [
                "g154_aidx_inv",
                "g154_aidx_single",
                "n1_matrix",
                "n1_offsets",
                "n1_fill",
                "n1_exits",
                "g154_float_exits",
            ] {
                for opts in [
                    "",
                    "+verify",
                    "+exitstorm=3",
                    "+randra=5 +verify",
                    "+emurun +verify",
                    "-loop",
                ] {
                    let mut j = Job::new(p, trace).opts(opts);
                    j.limits = lim.into();
                    jobs.push(j);
                }
            }
        }
        for p in ["nest_frame"] {
            for opts in ["-fold", "-cse", "-fold -cse", "-loop"] {
                let mut j = Job::new(p, "always").opts(opts);
                j.limits = lim.into();
                jobs.push(j);
            }
        }
        for p in ["g154_aidx_inv", "n1_matrix"] {
            let mut j = Job::new(p, "always")
                .opts("+verify")
                .env("RUSTYNAIL_GC_STRESS", "2");
            j.limits = lim.into();
            jobs.push(j);
        }
    }
    compare(jobs);
    fn body_complements(prog: &str, lim: &str) -> usize {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "g154-aidx-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut j = Job::new(prog, "always").env("TR_CORE_DUMP", dir.to_str().unwrap());
        j.limits = lim.into();
        let _ = compare(vec![j]);
        let mut n = 0;
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_some_and(|x| x == "txt") {
                let text = std::fs::read_to_string(&p).unwrap();
                let mut in_body = false;
                for l in text.lines() {
                    if l.starts_with("; loop:") {
                        break;
                    }
                    if l.contains(" LOOP ") {
                        in_body = true;
                    } else if in_body && (l.contains(" NEG ") || l.contains(" BNOT ")) {
                        n += 1;
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        n
    }
    assert_eq!(body_complements("g154_aidx_inv", "ivreduce2=0"), 0);
    assert!(
        body_complements("g154_aidx_inv", "ivreduce2=1") >= 1,
        "no complemented index in the matrix loop"
    );
    assert_eq!(
        body_complements("g154_aidx_single", "ivreduce2=1"),
        0,
        "a complemented index used once"
    );
}

/// Section 154G: the loop variable's register goes when nothing else reads it (the dump of the loop trace has one PHI fewer with `ivreduce`), and stays
/// when a store reads it (the rewrite is not kept when it only adds the negated index as a carried value). Detector of `ivr_keep_always`.
#[test]
fn g154_array_rec_keeps_phis() {
    fn phis(prog: &str, lim: &str) -> usize {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "g154-phis-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut j = Job::new(prog, "always").env("TR_CORE_DUMP", dir.to_str().unwrap());
        j.limits = lim.into();
        let _ = compare(vec![j]);
        let mut total = 0;
        let mut loops = 0;
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_some_and(|x| x == "txt") {
                for l in std::fs::read_to_string(&p).unwrap().lines() {
                    if let Some(r) = l.strip_prefix("; loop: ") {
                        // `; loop: 26 pre-roll, 3 phis, 9 body; ...`
                        let n: usize = r
                            .split(", ")
                            .nth(1)
                            .and_then(|x| x.strip_suffix(" phis"))
                            .and_then(|x| x.parse().ok())
                            .expect("loop line");
                        total += n;
                        loops += 1;
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(loops >= 1, "{prog} [{lim}]: no loop trace dumped");
        total
    }
    fn loop_line(prog: &str, lim: &str) -> String {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "g154-line-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut j = Job::new(prog, "always").env("TR_CORE_DUMP", dir.to_str().unwrap());
        j.limits = lim.into();
        let _ = compare(vec![j]);
        let mut lines = Vec::new();
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_some_and(|x| x == "txt") {
                let text = std::fs::read_to_string(&p).unwrap();
                lines.extend(
                    text.lines()
                        // the loop statistics and the snapshots (`S<n> pc=..`): a discarded rewrite leaves no entry naming another value
                        .filter(|l| {
                            l.starts_with("; loop: ") || (l.starts_with('S') && l.contains(" pc="))
                        })
                        .map(str::to_string),
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!lines.is_empty(), "{prog} [{lim}]: no loop trace dumped");
        lines.sort();
        lines.join("\n")
    }
    let (r0, r1) = (
        phis("g154_phi_read", "ivreduce=0"),
        phis("g154_phi_read", "ivreduce=1"),
    );
    // (5.4 does not hoist the bounds check of a single access: the loop variable stays)
    if cfg!(rustynail_lua54) {
        assert!(r1 <= r0, "the read loop's PHIs: off {r0}, on {r1}");
    } else {
        assert_eq!(r1 + 1, r0, "the read loop's PHIs: off {r0}, on {r1}");
    }
    let (s0, s1) = (
        phis("g154_phi_store", "ivreduce=0"),
        phis("g154_phi_store", "ivreduce=1"),
    );
    assert_eq!(s0, s1, "the store loop's PHIs: off {s0}, on {s1}");
    // a body that reads the index itself: the rewrite saves no PHI, so the loop built without it is kept, instruction for instruction
    // (`ivr_keep_always` keeps the rewritten one, whose body is one instruction shorter)
    let (u0, u1) = (
        loop_line("g154_phi_used", "ivreduce=0"),
        loop_line("g154_phi_used", "ivreduce=1"),
    );
    assert_eq!(u0, u1, "the loop that reads its index");
}

/// Section 154G: the cold NaN path of a `F_NOIDX` float load rebuilds the tag index from the negated one: an array of real NaNs stays in its trace
/// (a wrong index reads another byte, the tag compare fails and the trace exits: the same output, so the exits are counted). Detector of `ivr_cold_*`.
#[test]
fn g154_nan_cold_path_stays_in_trace() {
    let mut js = Vec::new();
    for lim in ["ivreduce=1", "ivreduce=0"] {
        for p in ["g154_nan_loop"] {
            let mut j = Job::new(p, "always");
            j.limits = lim.into();
            js.push(j);
        }
    }
    for (j, o) in &compare(js) {
        assert!(
            o.stats.entered >= 1,
            "{}: no trace ran: {}",
            j.tag(),
            o.stats.line()
        );
        assert!(
            o.stats.exits < 4000,
            "{}: {} exits (the NaN path left the trace, about 1600 expected): {}",
            j.tag(),
            o.stats.exits,
            o.stats.line()
        );
    }
}

/// Section 59 knob settings: off, the hoisted budget alone, and with chunk polls of 4 and 64 iterations.
/// Section 63: `bhmin` set explicitly everywhere (the shipped default is the policy); 0 = every eligible loop hoisted, 16 = the policy (both forms in
/// one program), 1 << 30 = every loop kept in the per-iteration form while the knob is on.
const S59_LIMITS: [&str; 6] = [
    "budhoist=0,pollk=0,bhmin=0",
    "budhoist=1,pollk=0,bhmin=0",
    "budhoist=1,pollk=4,bhmin=0",
    "budhoist=1,pollk=64,bhmin=0",
    "budhoist=1,pollk=32,bhmin=16",
    "budhoist=1,pollk=32,bhmin=1073741824",
];
const S59_NAMES: [&str; 8] = [
    "s59_nested",
    "s59_break",
    "s59_error",
    "s59_hooks",
    "s59_coro",
    "s59_counts",
    "n1_exits",
    "s63_policy",
];

/// Section 59 (docs/JIT_TRACE.md): the hoisted loop budget and the chunk poll against the interpreter, in the checking modes and under count budgets
/// that end inside chunks (1, 3, 17, 200). Mutants `bh_*`.
#[test]
fn s59_programs() {
    let mut jobs = Vec::new();
    for lim in S59_LIMITS {
        for p in S59_NAMES {
            for (trace, opts) in [
                ("always", ""),
                ("always", "+verify"),
                ("always", "+exitstorm=3"),
                ("always", "+emurun +verify"),
                ("on2", ""),
            ] {
                jobs.push(Job::new(p, trace).opts(opts).limits_s(lim));
            }
            for b in [1, 3, 17, 200] {
                jobs.push(Job::new(p, "always").budget(b).limits_s(lim));
            }
            jobs.push(
                Job::new(p, "always")
                    .opts("+verify")
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .limits_s(lim),
            );
        }
    }
    compare(jobs);
}

/// Section 59: the count identity `fetches(off) == fetches(run) + insns(run)` with the hoisted budget, under count budgets that end inside chunks, so
/// that every budget exit lands at the instruction of the per-iteration form. Mutants `bh_refund_*`, `bh_slow_need_short`, `bh_chunk_end_ignored`.
#[cfg(feature = "t15_oracle")]
#[test]
fn s59_count_identity() {
    let mut jobs = Vec::new();
    for lim in S59_LIMITS {
        for p in S59_NAMES {
            for b in [None, Some(1), Some(3), Some(17), Some(200)] {
                for opts in ["", "+exitstorm=7"] {
                    let mut j = Job::new(p, "always").opts(opts).limits_s(lim);
                    j.budget = b;
                    j.ident = true;
                    jobs.push(j);
                }
            }
        }
    }
    let n = jobs.len();
    let res = run_all(jobs);
    let mut bad = Vec::new();
    for (j, o) in &res {
        if let Err(e) = ident_check(o) {
            bad.push(format!("{}: {e}", j.tag()));
        }
    }
    assert!(
        bad.is_empty(),
        "{} of {n} identity failures:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Section 59: with the knob on, the `s59` programs still enter their traces, and the hoisted form is taken (fewer executed machine instructions is not
/// observable here; the trace runs at all).
#[test]
fn s59_programs_enter_traces() {
    let mut js = Vec::new();
    for p in ["s59_nested", "s59_break", "s59_counts"] {
        js.push(
            Job::new(p, "always")
                .opts("+verify")
                .limits_s("budhoist=1,pollk=64,bhmin=0"),
        );
    }
    for (j, o) in &compare(js) {
        assert!(
            o.stats.installed >= 1 && o.stats.entered >= 1,
            "{}: no trace ran: {}",
            j.prog,
            o.stats.line()
        );
    }
}

/// Section 63 (`bhmin`): the per-loop policy of the hoisted budget. With `bhmin=16` the `s63_policy` program has both kinds of loop (the 8-iteration
/// loop and the loop recorded with 5 iterations keep the per-iteration body, the long loop is hoisted); with `bhmin=0` nothing is kept; with the knob
/// off nothing is hoisted. Detector of `bhmin_ignored`.
#[test]
fn s63_bhmin_policy() {
    let lims = [
        "budhoist=1,pollk=32,bhmin=16",
        "budhoist=1,pollk=32,bhmin=0",
        "budhoist=0,pollk=32,bhmin=16",
    ];
    let mut js = Vec::new();
    for lim in lims {
        // (`always` records the short loops inside the callers' traces: the policy is asserted at the default and the low threshold)
        js.push(Job::new("s63_policy", "on").limits_s(lim));
        js.push(Job::new("s63_policy", "on2").limits_s(lim));
    }
    for (j, o) in &compare(js) {
        let (h, k) = (o.stats.bh_hoisted, o.stats.bh_kept);
        match j.limits.as_str() {
            "budhoist=1,pollk=32,bhmin=16" => {
                assert!(h >= 1 && k >= 1, "{}: hoisted {h} kept {k}", j.tag())
            }
            "budhoist=1,pollk=32,bhmin=0" => {
                assert!(h >= 1 && k == 0, "{}: hoisted {h} kept {k}", j.tag())
            }
            _ => assert!(h == 0 && k == 0, "{}: hoisted {h} kept {k}", j.tag()),
        }
    }
}

/// N1: the array-loop programs enter their traces with the three knobs on.
#[test]
fn n1_programs_enter_traces() {
    let mut js = Vec::new();
    for p in ["n1_offsets", "n1_matrix", "n1_fill"] {
        let mut j = Job::new(p, "always").opts("+verify");
        j.limits = "ixfuse=1,cloop=1,nidx=1".into();
        js.push(j);
    }
    for (j, o) in &compare(js) {
        assert!(
            o.stats.installed >= 1 && o.stats.entered >= 1,
            "{}: no trace ran: {}",
            j.prog,
            o.stats.line()
        );
    }
}

/// Section 60 (`reroot`, docs/JIT_TRACE.md section 60): a loop root through whose busiest pre-roll site most entries hop into one side trace is flushed
/// once and re-recorded with a path constraint (recordings that follow the old path past the point where the side trace left it are dropped without
/// penalty). The `s60_*` programs (the queens loop, errors raised on the side path with `debug.getlocal` from a message handler and a count hook
/// installed from inside, a branch whose majority changes between phases with a type change at the end) and two section 50 programs, in `always` /
/// `on2` x `reroot` 0 / 1 (`domn=64`: the rule may fire in short runs) / 1 with every pre-roll condition dropped, `+verify`, exit storms, budgets,
/// GC stress 1 / 2 in both collector modes, stack moves; with the oracle feature the instruction-count identity. Asserts that the rule fired in the
/// queens program (`rerootall=0`: at the test thresholds its pre-roll exits stay below 80 %) and in no job with `reroot=0`. Detector of `reroot_never`.
/// Section 62: the probation check reverts the re-record of `s60_worse` and keeps those of `s60_phases` (detectors of `rerootchk_keep_always`,
/// `rerootchk_revert_always`); `rerootchk=0` never checks. Section 98.2: every job with the rule on runs `rerootfn=1` (section 94.2 shipped
/// `rerootfn=0`; the re-roots of these programs are not on loop roots, so the rule never fired).
#[test]
fn s60_reroot_programs() {
    let progs = [
        "s60_queens",
        "s60_side_errors",
        "s60_phases",
        "s50_frame_sides",
        "r1_type_flip",
        "s60_worse",
    ];
    let lims = [
        "reroot=0",
        "reroot=1,domn=64,rerootall=80,rerootchk=1024,rerootkeep=75,rerootfn=1",
        "reroot=1,domn=64,rerootall=0,rerootchk=1024,rerootkeep=75,rerootfn=1",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            for lim in lims {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
                jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
            }
            let lim = lims[2];
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify")
                    .limits_s(lim),
            );
            jobs.push(Job::new(p, trace).budget(3).limits_s(lim));
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .opts("+tracemove")
                    .limits_s(lim),
            );
            #[cfg(feature = "t15_oracle")]
            for b in [None, Some(3), Some(17)] {
                let mut j = Job::new(p, trace).limits_s(lim);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    // section 62: the probation check off (the re-record is always kept)
    for trace in ["always", "on2"] {
        jobs.push(
            Job::new("s60_worse", trace)
                .limits_s("reroot=1,domn=64,rerootall=0,rerootchk=0,rerootfn=1"),
        );
        jobs.push(
            Job::new("s60_queens", trace)
                .limits_s("reroot=1,domn=64,rerootall=0,rerootchk=0,rerootfn=1"),
        );
    }
    let res = compare(jobs);
    let mut fired = std::collections::BTreeMap::<String, (u64, u64, u64, u64)>::new();
    for (j, o) in &res {
        if j.limits == "reroot=0" {
            assert_eq!(o.stats.reroots, 0, "{}: reroot with the knob off", j.tag());
        }
        let plain = j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() && !j.ident;
        if plain && j.limits != "reroot=0" {
            let e = fired.entry(format!("{} {}", j.prog, j.limits)).or_default();
            e.0 += o.stats.reroots;
            e.1 += o.stats.reroot_drops;
            e.2 += o.stats.reroot_kept;
            e.3 += o.stats.reroot_reverts;
        }
        if j.limits.contains("rerootchk=0") {
            assert_eq!(
                o.stats.reroot_reverts + o.stats.reroot_kept,
                0,
                "{}: probation check with rerootchk=0",
                j.tag()
            );
        }
    }
    eprintln!("s60 reroot (roots, drops, kept, reverted): {fired:?}");
    let get = |k: &str| fired.get(k).copied().unwrap_or_default();
    let all0 = "reroot=1,domn=64,rerootall=0,rerootchk=1024,rerootkeep=75,rerootfn=1";
    assert!(
        get(&format!("s60_queens {all0}")).0 > 0,
        "s60_queens: the reroot rule never fired"
    );
    // section 62: the re-record of the three-way loop is no better and is reverted; the re-records of the phase program are better and are kept
    assert!(
        get(&format!("s60_worse {all0}")).3 > 0,
        "s60_worse: the probation check never reverted"
    );
    assert!(
        get(&format!("s60_phases {all0}")).2 > 0,
        "s60_phases: the probation check never kept a re-record"
    );
}

/// Section 92 (docs/JIT_TRACE.md section 92): `sretry`, `libsite`, `rerootgain`. The `s92_*` programs (short tails behind branches and loop ends,
/// rows that grow, a sieve, an error and a count hook on short tails, a float change; a tokenizer whose `match` / `find` outcomes change between
/// phases, an error behind a find outcome) and the section-60 programs in `always` / `on2` x the knobs off / on (`sidemin=4` as in a process,
/// `sretry=1`: one report window of wait) x plain, `+verify`, budget 17; with the knobs on also `+exitstorm=3 +verify`, budget 3, GC stress 1 / 2
/// in both collector modes, stack moves, and with the oracle feature the instruction-count identity. Outputs match the interpreter in every job.
/// Asserts: `sretry` starts short side recordings in `s92_short_tails` and never with the knob off; `rerootgain=110` holds the root of
/// `s60_worse` (its side trace completes no more iterations) and still re-roots `s60_queens`.
#[test]
fn s92_knob_programs() {
    let progs = [
        "s92_short_tails",
        "s92_lib_outcomes",
        "s60_queens",
        "s60_worse",
        "s60_phases",
    ];
    let off = "sidemin=4,sretry=0,libsite=0";
    // (section 94.2: `rerootfn=1`: the re-root of the queens test program is on a function-entry / continuation root)
    let on = "sidemin=4,sretry=1,libsite=1,reroot=1,domn=64,rerootall=0,rerootchk=1024,rerootkeep=100,rerootgain=110,rerootfn=1";
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            for lim in [off, on] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
                jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
            }
            jobs.push(Job::new(p, trace).opts("+exitstorm=3 +verify").limits_s(on));
            jobs.push(Job::new(p, trace).budget(3).limits_s(on));
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(on);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .opts("+tracemove")
                    .limits_s(on),
            );
            #[cfg(feature = "t15_oracle")]
            for b in [None, Some(3), Some(17)] {
                let mut j = Job::new(p, trace).limits_s(on);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    let mut sretry = std::collections::BTreeMap::<String, u64>::new();
    let mut held = std::collections::BTreeMap::<String, (u64, u64)>::new();
    for (j, o) in &res {
        if j.limits == off {
            assert_eq!(
                o.stats.sretry_starts,
                0,
                "{}: sretry with the knob off",
                j.tag()
            );
            assert_eq!(
                o.stats.reroots + o.stats.reroot_held,
                0,
                "{}: reroot with the knob off",
                j.tag()
            );
        }
        let plain = j.opts.is_empty() && j.env.is_empty() && j.budget.is_none() && !j.ident;
        if plain && j.limits == on {
            *sretry.entry(j.prog.clone()).or_default() += o.stats.sretry_starts;
            let e = held.entry(j.prog.clone()).or_default();
            e.0 += o.stats.reroots;
            e.1 += o.stats.reroot_held;
        }
    }
    eprintln!("s92 sretry starts: {sretry:?}; reroot (fired, held): {held:?}");
    assert!(
        sretry.get("s92_short_tails").copied().unwrap_or(0) > 0,
        "s92_short_tails: sretry never started a short side recording"
    );
    assert!(
        held.get("s60_queens").copied().unwrap_or_default().0 > 0,
        "s60_queens: rerootgain held the re-root of the queens loop"
    );
}

/// Section 68 (`regcall`, docs/JIT_TRACE.md section 68): `LIB` calls through `Op::CallD` and the register entries. The `s68_*` programs (find in
/// every form, sub / char / rep / lower / upper / reverse, long-string compares, format / tostring / random / gmatch, a library error behind a
/// traced call) and `s51_call_values` in `always` / `on2` x `regcall` 0 / 1 x plain, `+verify`, budget 17; with `regcall=1` also `+exitstorm=3
/// +verify +randra=5` (random register choices: the operand moves meet every permutation), budget 3, `xregs=3`, GC stress 1 / 2 in both collector
/// modes, stack moves, `+emurun` (the emulator's `CallD`), and with the oracle feature the instruction-count identity. Detector of
/// `regcall_args_rot` and `regcall_arg2_skip`.
#[test]
fn s68_regcall_programs() {
    let progs = [
        "s68_find_calls",
        "s68_sub_char_calls",
        "s68_cmp_calls",
        "s68_mixed_calls",
        "s51_call_values",
    ];
    let mut jobs = Vec::new();
    for p in progs {
        for trace in ["always", "on2"] {
            for lim in ["regcall=0", "regcall=1"] {
                jobs.push(Job::new(p, trace).limits_s(lim));
                jobs.push(Job::new(p, trace).opts("+verify").limits_s(lim));
                jobs.push(Job::new(p, trace).budget(17).limits_s(lim));
            }
            let lim = "regcall=1";
            jobs.push(
                Job::new(p, trace)
                    .opts("+exitstorm=3 +verify +randra=5")
                    .limits_s(lim),
            );
            jobs.push(Job::new(p, trace).budget(3).limits_s(lim));
            jobs.push(Job::new(p, trace).limits_s("regcall=1,xregs=3"));
            for (gc, mode) in [("1", "gen"), ("2", "gen"), ("1", "inc"), ("2", "inc")] {
                let mut j = Job::new(p, trace)
                    .env("RUSTYNAIL_GC_STRESS", gc)
                    .limits_s(lim);
                if mode == "inc" {
                    j = j.env("RUSTYNAIL_GC_MODE", "inc");
                }
                jobs.push(j);
            }
            jobs.push(
                Job::new(p, trace)
                    .env("RUSTYNAIL_JIT_STRESS", "stackmove")
                    .opts("+tracemove")
                    .limits_s(lim),
            );
            if trace == "always" {
                jobs.push(Job::new(p, trace).opts("+emurun").limits_s(lim));
                jobs.push(
                    Job::new(p, trace)
                        .opts("+emurun +exitstorm=7")
                        .limits_s(lim),
                );
            }
            #[cfg(feature = "t15_oracle")]
            for b in [None, Some(3), Some(17)] {
                let mut j = Job::new(p, trace).limits_s(lim);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let res = compare(jobs);
    for (j, o) in &res {
        if j.prog.starts_with("s68_")
            && j.trace == "always"
            && j.opts.is_empty()
            && j.env.is_empty()
        {
            assert!(o.stats.installed > 0, "{}: nothing traced", j.tag());
        }
    }
}

/// docs/JIT_TRACE.md section 151B.1 (`tbardedupe`): a repeated `TBAR` of the same table and value between two collector-step points is dropped;
/// the results equal the reference with the knob on and off, with the trace verifier, exit storms, a small budget and the collector stressed at
/// every safepoint; the knob drops barriers (the verbose counter), none without it. Mutants `tbardedupe_any_value`, `tbardedupe_across_poll`.
#[test]
fn s151b_tbardedupe_programs() {
    let mut jobs = Vec::new();
    for p in ["s151_tbar_dedupe", "h1_towers_piles", "s79_push"] {
        for limits in ["tbardedupe=1", "tbardedupe=0"] {
            for o in ["", "+verify", "+exitstorm=3 +verify", "-loop"] {
                jobs.push(Job::new(p, "always").limits_s(limits).opts(o));
            }
            jobs.push(Job::new(p, "always").limits_s(limits).budget(17));
            for stress in ["1", "2"] {
                jobs.push(
                    Job::new(p, "always")
                        .limits_s(limits)
                        .env("RUSTYNAIL_GC_STRESS", stress),
                );
            }
            // (the heap verifier finds a white object a black table points to, which a lost barrier leaves)
            jobs.push(
                Job::new(p, "always")
                    .limits_s(limits)
                    .env("RUSTYNAIL_GC_STRESS", "2")
                    .env("RUSTYNAIL_GC_VERIFY", "1"),
            );
        }
    }
    let (mut on, mut off) = (0, 0);
    for (j, o) in &compare(jobs) {
        if j.limits == "tbardedupe=1" {
            on += o.stats.tbardedupe;
        } else {
            off += o.stats.tbardedupe;
        }
    }
    assert!(on > 0, "no barrier was dropped");
    assert_eq!(off, 0, "barriers dropped with the knob off");
}

/// docs/JIT_TRACE.md section 151B.1 (`tbardedupe`): the loop of `tests/vm/s151_tbar_count.lua` (barriers (T,V) (T,W) (T,V) (T,V), everything
/// loop-invariant) drops exactly two barriers in the pre-roll and two in the body: the repeats of (T,V), not the barrier of another value, and
/// not the body's first barrier after its poll. Mutants `tbardedupe_any_value` and `tbardedupe_across_poll` drop more (6).
#[test]
fn s151b_tbardedupe_count() {
    let on = compare(vec![
        Job::new("s151_tbar_count", "always").limits_s("tbardedupe=1")
    ]);
    let off = compare(vec![
        Job::new("s151_tbar_count", "always").limits_s("tbardedupe=0")
    ]);
    assert_eq!(
        on[0].1.stats.tbardedupe, 4,
        "barriers dropped with the knob on"
    );
    assert_eq!(
        off[0].1.stats.tbardedupe, 0,
        "barriers dropped with the knob off"
    );
}

/// docs/JIT_TRACE.md section 151B.2 (`arefhoist`): the body copy of an `AREF` with loop-invariant base and index is the pre-roll `AREF`; the
/// results equal the reference with the knob on, also with the trace verifier and exit storms, on the must-trace programs and the tower
/// push/pop loop. Mutant `arefhoist_any_index` (a loop-variant index reads the pre-roll address).
#[test]
fn s151b_arefhoist_programs() {
    let mut jobs = Vec::new();
    for p in MUST_TRACE
        .iter()
        .copied()
        .chain(["h1_towers_piles", "s151_tbar_count", "s79_selfst"])
    {
        for o in ["", "+verify", "+exitstorm=3 +verify"] {
            jobs.push(Job::new(p, "always").limits_s("arefhoist=1").opts(o));
        }
        jobs.push(Job::new(p, "always").limits_s("arefhoist=0"));
    }
    compare(jobs);
}

/// Section 197BF (`peelshare`, `peelabort`): `z197_peelretry` (loops with more invariant general values than registers, a float-array loop with a hole, a big loop
/// with barriers) against the interpreter with the two knobs in every combination, in the checking modes and with the retry-driving features dropped one at a time.
/// Asserts the census of `PEEL_AB` per knob: no pre-roll shared with `peelshare=0`, no early stop without `peelabort=1`, every stop predicted by
/// `peelabort=2` confirmed by the finished build. Mutants `peelshare_nidx_leak` (the shared pre-roll keeps the flag of the build before), `peelabort_never`,
/// `peelabort_one_more` (the bound counts one value more than the body names), `peelabort_snap_all` (the snapshot entries of the planned induction values count).
#[test]
fn z197_peel_retry_programs() {
    let mut jobs = Vec::new();
    for trace in ["always", "on2"] {
        for lim in [
            "peelshare=0,peelabort=0",
            "peelshare=1,peelabort=0",
            "peelshare=0,peelabort=1",
            "peelshare=1,peelabort=1",
            "peelshare=1,peelabort=2",
            "peelshare=1,peelabort=1,nidx=0",
            "peelshare=1,peelabort=1,ivreduce2=0",
            "peelshare=1,peelabort=1,aidx=1",
            "peelshare=1,peelabort=1,hdrbar=0",
            "peelshare=1,peelabort=2,ivreduce=0",
        ] {
            for opts in [
                "",
                "+verify",
                "+exitstorm=3 +verify",
                "-loop",
                "+randra=5 +verify",
            ] {
                jobs.push(Job::new("z197_peelretry", trace).opts(opts).limits_s(lim));
            }
        }
        jobs.push(
            Job::new("z197_peelretry", trace)
                .limits_s("peelshare=1,peelabort=1")
                .env("RUSTYNAIL_GC_STRESS", "2"),
        );
    }
    let res = compare(jobs);
    assert!(!res.is_empty());
    let (mut shared, mut early, mut verified, mut retried_ok) = (0, 0, 0, 0);
    for (j, o) in &res {
        let [sh, ea, ve, bad, ok] = o.stats.peel_retries;
        assert_eq!(
            bad,
            0,
            "{}: a predicted failure the build did not have",
            j.tag()
        );
        if j.opts.is_empty() && j.env.is_empty() {
            if j.limits.starts_with("peelshare=0") {
                assert_eq!(sh, 0, "{}: no pre-roll is shared with peelshare=0", j.tag());
            }
            if !j.limits.contains("peelabort=1") {
                assert_eq!(ea, 0, "{}: no early stop without peelabort=1", j.tag());
            }
            if !j.limits.contains("peelabort=2") {
                assert_eq!(ve, 0, "{}: nothing to verify without peelabort=2", j.tag());
            }
            if j.limits == "peelshare=1,peelabort=1" && j.trace == "always" {
                shared += sh;
                early += ea;
            }
            if j.limits == "peelshare=1,peelabort=0" && j.trace == "always" {
                retried_ok += ok;
            }
            if j.limits == "peelshare=1,peelabort=2" && j.trace == "always" {
                verified += ve;
            }
        }
    }
    assert!(
        shared >= 1,
        "no retry shared its pre-roll: the program no longer drives the retries"
    );
    assert!(early >= 1, "no build was stopped early");
    assert!(verified >= 1, "no early stop was verified");
    assert!(
        retried_ok >= 9,
        "the retried peels (with a shared pre-roll) no longer end well: {retried_ok}"
    );
}

/// Code that runs natively outside tier 1 and the recorded trace ops, and must charge the exact count: the pure `for` loop (`tr/pure_loop.rs`),
/// native self-recursion (`tr/pure_rec.rs`) and the AVX2 escape-time batch (`tr/outer_simd.rs`, the only program of that shape).
const CNT_PROGS: &[Prog] = &[
    Prog {
        name: "cnt_pure_loop",
        small: false,
        src: r#"
local s = 0
for i = 1, 50000 do s = s + (i * 3) % 7 end
print(s)
local x = 1
for i = 1, 3000, 3 do x = (x ~ (i << 2)) + i // 5 end
print(x)
"#,
    },
    Prog {
        name: "cnt_pure_rec",
        small: false,
        src: r#"
local function fib(n) if n < 2 then return n end return fib(n - 1) + fib(n - 2) end
for i = 1, 6 do print(fib(17)) end
local function ack(m, n)
  if m == 0 then return n + 1 end
  if n == 0 then return ack(m - 1, 1) end
  return ack(m - 1, ack(m, n - 1))
end
for i = 1, 40 do ack(2, 9) end
print(ack(2, 9))
"#,
    },
    Prog {
        name: "cnt_escape_simd",
        small: false,
        src: r#"
local out = {}
local function render(N, delta, ci0)        -- (the constant offset of `Cr` is part of the matched shape)
    local bits, nbits = 0, 0
    for y = 0, N - 1 do
        local Ci = y * delta + ci0
        for x = 0, N - 1 do
            local Cr = x * delta - 1.5
            local bit = 0x1
            local Zr, Zi, Zr2, Zi2 = 0.0, 0.0, 0.0, 0.0
            for _ = 1, 50 do
                Zi = 2.0 * Zr * Zi + Ci
                Zr = Zr2 - Zi2 + Cr
                Zi2 = Zi * Zi
                Zr2 = Zr * Zr
                if Zi2 + Zr2 > 4.0 then
                    bit = 0x0
                    break
                end
            end
            bits = (bits << 1) | bit
            nbits = nbits + 1
            if nbits == 8 then
                out[#out + 1] = bits
                bits, nbits = 0, 0
            end
        end
        if nbits > 0 then
            out[#out + 1] = bits << (8 - nbits)
            bits, nbits = 0, 0
        end
    end
end
render(48, 2.0 / 48, -1.0)    -- the set: lanes escape at all depths
render(24, 0.0001, 3.0)       -- every lane escapes in the first iteration
render(24, 0.0001, 0.6)       -- lanes of both groups escape together, later
render(24, 0.0001, 0.0)       -- no lane escapes
local h = 0
for i = 1, #out do h = (h * 31 + out[i]) % 1000000007 end
print(#out, h)
"#,
    },
];

/// The count identity of the native paths of [`CNT_PROGS`], and of the programs that found them: a fast subset of
/// [`instruction_count_identity`] (`scripts/gate-light.sh` runs it).
#[cfg(feature = "t15_oracle")]
#[test]
fn native_paths_keep_the_count_identity() {
    let names = [
        "cnt_pure_loop",
        "cnt_pure_rec",
        "cnt_escape_simd",
        "rec_fib",
        "fnroot_fib",
        "q_phi_inplace",
        "for_step_guard",
    ];
    let mut jobs = Vec::new();
    for p in names {
        for b in [None, Some(3), Some(17), Some(200)] {
            for t in ["always", "on2", "on"] {
                let mut j = Job::new(p, t);
                j.budget = b;
                j.ident = true;
                jobs.push(j);
            }
        }
    }
    let n = jobs.len();
    let res = run_all(jobs);
    let bad: Vec<String> = res
        .iter()
        .filter_map(|(j, o)| ident_check(o).err().map(|e| format!("{}: {e}", j.tag())))
        .collect();
    assert!(
        bad.is_empty(),
        "{} of {n} identity failures:\n{}",
        bad.len(),
        bad.join("\n")
    );
}
