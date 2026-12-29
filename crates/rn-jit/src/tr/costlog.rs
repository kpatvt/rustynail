//! Section 192BA (Phase 0 tooling of the compile-cost work): the trace manifest and the per-trace cost log.
//!
//! Both exist only in a build with the `jit-knobs` feature (the shipped build has the stub half of this file: constants the optimiser folds) and
//! are switched on by an environment variable read once:
//!
//! * `RUSTYNAIL_JIT_MANIFEST=<path>`: one line per INSTALLED trace, appended to `<path>`, in installation order (see [`on_install`]).
//! * `RUSTYNAIL_JIT_COSTLOG=<path>`: one CSV line per recording that ended (installed, failed in the pipeline, aborted or dropped), with the sizes
//!   after each stage and the cost of each phase (see [`COLS`]). The unit of the cost columns is TSC cycles, or user instructions with
//!   `RUSTYNAIL_JIT_PHASECTR=1` (the header line says which). The phase timers run while the cost log is on ([`timers`]).
//! * `RUSTYNAIL_JIT_TRACE_LIMITS=compilerep=K` (the warm-versus-cold experiment, [`reps`]): after a trace's back end ran, the allocator +
//!   assembler + encoder run K more times on the same inputs into scratch values that are dropped; their cost goes to the `w1_*` (first repeat)
//!   and `wk_*` (last repeat) columns of the cost log.
//!
//! Section 194BC: the repeats run INSIDE the pipeline timer, so the `pipeline` column is written WITHOUT them (`pipeline` = measured pipeline
//! minus `rep_tot`, the whole repeat block); `rep_tot` is the repeat cost in its own column. Rows with `reps > 0` must not be fitted
//! (`scripts/jit-costfit.py` refuses them); the cold/warm ratio of those rows is an upper bound on the cost of cold caches: the repeats replay an
//! identical branch history, so the predictors memorise it.
//!
//! Nothing here changes what the compiler decides: the hooks only read.

#[cfg(feature = "jit-knobs")]
pub use imp::*;
#[cfg(not(feature = "jit-knobs"))]
pub use stub::*;

#[cfg(not(feature = "jit-knobs"))]
mod stub {
    //! The shipped build: every hook is a constant or an empty inline function.
    #[inline(always)]
    pub fn timers() -> bool {
        false
    }
}

#[cfg(feature = "jit-knobs")]
mod imp {
    use super::super::phase;
    use std::io::Write as _;
    use std::sync::{Mutex, OnceLock};

    struct Out {
        manifest: Option<Mutex<std::fs::File>>,
        cost: Option<Mutex<std::fs::File>>,
        /// TSC at the first use of the tools (about the start of the run).
        t0: u64,
    }

    fn out() -> &'static Out {
        static O: OnceLock<Out> = OnceLock::new();
        O.get_or_init(|| {
            let open = |var: &str| {
                std::env::var_os(var)
                    .filter(|p| !p.is_empty())
                    .and_then(|p| {
                        std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(p)
                            .ok()
                            .map(Mutex::new)
                    })
            };
            let o = Out {
                manifest: open("RUSTYNAIL_JIT_MANIFEST"),
                cost: open("RUSTYNAIL_JIT_COSTLOG"),
                t0: tsc(),
            };
            if let Some(c) = &o.cost {
                let unit = if std::env::var_os("RUSTYNAIL_JIT_PHASECTR").is_some_and(|v| v == "1") {
                    "instr"
                } else {
                    "cycles"
                };
                let mut f = c.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(f, "# costlog unit={unit}");
                let _ = writeln!(f, "{}", COLS.join(","));
            }
            if o.manifest.is_some() || o.cost.is_some() {
                extern "C" fn at_exit() {
                    finish();
                }
                // SAFETY: registers a plain `extern "C"` function without captured state.
                unsafe { libc::atexit(at_exit) };
            }
            o
        })
    }

    /// Do the phase timers run for the cost log? (Read by `phase::now`.)
    #[inline(always)]
    pub fn timers() -> bool {
        out().cost.is_some()
    }

    /// Is the manifest on?
    #[inline(always)]
    pub fn manifest_on() -> bool {
        out().manifest.is_some()
    }

    /// Is either tool on (the hooks do nothing otherwise)?
    #[inline(always)]
    pub fn on() -> bool {
        let o = out();
        o.manifest.is_some() || o.cost.is_some()
    }

    /// The columns of the cost log.
    pub const COLS: [&str; 45] = [
        "no",
        "seq",
        "kind",
        "status",
        "line",
        "pc",
        "rec_steps",
        "rec",
        "ir_rec",
        "ir_opt",
        "ir_final",
        "snaps_rec",
        "snaps",
        "snapents",
        "exits",
        "stubs",
        "code",
        "front",
        "res_env",
        "ra",
        "exits_ph",
        "asm",
        "x86",
        "hash",
        "install",
        "pipeline",
        "tier1",
        "flt_rec",
        "flt_pipe",
        "w1_ra",
        "w1_asm",
        "w1_x86",
        "wk_ra",
        "wk_asm",
        "wk_x86",
        "reps",
        "tsc_rec_end",
        "tsc_inst",
        "rep_tot",
        "man_tot",
        "sh_ok",
        "sh_cost",
        "sh_bytes",
        "sh_stubs",
        "sh_why",
    ];

    #[derive(Default, Clone)]
    struct Cur {
        no: u32,
        kind: &'static str,
        status: String,
        line: i32,
        pc: u32,
        rec_steps: u64,
        rec: u64,
        ir_rec: usize,
        ir_opt: usize,
        ir_final: usize,
        snaps_rec: usize,
        snaps: usize,
        snapents: usize,
        exits: usize,
        stubs: usize,
        code: usize,
        shape: u64,
        flt_rec: u64,
        flt_pipe0: u64,
        flt_pipe: u64,
        ph0: [u64; phase::NPH],
        ph: [u64; phase::NPH],
        w1: [u64; 3],
        wk: [u64; 3],
        reps: u32,
        rep_tot: u64,
        /// Section 219CB: the shadow back end (`shadow.rs`): covered (0 not run, 1 covered, 2 refused), its cost, its bytes, its stubs, the refusal.
        sh: [u64; 4],
        sh_why: String,
        /// Section 195BD: the cost of the manifest's work done inside the install window / elsewhere inside the pipeline window (both come out of
        /// `pipeline`, the first also out of `install`); the code copy and parent the manifest line is made from after the pipeline ended.
        man_inst: u64,
        man_pipe: u64,
        man_code: Vec<u8>,
        man_parent: Option<u32>,
        seq: u32,
        tsc_rec_end: u64,
        tsc_inst: u64,
        pending: bool,
    }

    /// (a process static: a thread-local with a destructor is gone when the `atexit` hook runs)
    fn cur() -> std::sync::MutexGuard<'static, Cur> {
        static CUR: OnceLock<Mutex<Cur>> = OnceLock::new();
        CUR.get_or_init(|| Mutex::new(Cur::default()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    thread_local! {
        static FLT0: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        static SEQ: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    fn minflt() -> u64 {
        // SAFETY: `getrusage` fills the zeroed struct it is given.
        unsafe {
            let mut ru: libc::rusage = std::mem::zeroed();
            if libc::getrusage(libc::RUSAGE_THREAD, &mut ru) == 0 {
                ru.ru_minflt as u64
            } else {
                0
            }
        }
    }

    fn tsc() -> u64 {
        // SAFETY: rdtsc has no preconditions.
        unsafe { core::arch::x86_64::_rdtsc() }
    }

    /// FNV-1a 64 over bytes (the manifest's code hash).
    fn fnv(b: &[u8]) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &x in b {
            h ^= u64::from(x);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    /// The manifest's normalised code hash: [`fnv`] of the code with every `movabs reg, imm64` (REX.W `B8+r`) whose operand looks like a user-space
    /// address (`0x10000 <= v < 2^47`) zeroed. Those are the absolute addresses of the trace's cells and counters, which shift when the heap layout
    /// shifts (another allocation pattern in the process; address-space randomisation). The other address-dependent bytes (rel32 to the runtime's
    /// helpers) are fixed without randomisation, so run under `setarch -R`.
    fn nfnv(code: &[u8]) -> u64 {
        let mut v = code.to_vec();
        let mut i = 0;
        while i + 10 <= v.len() {
            if (v[i] == 0x48 || v[i] == 0x49) && (0xb8..=0xbf).contains(&v[i + 1]) {
                let mut b = [0u8; 8];
                b.copy_from_slice(&v[i + 2..i + 10]);
                let x = u64::from_le_bytes(b);
                if (0x1_0000..1 << 47).contains(&x) {
                    v[i + 2..i + 10].fill(0);
                    i += 10;
                    continue;
                }
            }
            i += 1;
        }
        fnv(&v)
    }

    static REPK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    /// `compilerep` knob value (see the module doc); 0 when off.
    pub fn reps(k: u32) -> u32 {
        if on() {
            REPK.fetch_max(k, std::sync::atomic::Ordering::Relaxed);
            k
        } else {
            0
        }
    }

    /// A recording is armed (`phase::rec_begin`): remembers the fault counter; a pending ended recording that no pipeline took is written as dropped.
    pub fn rec_start() {
        if !on() {
            return;
        }
        flush_pending("dropped");
        FLT0.with(|f| f.set(minflt()));
    }

    fn flush_pending(why: &str) {
        let c = {
            let mut c = cur();
            if c.pending {
                c.pending = false;
                c.status = why.to_string();
                Some(c.clone())
            } else {
                None
            }
        };
        if let Some(c) = c {
            write_cost(&c);
        }
    }

    /// A recording ended (`finish_outcome`): `why` is its abort reason or `closed`; `cost` and `steps` are the recorder's phase value and recorded steps.
    pub fn rec_done(no: u32, side: bool, why: &str, cost: u64, steps: u64, line: i32, pc: u32) {
        if !on() {
            return;
        }
        flush_pending("dropped");
        let flt = minflt().wrapping_sub(FLT0.with(std::cell::Cell::get));
        let c = Cur {
            no,
            kind: if side { "side" } else { "root" },
            status: if why == "closed" {
                String::new()
            } else {
                format!("abort:{why}")
            },
            line,
            pc,
            rec_steps: steps,
            rec: cost,
            flt_rec: flt,
            tsc_rec_end: tsc(),
            pending: true,
            ..Cur::default()
        };
        if why == "closed" {
            *cur() = c;
        } else {
            write_cost(&c);
        }
    }

    /// The pipeline of the pending recording starts: sizes after the recording, the phase accumulators and the fault counter.
    pub fn pipe_begin(kind: &'static str, ir_rec: usize, snaps_rec: usize) {
        if !on() {
            return;
        }
        {
            let mut c = cur();
            if !c.pending {
                *c = Cur::default();
            }
            c.pending = false;
            c.kind = kind;
            c.ir_rec = ir_rec;
            c.snaps_rec = snaps_rec;
            for (i, v) in c.ph0.iter_mut().enumerate() {
                *v = phase::acc(i);
            }
            c.flt_pipe0 = minflt();
        }
    }

    /// After the front end (the passes before register allocation).
    pub fn note_front(ir: usize, snaps: usize) {
        if !on() {
            return;
        }
        {
            let mut c = cur();
            c.ir_opt = ir;
            c.snaps = snaps;
        }
    }

    /// The final sizes (just before the install).
    #[allow(clippy::too_many_arguments)]
    pub fn note_final(
        ir: usize,
        snaps: usize,
        snapents: usize,
        exits: usize,
        stubs: usize,
        code: usize,
    ) {
        if !on() {
            return;
        }
        {
            let mut c = cur();
            c.ir_final = ir;
            c.snaps = snaps;
            c.snapents = snapents;
            c.exits = exits;
            c.stubs = stubs;
            c.code = code;
        }
    }

    /// Section 195BD: the manifest's shape hash, made by the caller after the install window (inside the pipeline window); `cost` is what it took.
    pub fn note_shape(shape: u64, cost: u64) {
        let mut c = cur();
        c.shape = shape;
        c.man_pipe += cost;
    }

    /// The warm-versus-cold experiment: the (ra, asm, x86) cost of the first and of the last repeat, and the number of repeats.
    pub fn note_reps(w1: [u64; 3], wk: [u64; 3], n: u32, total: u64) {
        {
            let mut c = cur();
            c.rep_tot = total;
            c.w1 = w1;
            c.wk = wk;
            c.reps = n;
        }
    }

    /// Section 219CB: the shadow back end ran on this trace (`ok`: its bytes and stubs; else the refusal text); its cost leaves the pipeline column.
    pub fn note_shadow(cost: u64, res: Result<(usize, usize, String), String>) {
        if !on() {
            return;
        }
        let mut c = cur();
        c.rep_tot += cost;
        match res {
            Ok((bytes, stubs, tag)) => {
                c.sh = [1, cost, bytes as u64, stubs as u64];
                c.sh_why = tag;
            }
            Err(w) => {
                c.sh = [2, cost, 0, 0];
                c.sh_why = w.replace([',', '\n', '"', ' '], "_");
            }
        }
    }

    /// The trace was installed (`cache::install`): the manifest line. `no` is the creation number, `code` the assembled bytes (before placing: their
    /// hash is exact only without address randomisation, see `scripts/jit-manifest.py`).
    #[allow(clippy::too_many_arguments)]
    pub fn on_install(no: u32, line: i32, pc: u32, code: &[u8], side_parent: Option<u32>) {
        if !on() {
            return;
        }
        let seq = SEQ.with(|s| {
            s.set(s.get() + 1);
            s.get()
        });
        let man = manifest_on();
        let t = if man { phase::now() } else { 0 };
        let mut c = cur();
        c.seq = seq;
        c.no = no;
        c.line = line;
        c.pc = pc;
        c.tsc_inst = tsc();
        if man {
            // Section 195BD: only a copy of the code is made here (inside the install window; its cost is booked in `man_tot`); the hashes and the
            // line are made by `write_manifest` after the pipeline timer stopped
            c.man_code = code.to_vec();
            c.man_parent = side_parent;
            if t != 0 {
                c.man_inst += phase::now().wrapping_sub(t);
            }
        }
    }

    /// The manifest line of the installed trace (called from `pipe_end`, outside every timed window).
    fn write_manifest(c: &Cur) {
        let Some(m) = &out().manifest else { return };
        let parent = c
            .man_parent
            .map_or(String::new(), |p| format!(" parent={p}"));
        let mut f = m.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(
            f,
            "seq={} no={} kind={} head=L{}:{}{parent} ir={} snaps={} snapents={} exits={} stubs={} code={} shape={:016x} nhash={:016x} chash={:016x}",
            c.seq,
            c.no,
            c.kind,
            c.line,
            c.pc,
            c.ir_final,
            c.snaps,
            c.snapents,
            c.exits,
            c.stubs,
            c.man_code.len(),
            c.shape,
            nfnv(&c.man_code),
            fnv(&c.man_code)
        );
    }

    /// The pipeline ended (`ok`: installed, else the failure text).
    pub fn pipe_end(res: Result<(), &str>) {
        if !on() {
            return;
        }
        let c = {
            let mut c = cur();
            for i in 0..phase::NPH {
                c.ph[i] = phase::acc(i).wrapping_sub(c.ph0[i]);
            }
            c.flt_pipe = minflt().wrapping_sub(c.flt_pipe0);
            c.status = match res {
                Ok(()) => "inst".to_string(),
                Err(e) => format!("fail:{}", e.replace([',', '\n', '"'], " ")),
            };
            let code = std::mem::take(&mut c.man_code);
            let mut d = c.clone();
            d.man_code = code;
            c.man_inst = 0;
            c.man_pipe = 0;
            d
        };
        if !c.man_code.is_empty() {
            write_manifest(&c);
        }
        write_cost(&c);
    }

    fn write_cost(c: &Cur) {
        let Some(f) = &out().cost else { return };
        let p = &c.ph;
        let mut f = f.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(
            f,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            c.no,
            c.seq,
            c.kind,
            c.status,
            c.line,
            c.pc,
            c.rec_steps,
            c.rec,
            c.ir_rec,
            c.ir_opt,
            c.ir_final,
            c.snaps_rec,
            c.snaps,
            c.snapents,
            c.exits,
            c.stubs,
            c.code,
            p[phase::FRONT],
            p[phase::RES_ENV],
            p[phase::RA],
            p[phase::EXITS],
            p[phase::ASM],
            p[phase::X86],
            p[phase::HASH],
            p[phase::INSTALL].saturating_sub(c.man_inst),
            p[phase::PIPELINE].saturating_sub(c.rep_tot + c.man_inst + c.man_pipe),
            p[phase::TIER1],
            c.flt_rec,
            c.flt_pipe,
            c.w1[0],
            c.w1[1],
            c.w1[2],
            c.wk[0],
            c.wk[1],
            c.wk[2],
            c.reps,
            c.tsc_rec_end,
            c.tsc_inst,
            c.rep_tot,
            c.man_inst + c.man_pipe,
            c.sh[0],
            c.sh[1],
            c.sh[2],
            c.sh[3],
            if c.sh_why.is_empty() { "-" } else { &c.sh_why }
        );
    }

    /// Process exit: a pending recording, the totals of the phases that are not per trace, the clock reads of policy decisions.
    fn finish() {
        flush_pending("dropped");
        let reads = super::super::cache::clock_reads();
        let (ls, lsn) = phase::totals(phase::LAZYSTUB);
        if let Some(m) = &out().manifest {
            let mut f = m.lock().unwrap_or_else(|e| e.into_inner());
            let _ = writeln!(
                f,
                "# end traces={} clock_reads={reads}",
                SEQ.with(std::cell::Cell::get)
            );
        }
        if let Some(c) = &out().cost {
            let mut f = c.lock().unwrap_or_else(|e| e.into_inner());
            let _ = writeln!(
                f,
                "# flags manifest={} compilerep={}",
                u8::from(out().manifest.is_some()),
                REPK.load(std::sync::atomic::Ordering::Relaxed)
            );
            let _ = writeln!(f, "# lazystub total={ls} calls={lsn} clock_reads={reads}");
            // Section 194BC: the run's length in TSC ticks (since the tools started) and its process cpu time, to put the compile cost in proportion.
            // SAFETY: `clock_gettime` fills the zeroed struct it is given.
            let cpu_ns = unsafe {
                let mut ts: libc::timespec = std::mem::zeroed();
                libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts);
                ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
            };
            let _ = writeln!(
                f,
                "# process tsc={} cpu_ns={cpu_ns}",
                tsc().wrapping_sub(out().t0)
            );
        }
    }
}
