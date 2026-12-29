//! BUNDLE-C: cheap per-phase compile-cost accounting (`rdtsc` pairs, a few per trace). The totals are printed with the
//! `RUSTYNAIL_JIT_VERBOSE=1` statistics (`[trace] phases ...`); they are what the compile-diet sub-passes were measured with.

use std::cell::Cell;

pub const NAMES: [&str; NPH] = [
    "rec_step",
    "lockstep",
    "pass_sink",
    "pass_other",
    "ra",
    "exits",
    "asm",
    "x86",
    "install",
    "hash",
    "pipeline",
    "tier1",
    "lazystub",
    "front",
    "pipe_side",
    "res_env",
    "rec_start",
    "rec_t1",
    "v3rec",
    "v3old",
    "v3asm",
    "v3inst",
];
/// Number of phases.
pub const NPH: usize = 22;
pub const REC_STEP: usize = 0;
pub const LOCKSTEP: usize = 1;
pub const PASS_SINK: usize = 2;
pub const PASS_OTHER: usize = 3;
pub const RA: usize = 4;
pub const EXITS: usize = 5;
pub const ASM: usize = 6;
pub const X86: usize = 7;
pub const INSTALL: usize = 8;
pub const HASH: usize = 9;
pub const PIPELINE: usize = 10;
pub const TIER1: usize = 11;
/// S1: assembling and placing the deferred exit stubs (`exit::defer_build`).
pub const LAZYSTUB: usize = 12;
/// Section 80.0: the passes before register allocation (`pipeline_front`: sinking, the root passes or the side subset, forwarding, presizing).
pub const FRONT: usize = 13;
/// Section 80.0: the pipeline of side traces alone (a subset of `PIPELINE`).
pub const PIPE_SIDE: usize = 14;
/// Section 80.0: the label tables and the environment between the exits and the assembler (`Res`, cells, counters, `AsmEnv`).
pub const RES_ENV: usize = 15;
/// Section 111B-R: arming a recording (`driver_start` / `driver_start_side`: the configuration, `record::arm`, the `Rec`), per recording.
pub const REC_START: usize = 16;
/// Section 111B-R: the tier-1 compiles a recorder step started (the dependency edge of an inlined callee compiles its prototype): a part of
/// both `rec_step` and `tier1`.
pub const REC_T1: usize = 17;
/// Section 126V: the v2 recorder's steps (shadow and on modes).
pub const V2REC: usize = 18;
/// Section 130V: the old recorder's steps on the steps the shadow v2 recorder also recorded (the same-step comparison).
pub const V2OLD: usize = 19;
/// Section 140I: the v3 back end of a primary v3 compile (`tr3::asm::Asm::assemble_trace`), a part of `pipeline`.
pub const V3ASM: usize = 20;
/// Section 140I: counters, cells, placing and registering a primary v3 trace and its exit metadata, a part of `pipeline`.
pub const V3INST: usize = 21;

thread_local! {
    static ACC: [Cell<u64>; NPH] = const { [const { Cell::new(0) }; NPH] };
    static CALLS: [Cell<u64>; NPH] = const { [const { Cell::new(0) }; NPH] };
    /// Section 80.0: the thread's user-mode instruction counter (`perf_event_open`); -2 = not opened yet, -1 = failed.
    static CTR_FD: Cell<i32> = const { Cell::new(-2) };
    static MAXPIPE: Cell<u64> = const { Cell::new(0) };
    /// Section 112: allocation events (`rn_core::carena::alloc_events`) per phase, counter mode only.
    static ALLOCS: [Cell<u64>; NPH] = const { [const { Cell::new(0) }; NPH] };
    /// Section 112: the allocation count at the last timer reads, keyed by the timer value (the counter value is unique per read).
    static AMARK: [Cell<(u64, u64)>; 64] = const { [const { Cell::new((0, 0)) }; 64] };
    static AMARK_AT: Cell<usize> = const { Cell::new(0) };
}

/// Section 112: remembers the allocation count of the timer read `t` (counter mode).
#[inline(never)]
fn amark(t: u64) {
    let k = AMARK_AT.with(|c| {
        let k = c.get();
        c.set((k + 1) & 63);
        k
    });
    AMARK.with(|a| a[k].set((t, rn_core::carena::alloc_events() as u64)));
}

/// Section 112: the allocation events since the timer read `t0`, if that read is still remembered.
fn asince(t0: u64) -> Option<u64> {
    let now = rn_core::carena::alloc_events() as u64;
    AMARK.with(|a| {
        a.iter()
            .map(Cell::get)
            .find(|e| e.0 == t0)
            .map(|e| now - e.1)
    })
}

/// Section 112: fine-grained probes inside the phases (counter mode with `RUSTYNAIL_JIT_PROBES=1` only): instructions and calls per probe,
/// split by root / side pipeline. A probe costs one counter read (a `read` system call: about 40 user instructions), which the phase around
/// it includes: the phase totals of a run with probes are larger than without.
pub const NPROBE: usize = 54;
/// The names of the probes (index = probe number).
pub const PROBE_NAMES: [&str; NPROBE] = [
    "f.sink",
    "f.entry_checks",
    "f.fwd",
    "f.rest",
    "ra.fusion",
    "ra.homes",
    "ra.prescan",
    "ra.setup",
    "ra.ends",
    "ra.process",
    "ra.emit",
    "ra.rev",
    "ra.finish",
    "ra.old",
    "ex.sites",
    "ex.ents",
    "ex.heads",
    "ex.src",
    "ex.descs",
    "mid.cells",
    "mid.dlink",
    "asm.tables",
    "asm.entry",
    "asm.body",
    "asm.tail",
    "asm.entries",
    "asm.stubs",
    "asm.finish",
    "x86.emit",
    "x86.head",
    "post.sites",
    "post.install",
    "f.root_passes",
    "env.res",
    "env.rest",
    "ra.alloc",
    "rec.pre",
    "rec.one",
    "rec.post",
    "rec.close",
    "t1.pre",
    "t1.land",
    "t1.lower",
    "t1.emit",
    "w.ins",
    "w.snaps",
    "w.resolve",
    "w.fill",
    "rec.snap",
    "rec.take",
    "s.rb_pre",
    "s.rb_ins",
    "s.rb_snaps",
    "t1.relax",
];
thread_local! {
    static PROBE: [Cell<(u64, u64)>; NPROBE] = const { [const { Cell::new((0, 0)) }; NPROBE] };
    static PROBE_ROOT: [Cell<(u64, u64)>; NPROBE] = const { [const { Cell::new((0, 0)) }; NPROBE] };
    /// Section 126V: the recorder's `record_one` per opcode (instructions, calls), probes mode only.
    static PROBE_OP: [Cell<(u64, u64)>; 192] = const { [const { Cell::new((0, 0)) }; 192] };
}

/// Section 126V: books the instructions since `t0` under opcode `op` (the per-opcode table of the recorder) and returns a new start.
#[inline(always)]
pub fn p_op(op: u8, t0: u64) -> u64 {
    if t0 == 0 {
        return 0;
    }
    let t = ctr_read();
    let d = t.wrapping_sub(t0);
    PROBE_OP.with(|a| {
        let c = &a[usize::from(op).min(191)];
        c.set((c.get().0 + d, c.get().1 + 1));
    });
    ctr_read()
}

/// Section 126V: the accumulated value and the call count of phase `k` on this thread (0 when the thread-locals are gone).
pub fn totals(k: usize) -> (u64, u64) {
    let a = ACC.try_with(|a| a[k].get()).unwrap_or(0);
    let c = CALLS.try_with(|c| c[k].get()).unwrap_or(0);
    (a, c)
}

/// Section 112: are the probes on?
#[inline(always)]
pub fn probes() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        ctr_mode() && std::env::var_os("RUSTYNAIL_JIT_PROBES").is_some_and(|v| v == "1")
    })
}

/// Section 112: a probe's start (0 when the probes are off).
#[inline(always)]
pub fn p0() -> u64 {
    if probes() {
        ctr_read()
    } else {
        0
    }
}

/// Section 112: books the instructions since `t0` under probe `k` and returns a new start (consecutive probes chain with one read each).
#[inline(always)]
pub fn p1(k: usize, t0: u64) -> u64 {
    if t0 == 0 {
        return 0;
    }
    p1_slow(k, t0)
}

#[inline(never)]
fn p1_slow(k: usize, t0: u64) -> u64 {
    let t = ctr_read();
    let d = t.wrapping_sub(t0);
    let f = |a: &[Cell<(u64, u64)>; NPROBE]| a[k].set((a[k].get().0 + d, a[k].get().1 + 1));
    if ROOT.with(Cell::get) {
        PROBE_ROOT.with(f);
    } else {
        PROBE.with(f);
    }
    ctr_read()
}

/// Section 43.2 (T2b): the timers run only when the statistics that print them are on (`RUSTYNAIL_JIT_VERBOSE >= 1`, [`super::diag::enabled`]):
/// four `rdtsc` per recorded bytecode were about 100 cycles of the recorder's ~1000 per step. A timer read while they are off is `0`, and
/// [`add`] ignores it.
#[inline(always)]
pub fn now() -> u64 {
    if ctr_mode() {
        let t = ctr_read();
        amark(t);
        return t;
    }
    if !super::diag::enabled() && !super::costlog::timers() {
        return 0;
    }
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    // SAFETY: rdtsc has no preconditions.
    unsafe {
        core::arch::x86_64::_rdtsc()
    }
    // (Miri cannot call the intrinsic: the compile-cost phases read 0 there)
    #[cfg(any(not(target_arch = "x86_64"), miri))]
    0
}

#[inline(always)]
pub fn add(ph: usize, t0: u64) {
    if t0 == 0 {
        return;
    }
    let d = if ctr_mode() {
        // (no new mark: the read that ends a phase starts none)
        if let Some(n) = asince(t0) {
            ALLOCS.with(|a| a[ph].set(a[ph].get() + n));
        }
        ctr_read().wrapping_sub(t0)
    } else {
        now().wrapping_sub(t0)
    };
    ACC.with(|a| a[ph].set(a[ph].get() + d));
    CALLS.with(|a| a[ph].set(a[ph].get() + 1));
    if ROOT.with(Cell::get) {
        ACC_ROOT.with(|a| a[ph].set(a[ph].get() + d));
    }
    if ph == PIPELINE {
        MAXPIPE.with(|m| m.set(m.get().max(d)));
    }
    if ph == REC_STEP {
        REC_CUR.with(|c| c.set((c.get().0 + d, c.get().1 + 1)));
    }
    if ph == TIER1 && IN_REC.with(Cell::get) {
        ACC.with(|a| a[REC_T1].set(a[REC_T1].get() + d));
        CALLS.with(|a| a[REC_T1].set(a[REC_T1].get() + 1));
    }
}

thread_local! {
    static IN_REC: Cell<bool> = const { Cell::new(false) };
}

/// Section 111B-R: a recorder step begins / ended on this thread (the tier-1 compiles in between are booked under [`REC_T1`] too).
#[inline]
pub fn in_rec(on: bool) {
    IN_REC.with(|c| c.set(on));
}

thread_local! {
    /// Section 104.0: the recorder instructions (and steps) of the recording running now, and per end reason the totals (`None` = closed).
    static REC_CUR: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// (a process static: a thread-local with a destructor is gone when the `atexit` report runs)
#[allow(clippy::type_complexity)]
static REC_ENDS: std::sync::Mutex<Vec<(&'static str, bool, u64, u64, u64)>> =
    std::sync::Mutex::new(Vec::new());

/// Section 104.0: the recording running now ended (`why`: its abort reason, `"closed"` when it closed); its recorder instructions are booked
/// under the reason (counter mode only; read by the `[trace] rec ends` line of [`report`]).
pub fn rec_end(why: &'static str, side: bool) -> (u64, u64) {
    let (ins, steps) = REC_CUR.with(|c| c.replace((0, 0)));
    if !CTR_MODE.get().copied().unwrap_or(false) {
        return (ins, steps);
    }
    {
        let mut v = REC_ENDS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = v.iter_mut().find(|e| e.0 == why && e.1 == side) {
            e.2 += ins;
            e.3 += steps;
            e.4 += 1;
        } else {
            v.push((why, side, ins, steps, 1));
        }
    }
    (ins, steps)
}

/// Section 104.0: discard the counts of a recording that is about to start (a stale remainder of a recording ended by a path that does not call
/// [`rec_end`]).
pub fn rec_begin() {
    REC_CUR.with(|c| c.set((0, 0)));
}

/// Section 80.0 (`RUSTYNAIL_JIT_PHASECTR=1`): the phase timers count user-mode instructions of the thread (a `perf_event_open` counter read with
/// `read`, a few dozen user instructions per read) instead of TSC ticks, independently of `RUSTYNAIL_JIT_VERBOSE`; the totals are printed at exit
/// (`[trace] phases (Minstr/calls): ...`). Deterministic at a fixed seed: `scripts/compile-cost.sh` reads them.
static CTR_MODE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[inline(always)]
fn ctr_mode() -> bool {
    *CTR_MODE.get_or_init(|| {
        let on = std::env::var_os("RUSTYNAIL_JIT_PHASECTR").is_some_and(|v| v == "1");
        if on {
            extern "C" fn at_exit() {
                eprintln!("{}", report());
            }
            // SAFETY: registers a plain `extern "C"` function without captured state.
            unsafe { libc::atexit(at_exit) };
        }
        on
    })
}

#[cold]
fn ctr_open() -> i32 {
    #[cfg(all(target_os = "linux", not(miri)))]
    {
        // struct perf_event_attr (112 bytes, PERF_ATTR_SIZE_VER5): type HARDWARE (0), size, config INSTRUCTIONS (1), flags exclude_kernel
        // (bit 5) and exclude_hv (bit 6)
        let mut attr = [0u8; 112];
        attr[4..8].copy_from_slice(&112u32.to_ne_bytes());
        attr[8..16].copy_from_slice(&1u64.to_ne_bytes());
        let flags: u64 = (1 << 5) | (1 << 6);
        attr[40..48].copy_from_slice(&flags.to_ne_bytes());
        // SAFETY: the syscall reads `attr` (the 112 bytes it is told) and returns a descriptor or -1.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_perf_event_open,
                attr.as_ptr(),
                0 as libc::pid_t,
                -1 as libc::c_int,
                -1 as libc::c_int,
                0 as libc::c_ulong,
            )
        };
        fd as i32
    }
    #[cfg(not(all(target_os = "linux", not(miri))))]
    -1
}

#[inline(always)]
fn ctr_read() -> u64 {
    let mut fd = CTR_FD.with(Cell::get);
    if fd == -2 {
        fd = ctr_open();
        CTR_FD.with(|c| c.set(fd));
    }
    if fd < 0 {
        return 0;
    }
    let mut v: u64 = 0;
    // SAFETY: reads 8 bytes into `v` from this thread's open counter descriptor.
    let n = unsafe { libc::read(fd, (&raw mut v).cast(), 8) };
    if n != 8 {
        return 0;
    }
    v | 1
}

pub fn report() -> String {
    let unit = if CTR_MODE.get().copied().unwrap_or(false) {
        "Minstr"
    } else {
        "Mtsc"
    };
    let mut o = format!("[trace] phases ({unit}/calls):");
    let sizes = format!(
        " sizes ins {} snaps {} snapents {} ops {} bytes {} stubops {} sharedops {} snapsame {} snapdup {} sidesame {} sideents {}",
        SIZES.with(|s| s[0].get()),
        SIZES.with(|s| s[1].get()),
        SIZES.with(|s| s[2].get()),
        SIZES.with(|s| s[3].get()),
        SIZES.with(|s| s[4].get()),
        SIZES.with(|s| s[5].get()),
        SIZES.with(|s| s[6].get()),
        SIZES.with(|s| s[7].get()),
        SIZES.with(|s| s[8].get()),
        SIZES.with(|s| s[9].get()),
        SIZES.with(|s| s[10].get())
    );
    ACC.with(|a| {
        CALLS.with(|c| {
            for i in 0..NAMES.len() {
                o += &format!(
                    " {} {:.2}/{}",
                    NAMES[i],
                    a[i].get() as f64 / 1e6,
                    c[i].get()
                );
            }
        })
    });
    o += &format!(" max_pipeline {}", MAXPIPE.with(|m| m.get()));
    o += &sizes;
    if probes() {
        for (name, root) in [("side", false), ("root", true)] {
            o += &format!("\n[trace] probes {name} (kinstr/calls):");
            let f = |a: &[Cell<(u64, u64)>; NPROBE]| {
                let mut s = String::new();
                for i in 0..NPROBE {
                    let (d, n) = a[i].get();
                    if n != 0 {
                        s += &format!(" {} {:.0}/{}", PROBE_NAMES[i], d as f64 / 1e3, n);
                    }
                }
                s
            };
            o += &if root {
                PROBE_ROOT.with(f)
            } else {
                PROBE.with(f)
            };
        }
        o += "\n[trace] probes rec.op (kinstr/calls):";
        PROBE_OP.with(|a| {
            let mut v: Vec<(u64, u64, usize)> = (0..192)
                .map(|i| (a[i].get().0, a[i].get().1, i))
                .filter(|x| x.1 != 0)
                .collect();
            v.sort_unstable_by_key(|x| std::cmp::Reverse(x.0));
            for (d, n, i) in v {
                let name = if i >= 128 {
                    format!("k{i}")
                } else {
                    rn_core::instruction::opcode_from_u8(i as u8)
                        .map_or_else(|| format!("op{i}"), |o| format!("{o:?}"))
                };
                o += &format!(" {name} {:.0}/{n}", d as f64 / 1e3);
            }
        });
    }
    if CTR_MODE.get().copied().unwrap_or(false) {
        o += "\n[trace] phase allocations (events):";
        ALLOCS.with(|a| {
            for i in 0..NAMES.len() {
                o += &format!(" {} {}", NAMES[i], a[i].get());
            }
        });
    }
    o += "\n[trace] rec ends (reason root|side Minstr/steps/n):";
    {
        let mut v = REC_ENDS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        v.sort_by_key(|e| std::cmp::Reverse(e.2));
        for (why, side, ins, steps, n) in v {
            o += &format!(
                " {why}:{} {:.2}/{steps}/{n}",
                if side { "s" } else { "r" },
                ins as f64 / 1e6
            );
        }
    }
    {
        let l = |i: usize| super::exit::LAZY_STATS[i].load(std::sync::atomic::Ordering::Relaxed);
        o += &format!(
            "\n[trace] lazy exits: {} of {} built with the trace, {} later, source {} B, heads + descriptions {} B",
            l(0),
            l(1),
            l(3),
            l(2),
            l(4)
        );
    }
    {
        let l = |i: usize| super::opt_loop::INPLACE[i].load(std::sync::atomic::Ordering::Relaxed);
        let r = |i: usize| super::opt_mem::RFWD_STATS[i].load(std::sync::atomic::Ordering::Relaxed);
        o += &format!(
            "\n[trace] record-time forwarding: {} recordings, {} loads from stores, {} loads merged, {} self stores, {} hstore checks, {} header loads; {} side / stitched traces, {} swept",
            r(0),
            r(1),
            r(2),
            r(3),
            r(4),
            r(5),
            l(0),
            l(1)
        );
        let p = |i: usize| super::opt_loop::PEEL_T[i].load(std::sync::atomic::Ordering::Relaxed);
        o += &format!(
            "\n[trace] loop pass (k units): {} loops, set-up {} pre-roll {} body {} phis+relayout {} cleanup {} check {}",
            p(6),
            p(0) / 1000,
            p(1) / 1000,
            p(2) / 1000,
            p(3) / 1000,
            p(4) / 1000,
            p(5) / 1000
        );
        let q = |i: usize| super::opt_loop::PEEL_AB[i].load(std::sync::atomic::Ordering::Relaxed);
        o += &format!(
            "\n[trace] peel retries (section 197BF): pre-rolls shared {} stopped early {} verified {} contradicted {} retried ok {}",
            q(0),
            q(1),
            q(2),
            q(3),
            q(4)
        );
    }
    {
        let k = |i: usize| super::sink::SINK_T[i].load(std::sync::atomic::Ordering::Relaxed);
        o += &format!(
            "\n[trace] sink (k units): trial copies {}/{} analysis {}/{} rebuild {}/{}",
            k(0) / 1000,
            k(3),
            k(2) / 1000,
            k(5),
            k(1) / 1000,
            k(4)
        );
    }
    o += "\n[trace] root phases (Minstr):";
    ACC_ROOT.with(|a| {
        for i in 0..NAMES.len() {
            o += &format!(" {} {:.2}", NAMES[i], a[i].get() as f64 / 1e6);
        }
    });
    let v3 = crate::tr3::rec::report();
    if !v3.is_empty() {
        o += "\n[trace]";
        o += &v3;
    }
    o
}

thread_local! {
    /// Section 80.5: a root trace's pipeline is running (its phases are added to `ACC_ROOT` too).
    static ROOT: Cell<bool> = const { Cell::new(false) };
    static ACC_ROOT: [Cell<u64>; NPH] = const { [const { Cell::new(0) }; NPH] };
}

/// Section 80.5: marks the pipeline running on this thread as a root trace's (`true`) or not.
pub fn set_root(on: bool) {
    ROOT.with(|c| c.set(on));
}

/// Section 80.0: sizes summed over the compiles (0 IR instructions, 1 snapshots, 2 snapshot entries, 3 micro-ops, 4 code bytes); counted only while
/// the timers run.
pub const SZ_INS: usize = 0;
pub const SZ_SNAPS: usize = 1;
pub const SZ_SNAPENTS: usize = 2;
pub const SZ_OPS: usize = 3;
pub const SZ_BYTES: usize = 4;
/// Micro-ops of the stubs and cold tails (`Cx::stubs_and_tail`).
pub const SZ_STUBOPS: usize = 5;
/// Micro-ops of the embedded shared exit routine.
pub const SZ_SHAREDOPS: usize = 6;
/// Section 80.5: snapshot entries that the previous snapshot holds too (same slot, ref and flags).
pub const SZ_SNAPSAME: usize = 7;
/// Section 80.5: snapshots whose entries and frames are those of the previous snapshot.
pub const SZ_SNAPDUP: usize = 8;
/// Section 80.5: the same two counts for side traces only (entries, all entries).
pub const SZ_SIDESAME: usize = 9;
pub const SZ_SIDEENTS: usize = 10;
const NSZ: usize = 11;

thread_local! {
    static SIZES: [Cell<u64>; NSZ] = const { [const { Cell::new(0) }; NSZ] };
}

/// Section 85.0: the accumulated value of phase `ph` (counter mode: instructions) and of size counter `k`, for the per-pipeline log
/// (`RUSTYNAIL_JIT_PIPELOG=1`).
pub fn acc(ph: usize) -> u64 {
    ACC.with(|a| a[ph].get())
}

/// See [`acc`].
pub fn size_acc(k: usize) -> u64 {
    SIZES.with(|s| s[k].get())
}

/// Section 85.0: `RUSTYNAIL_JIT_PIPELOG=1` (with the counter mode) prints one line per pipeline: its phase instructions and sizes.
pub fn pipelog() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        ctr_mode() && std::env::var_os("RUSTYNAIL_JIT_PIPELOG").is_some_and(|v| v == "1")
    })
}

/// Adds `n` to size counter `k` (only in the counter mode `RUSTYNAIL_JIT_PHASECTR=1`).
#[inline(always)]
pub fn size(k: usize, n: usize) {
    if CTR_MODE.get().copied().unwrap_or(false) {
        SIZES.with(|s| s[k].set(s[k].get() + n as u64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Section 43.2 (T2b): a timer that was read while the statistics were off (`0`) is not added.
    #[test]
    fn a_zero_timer_is_ignored() {
        let (a, c) = (ACC.with(|a| a[RA].get()), CALLS.with(|c| c[RA].get()));
        add(RA, 0);
        assert_eq!(ACC.with(|a| a[RA].get()), a);
        assert_eq!(CALLS.with(|c| c[RA].get()), c);
    }
}
