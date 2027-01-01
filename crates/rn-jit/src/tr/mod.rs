//! J5: the trace compiler (docs/JIT_TRACE.md). Feature `trace` of `rn-jit`.
//!
//! P0 contents: the frozen shared types. [`ir`] (the SSA IR), the [`ExitArea`] layout (5.6), the [`RecVTable`]
//! interface of the recorder hook (4.2; the rn-core side is P1's), [`TraceOpts`] (the option set of
//! `RUSTYNAIL_JIT_TRACE_OPT`, 9.10) and the mutant name registry ([`mutants`]). Everything else (recorder, passes,
//! register allocation, assembly, runtime, the pipeline driver) is added by later tasks; the driver ("Finish" of 4.2)
//! will live in this file.

pub mod asm;
pub mod cache;
pub mod costlog;
pub mod diag;
pub mod exit;
pub mod fold;
pub mod formlog;
pub mod interp;
pub mod ir;
pub mod mutants;
pub mod opt_loop;
pub mod opt_mem;
pub mod outer_simd;
pub mod phase;
pub mod presize;
pub mod print;
pub mod pure_loop;
pub mod pure_rec;
pub mod ra;
pub mod ra2;
pub mod record;
#[cfg(feature = "jit-knobs")]
pub mod shadow;
pub mod shape;
pub mod sink;
pub mod snap;
mod v3;

/// Allocatable spill slots in the exit area (5.6).
pub const NSPILL: usize = 256;

/// P2-3c: capacity of the per-state double-constant pool.
pub const FPOOL_N: usize = 256;

/// P2-3c: the per-state pool of double constants that traces load with `[r15 + disp]` instead of building them in a register (`movabs; movq`
/// per use). Append-only (a constant is immutable, so a trace that was flushed leaves its entries valid for the next); full: the caller falls
/// back to the register form. It lives behind the exit area in `rt::BudgetHdr`.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct FPool {
    /// Entries in use.
    pub n: u64,
    /// The bit patterns.
    pub bits: [u64; FPOOL_N],
}

impl FPool {
    /// The empty pool.
    pub const fn new() -> FPool {
        FPool {
            n: 0,
            bits: [0; FPOOL_N],
        }
    }

    /// Index of `b` (appended when new), `None` when full.
    pub fn intern(&mut self, b: u64) -> Option<usize> {
        let n = self.n as usize;
        if let Some(k) = self.bits[..n].iter().position(|&x| x == b) {
            return Some(k);
        }
        if n == FPOOL_N {
            return None;
        }
        self.bits[n] = b;
        self.n += 1;
        Some(n)
    }
}

impl Default for FPool {
    fn default() -> FPool {
        FPool::new()
    }
}

/// Per-state exit area (5.6): where generic exit stubs and the shared exit routine leave their state for
/// `jit_tr_exit`, and the spill slots and helper argument words of a running trace (TR2: one activation per state, so
/// one area suffices). It lives in the boxed per-state `JitData`, [`exit_area::FROM_R15`] bytes after the budget word
/// that `r15` points at. Offsets are frozen ([`exit_area`]).
#[repr(C)]
#[derive(Clone, Debug)]
pub struct ExitArea {
    /// Id of the trace that exits (stored by a generic stub, `St B4` immediate).
    pub trace_id: u32,
    /// Number of the exit (snapshot / stub) within the trace.
    pub exitno: u32,
    /// The allocatable general registers `V0..V10` at the exit (`V9` = `rbp`, `V10` = `r14`).
    pub gpr: [u64; 11],
    /// The double registers `X0..X15` (bit patterns).
    pub xmm: [u64; 16],
    /// Spill slots of the register allocator.
    pub spill: [u64; NSPILL],
    /// Argument words of bracketed helper calls (7.5; `CallH` passes only two `u32` immediates).
    pub args: [u64; 4],
    /// BUNDLE-K L1 (`lazyci`): the region root. 0 = no lazy region is active; else the `CallInfo` of the frame at which the
    /// region of natively pushed (lazy) frames starts: every frame at or below it is complete, the frames above it up to the
    /// running one (`r13`) have only `func` and the caller's `savedpc` stored (docs/JIT_TRACE_REF.md "BUNDLE-K").
    pub lazy_root: u64,
    /// S4: nonzero once the zero layout ids filled by the exit handler reached the budget (`TrLimits::shapedemote`): the cold path of an `HSHAPE` then re-checks the
    /// keys of the covered `HREFK`s of a table whose id is 0 instead of leaving through the handler.
    pub shape_nofill: u64,
    /// S4: zero ids filled by the exit handler so far (statistics of the budget).
    pub shape_fills: u64,
    /// E5 (`midfold`, docs/JIT_TRACE.md section 35.4): the receiver (table address) and the closure (address) of the region whose method check
    /// passed last: every frame of a method region shares the receiver of its root (pushes pass their own register 0) and runs the checked closure,
    /// so a root return into a caller with the same receiver and closure needs no lookup. Written by every passing check; meaningful only inside a
    /// region whose start (a checked outer entry) wrote them.
    pub mf_recv: u64,
    pub mf_cl: u64,
    /// Section 52 (`resink`): the replay words: the field values of the sunk tables of the exit a side trace that replays them is entered from (written by
    /// the exit's stub or by the handler, read by the side trace's `XLOAD`s at its start).
    pub rp: [u64; RP_MAX],
}

/// Section 52 (`resink`): most replay words (fields and metatables of the sunk tables of one exit) a side trace can take.
pub const RP_MAX: usize = 16;

/// Byte offsets inside [`ExitArea`] (frozen; asm, exit handler and tests use these, never `offset_of` directly).
pub mod exit_area {
    use super::ExitArea;
    use std::mem::offset_of;

    /// Distance from the budget word (`r15`) to the start of the area. The budget word is an `i32`; the area is
    /// 8-aligned right behind it.
    pub const FROM_R15: i32 = 8;
    /// `trace_id: u32`.
    pub const TRACE_ID: usize = offset_of!(ExitArea, trace_id);
    /// `exitno: u32`.
    pub const EXITNO: usize = offset_of!(ExitArea, exitno);
    /// `gpr: [u64; 11]`.
    pub const GPR: usize = offset_of!(ExitArea, gpr);
    /// `xmm: [u64; 16]`.
    pub const XMM: usize = offset_of!(ExitArea, xmm);
    /// `spill: [u64; NSPILL]`.
    pub const SPILL: usize = offset_of!(ExitArea, spill);
    /// `args: [u64; 4]`.
    pub const ARGS: usize = offset_of!(ExitArea, args);
    /// `lazy_root: u64` (BUNDLE-K L1).
    pub const LAZY_ROOT: usize = offset_of!(ExitArea, lazy_root);
    /// `shape_nofill: u64` (S4).
    pub const SHAPE_NOFILL: usize = offset_of!(ExitArea, shape_nofill);
    /// `mf_recv: u64`, `mf_cl: u64` (E5).
    pub const MF_RECV: usize = offset_of!(ExitArea, mf_recv);
    pub const MF_CL: usize = offset_of!(ExitArea, mf_cl);
    /// `rp: [u64; RP_MAX]` (section 52).
    pub const RP: usize = offset_of!(ExitArea, rp);
    /// Size of the area.
    pub const SIZE: usize = std::mem::size_of::<ExitArea>();
}

impl Default for ExitArea {
    fn default() -> ExitArea {
        ExitArea {
            trace_id: 0,
            exitno: 0,
            gpr: [0; 11],
            xmm: [0; 16],
            spill: [0; NSPILL],
            args: [0; 4],
            lazy_root: 0,
            shape_nofill: 0,
            shape_fills: 0,
            mf_recv: 0,
            mf_cl: 0,
            rp: [0; RP_MAX],
        }
    }
}

/// The recorder hook interface (4.2) and its helper types now live on the rn-core side (P1, feature `jit_trace`,
/// implied by this crate's `trace`): [`RecStep`], [`Abort`] and [`RecVTable`] with the signatures P0 declared.
pub use rn_core::jit_hooks::{Abort, RecStep, RecVTable};

/// The option set of `RUSTYNAIL_JIT_TRACE_OPT` (9.10): pass switches (all on by default) and stress modes (off by
/// default). Frozen here; the effect of each option is implemented by the task that owns the code (10.1) and
/// [`TraceOpts::parse`] is a plain parser that P6 hardens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceOpts {
    /// `-fold`: constant folding (6.1).
    pub fold: bool,
    /// `-cse`: common subexpression elimination (6.2).
    pub cse: bool,
    /// `-loop`: peeling / LICM; off selects the rolled layout of 7.8.
    pub loop_opt: bool,
    /// `-fwd`: store-to-load forwarding (6.6).
    pub fwd: bool,
    /// `-abc`: bounds-check hoisting (6.5).
    pub abc: bool,
    /// `-sink`: allocation sinking, the GC-observable kill switch (6.8, TR26e).
    pub sink: bool,
    /// `-relaxstr` (N5): checked string loads whose value no consumer needs the short / long variant of guard "some string".
    pub relaxstr: bool,
    /// `+randra=SEED`: random register eviction and refusal.
    pub randra: Option<u64>,
    /// `+exitstorm=N`: every guard fails every N-th execution.
    pub exitstorm: Option<u32>,
    /// `+verify`: runtime assertions (TR2, stack pointer, exit consistency).
    pub verify: bool,
    /// `+emurun`: run every installed trace in the emulator as well.
    pub emurun: bool,
    /// `+emuverify`: compare emulator and native state at each entry.
    pub emuverify: bool,
    /// `+tracemove`: move the stack right before every trace entry (a stack above 32K slots: every `cap / 32K`-th entry, section 98.3).
    pub tracemove: bool,
    /// `+membudget` (PI): keep the budget in the budget word (the memory form of 7.7) instead of in
    /// [`ra::BUDGET_GPR`].
    pub membudget: bool,
    /// `+wb` (S0, TR3b): the slots of the iteration that the next one does not read are stored at the end of the pre-roll and of
    /// the body instead of being carried by PHIs. Off by default (experiment X11).
    pub wb: bool,
    /// `-nestrule`: no nest rule (TR19b(a)): a nest whose outer head is blacklisted keeps its inner traces.
    pub nestrule: bool,
    /// `+allblack` (F5, TR19b measurement): every head starts `Black`; the dispatch stays, nothing is ever recorded.
    pub allblack: bool,
    /// BUNDLE-1 (4): `TrLimits::hdrlib` (set from the limits when a recording starts).
    pub hdrlib: u32,
    /// Section 111A.4: `TrLimits::hdrbar` (set from the limits when a recording starts): header-mutating ops are local barriers of the forward / loop pass.
    pub hdrbar: u32,
    /// Section 111A.5: `TrLimits::sinkphi` (set from the limits when a recording starts): loop-carried tables are sunk with `PHI`s of their fields.
    pub sinkphi: u32,
    /// BUNDLE-2: `TrLimits::sinkmt` (set from the limits when a recording starts): sink tables that get a metatable.
    pub sinkmt: u32,
    /// BUNDLE-5: `TrLimits::sinkside` (set from the limits when a recording starts): allocation sinking in side and stitched traces.
    pub sinkside: u32,
    /// Section 86.4: `TrLimits::sinkseg` (set from the limits when a recording starts): sinking in traces with segments.
    pub sinkseg: u32,
    /// Section 111A.3: `TrLimits::sinkdead` (set from the limits when a recording starts): sunk tables only dead slots name are not built at exits.
    pub sinkdead: u32,
    /// P2 bundle 2: `TrLimits::uvsep` (set from the limits when a recording starts): guarded disjointness of upvalue cells in the loop optimiser.
    pub uvsep: u32,
    /// Section 79.11: `TrLimits::selfst` (set from the limits when a recording starts): array stores of the value the element holds are dropped.
    pub selfst: u32,
    /// Section 151A.1: `TrLimits::fwdnil`: a nil value is forwarded to a must-alias nil load.
    pub fwdnil: u32,
    /// Section 151A.2: `TrLimits::dse`: dead stores of a peeled loop are dropped.
    pub dse: u32,
    /// Section 151B.1: `TrLimits::tbardedupe` (set from the limits when a recording starts): a repeated `TBAR` of the same pair in a region without collector steps is dropped.
    pub tbardedupe: u32,
    /// Section 151B.2: `TrLimits::arefhoist` (set from the limits when a recording starts): the body copy of an invariant `AREF` is the pre-roll one.
    pub arefhoist: u32,
    /// Section 111B-P: `TrLimits::nofwd` (set from the limits when a recording starts): the side-trace forwarding pass in place.
    pub nofwd: u32,
    /// Section 131B.2 (`hdrbar` bit 4): a root recording of a head whose earlier peel across barriers was declined (`cache::HeadData::nopeel`).
    pub nopeel: bool,
    /// Section 221 (`hdrbar` bit 5): a root recording of a head whose earlier trace was flushed as ineffective or to re-record.
    pub reflushed: bool,
    /// BUNDLE-L A: `TrLimits::aidx` (set from the limits when a recording starts): the complemented array index is an IR value.
    pub aidx: u32,
    /// BUNDLE-L B: `TrLimits::bhoist` (set from the limits when a recording starts): array bounds checks of a counted loop hoisted into its pre-roll.
    pub bhoist: u32,
    /// N1b: `TrLimits::nidx` (set from the limits when a recording starts): the negated index of an induction-indexed array load is a second induction variable.
    pub nidx: u32,
    /// Section 154G: `TrLimits::ivreduce`: the loop variable of a counted loop with a carried negated index is restored at exits as `0 - ne`.
    pub ivreduce: u32,
    /// Section 154G stage 2: `TrLimits::ivreduce2`: `aidx` with a register-pressure policy.
    pub ivreduce2: u32,
    /// Section 197BF: `TrLimits::peelshare` (the retries of the peel share the pre-roll).
    pub peelshare: u32,
    /// Section 197BF: `TrLimits::peelabort` (a doomed peel build stops early).
    pub peelabort: u32,
    /// Section 81.2 (`eflazy`): root-relative slots (below 64) whose entry type checks failed persistently at this head (`HeadData::eflazy`): `entry_checks`
    /// leaves their `SLOAD` at its first use (a body guard, whose exit can get a side trace) instead of moving it into the entry checks.
    pub eflazy: u64,
}

/// Section 120D (S4): variable shifts as BMI2 `shlx` / `shrx` with the count in the scratch register (no register kept out of the
/// allocation): the CPU has BMI2 and `RUSTYNAIL_JIT_BMI2` is not `0`; read once. (Test override: [`set_bmi2`].)
pub fn bmi2_on() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let v = BMI2.load(Relaxed);
    if v != 2 {
        return v != 0;
    }
    let on = std::is_x86_feature_detected!("bmi2")
        && rn_core::env_cache::get("RUSTYNAIL_JIT_BMI2").is_none_or(|v| v != "0");
    let _ = BMI2.compare_exchange(2, u8::from(on), Relaxed, Relaxed);
    BMI2.load(Relaxed) != 0
}

static BMI2: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);

/// Tests: force the BMI2 shifts on / off (`on` is ignored without BMI2 on the CPU: off).
pub fn set_bmi2(on: bool) {
    BMI2.store(
        u8::from(on && std::is_x86_feature_detected!("bmi2")),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// H1: `RUSTYNAIL_JIT_HASHINT=0` turns the integer-key hash access (`HREFV` integer form) off; read once.
pub(crate) fn hashint_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| rn_core::env_cache::get("RUSTYNAIL_JIT_HASHINT").is_none_or(|v| v != "0"))
}

/// N6: `RUSTYNAIL_JIT_HREFV=0` records every computed key as a constant (the F1 path); read once.
fn hrefv_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| rn_core::env_cache::get("RUSTYNAIL_JIT_HREFV").is_none_or(|v| v != "0"))
}

impl Default for TraceOpts {
    fn default() -> TraceOpts {
        TraceOpts {
            fold: true,
            cse: true,
            loop_opt: true,
            fwd: true,
            abc: true,
            sink: true,
            relaxstr: true,
            randra: None,
            exitstorm: None,
            verify: false,
            emurun: false,
            emuverify: false,
            tracemove: false,
            membudget: false,
            wb: false,
            nestrule: true,
            allblack: false,
            hdrlib: 0,
            hdrbar: 0,
            sinkphi: 0,
            sinkmt: 0,
            sinkside: 0,
            sinkseg: 0,
            sinkdead: 0,
            uvsep: 0,
            selfst: 0,
            fwdnil: 0,
            dse: 0,
            tbardedupe: 0,
            arefhoist: 0,
            nofwd: 0,
            nopeel: false,
            reflushed: false,
            aidx: 0,
            bhoist: 0,
            nidx: 0,
            ivreduce: 0,
            ivreduce2: 0,
            peelshare: 0,
            peelabort: 0,
            eflazy: 0,
        }
    }
}

impl TraceOpts {
    /// Lenient parse for the environment (P6): every valid item is applied, every bad one (unknown option, bad
    /// number, a pass switch given twice with opposite signs is not an error) is returned as a message instead of
    /// discarding the whole string.
    pub fn parse_lenient(s: &str) -> (TraceOpts, Vec<String>) {
        let mut o = TraceOpts::default();
        let mut bad = Vec::new();
        for w in s.split([' ', ',', '\t', '\n']).filter(|w| !w.is_empty()) {
            if let Err(e) = TraceOpts::parse_into(&mut o, w) {
                bad.push(e);
            }
        }
        (o, bad)
    }

    /// Parses a `RUSTYNAIL_JIT_TRACE_OPT` value: options separated by spaces or commas. Unknown options and bad
    /// numbers are errors (the message names the offender).
    pub fn parse(s: &str) -> Result<TraceOpts, String> {
        let mut o = TraceOpts::default();
        for w in s.split([' ', ',', '\t', '\n']).filter(|w| !w.is_empty()) {
            TraceOpts::parse_into(&mut o, w)?;
        }
        Ok(o)
    }

    fn parse_into(o: &mut TraceOpts, w: &str) -> Result<(), String> {
        {
            let num = |v: &str| v.parse::<u64>().map_err(|_| format!("bad number in {w:?}"));
            match w {
                "-fold" => o.fold = false,
                "-cse" => o.cse = false,
                "-loop" => o.loop_opt = false,
                "-fwd" => o.fwd = false,
                "-abc" => o.abc = false,
                "-sink" => o.sink = false,
                "-relaxstr" => o.relaxstr = false,
                "-nestrule" => o.nestrule = false,
                "+wb" => o.wb = true,
                "+allblack" => o.allblack = true,
                "+verify" => o.verify = true,
                "+emurun" => o.emurun = true,
                "+emuverify" => o.emuverify = true,
                "+tracemove" => o.tracemove = true,
                "+membudget" => o.membudget = true,
                _ => {
                    if let Some(v) = w.strip_prefix("+randra=") {
                        o.randra = Some(num(v)?);
                    } else if w == "+randra" || w == "+exitstorm" {
                        return Err(format!("missing value in {w:?}"));
                    } else if let Some(v) = w.strip_prefix("+exitstorm=") {
                        let n = num(v)?;
                        if n == 0 || n > u64::from(u32::MAX) {
                            return Err(format!("bad number in {w:?}"));
                        }
                        o.exitstorm = Some(n as u32);
                    } else {
                        return Err(format!("unknown trace option {w:?}"));
                    }
                }
            }
        }
        Ok(())
    }
}

// ---- the pipeline driver (PI, "Finish" of 4.2) ------------------------------------------------------------------

use self::cache::{HeadData, TrId};
use self::exit::{ExitMeta, ProtoInfoR, Resolver};
use self::ra::RaOpts;
use self::record::{AbortReason, RecCfg, RecOutcome, Recorded};
use crate::emu::{Emu, Env, HelperOut, Helpers, Stop, Until};
use crate::ir::{Base, Op, Program, L, M, W};
use crate::x86;
use rn_core::jit_hooks::{self, thread as thr};
use rn_core::jit_layout::callinfo as ci_layout;
use rn_core::state::{CallInfo, Ci, State, Thread};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

/// The recording the driver started on this OS thread (TR16: at most one): what the pipeline needs when the recorder
/// reports back.
struct Active {
    token: u64,
    id: TrId,
    /// Address of the root `Proto`.
    root: usize,
    opts: TraceOpts,
    hot_exit: u32,
    verbose: u8,
    dump: bool,
    /// F2a: the recording is a side trace's (its aborts are judged by [`side_unchangeable`]).
    side: bool,
    /// F2a: the side trace is the head's prelude (`cache::HeadData::pre`).
    prelude: bool,
    /// S1: what the parent's entry checks guarantee (see `cache::SideStart`); only used for a side trace with frames.
    max_extent: u16,
    max_ci: u8,
    /// R2: frameful side traces check their own room (`TrLimits::siderooms`).
    side_rooms: bool,
    /// G1: the guard diet (`TrLimits::guarddiet`).
    guarddiet: bool,
    /// Section 86.2 (`retf` bit 11): an eager side trace of a pinned, never recursive lazy-aware family (compiled without lazy frames).
    eager_side: bool,
    /// Section 124B.1: a lazy-aware side trace whose parent is not lazy-aware starts its own region (`asm::AsmEnv::side_region`).
    side_region: bool,
    /// Section 142C: a v3 side trace below a lazy-aware parent of the old recorder (its exits and its link complete the parent's region).
    v3_lazy: bool,
}

/// A trace installed with `+emurun` / `+emuverify`: the micro-op program the emulator runs.
struct EmuTrace {
    prog: Program,
    entry: L,
    labels: Arc<Vec<usize>>,
    /// Frame slots of the trace (`ir.extent`).
    extent: usize,
    /// `+emuverify` applies only to traces without stores (the heap is then unchanged by the native run).
    verifiable: bool,
    root: usize,
    head_pc: u32,
    /// Section 82.1: the head's `HeadData` (0: none), whose entry counters the emulation saves and restores.
    head_ptr: u64,
    /// Address of the exit handler (the emulation intercepts it).
    exit_fn: u64,
    calln_fn: u64,
    entry_fail_fn: u64,
    ci_spare_fn: u64,
    ci_spare_root_fn: u64,
    /// E5: the region check (a read-only helper the verification re-run calls for real).
    midfold_fn: u64,
}

/// The entry state of the trace that runs natively under `+emuverify`.
struct VerifyPre {
    slot: u32,
    th: *mut Thread,
    ci: *mut CallInfo,
    /// The frame from slot `-1` (the closure) up to `extent`.
    frame: Vec<u64>,
    /// The budget word and the exit area as they were at entry.
    hdr: Vec<u64>,
    /// `ci.trap` at entry: the exit handler may have armed a side recording (which sets it) before the probe runs, and
    /// the emulated `POLL` reads the live `CallInfo`.
    trap: i32,
}

thread_local! {
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
    /// Emulated traces keyed by (per-state data address, trace slot); replaced when the slot is reused.
    static EMU: RefCell<HashMap<(usize, u32), Rc<EmuTrace>>> = RefCell::new(HashMap::new());
    static VERIFY: RefCell<Option<VerifyPre>> = const { RefCell::new(None) };
}

/// Interns an abort reason (the cache counts reasons by `&'static str`; the set of distinct reasons is small).
fn intern(s: String) -> &'static str {
    use std::sync::Mutex;
    static T: Mutex<Option<HashMap<String, &'static str>>> = Mutex::new(None);
    let mut g = T.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    if let Some(r) = m.get(&s) {
        return r;
    }
    let r: &'static str = Box::leak(s.clone().into_boxed_str());
    m.insert(s, r);
    r
}

/// The name a recorder abort is counted under (4.6; `Nyi` and `Compile` carry their detail).
pub fn abort_name(r: AbortReason) -> &'static str {
    match r {
        AbortReason::Nyi(op) => intern(format!(
            "Nyi({})",
            rn_core::instruction::opcode_from_u8(op)
                .map_or_else(|| format!("op{op}"), |o| format!("{o:?}"))
        )),
        AbortReason::Compile(s) => intern(format!("Compile({s})")),
        AbortReason::CFunc => "CFunc",
        AbortReason::Metamethod => "Metamethod",
        AbortReason::Coerce => "Coerce",
        AbortReason::MetaTable => "MetaTable",
        AbortReason::TableHash => "TableHash",
        AbortReason::TableNil => "TableNil",
        AbortReason::IntMiss => "IntMiss",
        AbortReason::Insert => "Insert",
        AbortReason::Vararg => "Vararg",
        AbortReason::MultRet => "MultRet",
        AbortReason::TailCall => "TailCall",
        AbortReason::Recursion => "Recursion",
        AbortReason::Depth => "Depth",
        AbortReason::LeaveFrame => "LeaveFrame",
        AbortReason::LeaveLoop => "LeaveLoop",
        AbortReason::FnShort => "FnShort",
        AbortReason::InnerLoop => "InnerLoop",
        AbortReason::TooLong => "TooLong",
        AbortReason::Unstable => "Unstable",
        AbortReason::DepFreed => "DepFreed",
        AbortReason::UpvalAlias => "UpvalAlias",
        AbortReason::Hook => "Hook",
        AbortReason::Error => "Error",
        AbortReason::Frame => "Frame",
        AbortReason::Diverge => "Diverge",
        AbortReason::Close => "Close",
        AbortReason::Charge => "Charge",
        AbortReason::Cap => "Cap",
        AbortReason::SideUntraced => "SideUntraced",
        AbortReason::RetfAlias => "RetfAlias",
        AbortReason::RetfLong => "RetfLong",
        AbortReason::AtouchFlip => "AtouchFlip",
        AbortReason::ModkVariant => "ModkVariant",
        AbortReason::SideShort => "SideShort",
        AbortReason::AllocStorm => "AllocStorm",
        AbortReason::Unroll => "Unroll",
        AbortReason::Reroot => "Reroot",
        AbortReason::V2Nyi => "V2Nyi",
    }
}

/// Is the cause of this abort a property of the code (so a second occurrence blacklists, TR21) rather than of the
/// data observed by this recording?
fn unchangeable(r: AbortReason) -> bool {
    matches!(
        r,
        AbortReason::Nyi(_)
            | AbortReason::CFunc
            | AbortReason::Vararg
            | AbortReason::MultRet
            | AbortReason::TailCall
            | AbortReason::Recursion
            | AbortReason::Depth
            | AbortReason::TableHash
            | AbortReason::InnerLoop
            | AbortReason::TooLong
            | AbortReason::Compile(_)
    )
}

/// F2a: is the cause of this abort of a *side* recording a property of the code at the exit (so a second occurrence
/// blacklists the exit)? A side trace that reaches the end of its loop, the end of its function or a head without a trace
/// will do so again: the path is the same.
fn side_unchangeable(r: AbortReason) -> bool {
    unchangeable(r)
        || matches!(
            r,
            AbortReason::LeaveLoop | AbortReason::LeaveFrame | AbortReason::SideShort
        )
}

/// P-B: `RecCfg::storm_step` of a recording started now.
fn storm_step(st: &mut State, guard: u32) -> usize {
    let heap = &st.g().heap;
    if guard == 0 || heap.jit_gc_stress() {
        0
    } else {
        heap.jit_gc_step_hint().max(1)
    }
}

/// BUNDLE-M C1: does the recording starting now run the recorder's lockstep (TR17)? `+verify` and debug builds always do; otherwise
/// `limits.lockstep` = 0 never, 1 always, K >= 2 every K-th recording of the thread.
fn lockstep_on(cfg: &cache::TrConfig) -> bool {
    thread_local!(static N: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
    let k = cfg.limits.lockstep;
    if cfg.opts.verify || cfg!(debug_assertions) || k == 1 {
        return true;
    }
    if k == 0 {
        return false;
    }
    N.with(|n| {
        let i = n.get();
        n.set(i.wrapping_add(1));
        i % k == 0
    })
}

/// T7 (`t7` bit 3): is the prototype a static leaf, a function whose code holds no call instruction (`CALL`, `TAILCALL`, `TFORCALL`)? It cannot
/// recurse (a metamethod it triggers is another frame's business), so its short recordings are leaf samples of a function that is not worth probing.
fn proto_is_leaf(p: &rn_core::func::Proto) -> bool {
    use rn_core::instruction::Instruction;
    use rn_core::ver::active::OpCode;
    !p.code().iter().any(|&w| {
        matches!(
            Instruction(w).opcode(),
            Some(OpCode::Call | OpCode::Tailcall | OpCode::Tforcall)
        )
    })
}

/// Section 78.2 (`fnleaf`): does the prototype read the global `error` (a `GETTABUP` of the constant key `error`)? Such short functions are
/// checking helpers (awfy/towers' `pushDisk`): a root of their own makes their traced callers stitch where they inlined them.
fn proto_names_error(p: &rn_core::func::Proto) -> bool {
    use rn_core::instruction::Instruction;
    use rn_core::ver::active::OpCode;
    p.code().iter().any(|&w| {
        let i = Instruction(w);
        i.opcode() == Some(OpCode::Gettabup)
            && p.k()
                .get(i.c() as usize)
                .and_then(|k| k.as_strref())
                .is_some_and(|k| k.get().as_bytes() == b"error")
    })
}

/// BUNDLE-C: does the closure reach itself through one of its upvalues (`local function f ... f() ... end`)? Such a function recurses: `fnpromo` leaves it to the
/// recursion machinery (a function root of `tail` in awfy/list costs 25% instructions).
/// K2: is the prototype of the frame `ci` already running in one of the `depth` nearest caller frames? (Direct recursion that does not go through an upvalue:
/// `self:permute(n - 1)`. C frames between the Lua frames are skipped, they count as frames.) A policy hint only.
fn recursion_on_stack(st: &State, ci: rn_core::state::Ci, depth: u32) -> bool {
    let Some(cl) = st.ci_lclosure(ci) else {
        return false;
    };
    let me = &*cl.proto() as *const rn_core::func::Proto;
    let mut cur = ci.previous();
    for _ in 0..depth {
        let Some(c) = cur else {
            return false;
        };
        if let Some(other) = st.ci_lclosure(c) {
            if std::ptr::eq(&*other.proto(), me) || mutants::active("fnrec_proto_ignored") {
                return true;
            }
        }
        cur = c.previous();
    }
    false
}

/// E5 (`midfold`, docs/JIT_TRACE.md section 35.4): the method key of a recursion through `self:m(..)`: a `SELF A 0 K` of the prototype (K a short
/// string constant) whose lookup on the running frame's register 0 gives the running closure. Only for a prototype whose register 0 no instruction
/// writes and no closure it makes captures (the receiver of every frame is then the one its call passed). `(constant index, key address,
/// address of the `__index` name)`.
fn midfold_key(
    st: &State,
    ci: Ci,
    cl: rn_core::value::Gc<rn_core::func::LClosure>,
) -> Option<(u32, u64, u64)> {
    use rn_core::instruction::Instruction;
    use rn_core::ver::active::{OpCode, OP_PROPS};
    let p = cl.proto();
    let code = p.code();
    let writes0 = code.iter().any(|&w| {
        let i = Instruction(w);
        i.opcode()
            .is_some_and(|op| OP_PROPS[op as usize].a && i.a() == 0)
    });
    let captured0 = p
        .protos()
        .iter()
        .any(|c| c.upvalue_descs().iter().any(|u| u.instack && u.idx == 0));
    if (writes0 || captured0) && !mutants::active("midfold_reg0_any") {
        return None;
    }
    let func = ci.r().func;
    let fv = st.get(func);
    let recv = st.get(rn_core::state::StkId(func.0 + 1));
    let idx = st.g().heap.tm_name(rn_core::meta::Tm::Index);
    for &w in code {
        let i = Instruction(w);
        if i.opcode() != Some(OpCode::SelfOp) || i.b() != 0 || (cfg!(rustynail_lua54) && i.k() == 0)
        {
            continue;
        }
        let c = i.c();
        let Some(kv) = p.k().get(c as usize) else {
            continue;
        };
        if record::ty_of_value(kv) != Some(ir::Ty::ShrStr) {
            continue;
        }
        let Some(key) = kv.as_strref() else {
            continue;
        };
        if record::method_lookup_is(st, recv, key, &fv) {
            return Some((c, key.as_ptr() as u64, idx.as_ptr() as u64));
        }
    }
    None
}

/// Section 75.12 (`mfkeys`): the other method keys `K` of `SELF A 0 K` (short string constants, not the family key `kc`) whose lookup on the frame's
/// register 0 finds a Lua closure in a table `T`: `(constant index, key address, address of T)`, at most 4.
fn midfold_extra_keys(
    st: &State,
    ci: Ci,
    cl: rn_core::value::Gc<rn_core::func::LClosure>,
    kc: u32,
    ix: u64,
) -> Vec<(u32, u64, u64, u64)> {
    use rn_core::instruction::Instruction;
    use rn_core::ver::active::OpCode;
    let p = cl.proto();
    let func = ci.r().func;
    let recv = st.get(rn_core::state::StkId(func.0 + 1));
    let idx = st.g().heap.tm_name(rn_core::meta::Tm::Index);
    let _ = ix;
    let mut out: Vec<(u32, u64, u64, u64)> = Vec::new();
    let Some(t0) = recv.as_table() else {
        return out;
    };
    for &w in p.code() {
        let i = Instruction(w);
        if i.opcode() != Some(OpCode::SelfOp) || i.b() != 0 || (cfg!(rustynail_lua54) && i.k() == 0)
        {
            continue;
        }
        let c = i.c();
        if c == kc || out.iter().any(|e| e.0 == c) || out.len() >= 4 {
            continue;
        }
        let Some(kv) = p.k().get(c as usize) else {
            continue;
        };
        if record::ty_of_value(kv) != Some(ir::Ty::ShrStr) {
            continue;
        }
        let Some(key) = kv.as_strref() else {
            continue;
        };
        let mut t = t0;
        for _ in 0..cache::MIDFOLD_DEPTH {
            let v = t.get_short_str(key);
            if !v.is_nil() {
                if let Some(f) = v.as_lclosure() {
                    out.push((c, key.as_ptr() as u64, t.as_ptr() as u64, f.as_ptr() as u64));
                }
                break;
            }
            let Some(mt) = t.metatable() else { break };
            match mt.get_short_str(idx).as_table() {
                Some(n) => t = n,
                None => break,
            }
        }
    }
    out
}

/// E5: the family rule of a method family (section 35.4): every hash store goes through an `HREFK` of a constant key that is neither the method
/// key nor `__index`, through an insertion (`NEWREF`) of such a key, or through an `HREFV` of a key that is not a string; no `setmetatable`. Array stores and integer-key sets cannot write a short-string key.
fn midfold_stores_ok(ir: &ir::TraceIr, key: u64, idx: u64, xkeys: &[u64]) -> bool {
    let bad = |p: u64| p == key || p == idx || xkeys.contains(&p);
    let kptr = |r: ir::Ref| -> Option<u64> {
        if r != ir::NOREF && r < ir::REF_BIAS {
            if let ir::KVal::Ptr(p, _) = ir.kval(r) {
                return Some(p);
            }
        }
        None
    };
    ir.ins.iter().all(|i| match i.op {
        ir::TOp::Hstore => {
            ir::TraceIr::is_ins(i.a) && {
                let h = ir.at(i.a);
                // (through an insertion: its key is checked at the `NEWREF`; a dynamic key that is not a string cannot be either name)
                h.op == ir::TOp::Newref
                    || (h.op == ir::TOp::Hrefk && kptr(h.b).is_some_and(|p| !bad(p)))
                    || (h.op == ir::TOp::Hrefv
                        && !matches!(ir.ty_of(h.b), ir::Ty::ShrStr | ir::Ty::LngStr))
            }
        }
        ir::TOp::Newref => kptr(i.b).is_some_and(|p| !bad(p)),
        ir::TOp::Lib => i.aux & 0xFF != ir::lib::SETMT,
        _ => true,
    })
}

fn closure_self_ref(cl: rn_core::value::Gc<rn_core::func::LClosure>) -> bool {
    let me = &*cl.proto() as *const rn_core::func::Proto;
    (0..cl.nupvalues()).any(|i| {
        cl.upval(i)
            .get()
            .as_lclosure()
            .is_some_and(|c| std::ptr::eq(&*c.proto(), me))
    })
}

/// The recorder entry the cache calls at a hot head (`cache::StartFn`): arms the recorder for the frame `ci` at `pc`.
/// False: nothing armed (a transient refusal for the cache).
pub fn driver_start(st: &mut State, ci: Ci, id: TrId, pc: u32) -> bool {
    #[cfg(feature = "jit-knobs")]
    costlog::rec_start();
    let t0 = phase::now();
    let mode = crate::tr3::rec::mode();
    // section 140I: the v3 recorder records the root alone (141C: armed inside `driver_start_in` after the head's classification); the old
    // recorder records the heads it refused or fell back on
    let r = driver_start_in(st, ci, id, pc);
    if mode == 2 {
        // section 138P: the v3 recorder in shadow
        if r {
            crate::tr3::rec::start(st, ci, pc);
        } else {
            crate::tr3::rec::disarm();
        }
    }
    phase::add(phase::REC_START, t0);
    r
}

fn driver_start_in(st: &mut State, ci: Ci, id: TrId, pc: u32) -> bool {
    let Some(cl) = st.ci_lclosure(ci) else {
        diag::set_why("NoLuaFrame");
        return false;
    };
    let proto = cl.proto();
    let root = &*proto as *const rn_core::func::Proto as usize;
    let cfg = crate::rt::trace_config(st);
    let resolve: record::ResolveFn = Rc::new(|st, p| {
        cache::proto_ref(p).or_else(|| {
            crate::rt::ensure_compiled(st, p)
                .then(|| cache::proto_ref(p))
                .flatten()
        })
    });
    let pr = cache::proto_ref(&proto);
    // section 169AC (`doomed` bit 2): a head whose last `FnShort` samples were identical does not record: the sample is counted as the last one
    if let Some(pr) = pr {
        if cache::doomed_fn_skip(st, pr, pc) {
            diag::set_why("DoomedFnShort");
            cache::abort_recording(st, id, "FnShort", unchangeable(AbortReason::FnShort));
            return false;
        }
    }
    // BUNDLE-K L1: RETF (and the frame links that go with it) only in traces of a prototype that is not lazy-aware: the pop assumes every frame below the running one is complete
    // (E4: an undecided candidate with loops records like a lazy-aware prototype, it may become one when this recording is compiled)
    let lazy_root =
        pr.is_some_and(|pr| cache::proto_lazy(st, pr) || cache::proto_lazy_cand(st, pr));
    // BUNDLE-C (`fnpromo`): this function-entry head is a generic function root (not for a function that reaches itself through an upvalue)
    let promoted = pr.is_some_and(|pr| cache::fn_promoted(st, pr)) && !closure_self_ref(cl);
    // K6: remember that the prototype recurses through its own upvalue (the FnShort budget of its entry head)
    if let Some(pr) = pr {
        if cfg.limits.fnself != 0 {
            if closure_self_ref(cl) {
                if !mutants::active("fnself_mark_skip") {
                    cache::mark_selfref(st, pr);
                }
            } else if cfg.limits.fnrec != 0
                && !mutants::active("fnrec_mark_skip")
                && recursion_on_stack(st, ci, cfg.limits.fnrec)
            {
                // K2: method recursion (the callee is found through a table, not an upvalue): the same hint
                cache::mark_selfref(st, pr);
            }
        }
    }
    // E2 (`idfold`): the per-prototype decision at its first recording (a closure that reaches itself through an upvalue)
    if let Some(pr) = pr {
        if cfg.limits.idfold != 0 && cache::idfold_pending(st, pr) {
            let me = cl.as_ptr();
            let self_uv = (0..cl.nupvalues())
                .find(|&i| {
                    cl.upval(i)
                        .get()
                        .as_lclosure()
                        .is_some_and(|c| c.as_ptr() == me)
                })
                .and_then(|i| u8::try_from(i).ok());
            let has_setupval = proto.code().iter().any(|&w| {
                rn_core::instruction::Instruction(w).opcode()
                    == Some(rn_core::ver::active::OpCode::Setupval)
            });
            cache::idfold_decide(st, pr, self_uv, has_setupval);
        }
    }
    let (idf_fold, idf_ident) = pr.map_or((None, None), |pr| cache::idfold_cfg(st, pr));
    // E5 (`midfold`): the per-prototype decision at its first recording (a method recursion on its own register 0)
    if let Some(pr) = pr {
        // Section 79.10 (`mfconst`): a family whose region check found an extra method rebound flushes its traces and keeps the loads from now on
        cache::mfconst_stale_flush(st, pr);
        if cfg.limits.midfold != 0 && cache::midfold_pending(st, pr) {
            let key = midfold_key(st, ci, cl);
            cache::midfold_decide(st, pr, key);
            if let Some((kc, _, ix)) = key {
                let x = midfold_extra_keys(st, ci, cl, kc, ix);
                cache::midfold_set_extra(st, pr, x);
            }
        }
    }
    let (mf_fold, mf_ident) = pr.map_or((None, None), |pr| cache::midfold_cfg(st, pr));
    // R2: a continuation head of `recany` records only after a native self-call of the prototype was recorded (otherwise every
    // function with calls would get continuation traces whose return guard fails when no recursion is involved)
    let cok = cfg.limits.contok >= 1 && record::cont_ok(root);
    // section 78.1 (`stitch` bit 0): a continuation head of a prototype that never recursed records as a generic root
    let cont_gen = cfg.limits.stitch & 1 != 0
        && !lazy_root
        && !cok
        && pr.is_some_and(|pr| {
            cache::head_is_cont(st, pr, pc)
                && !cache::proto_recursive(st, pr)
                // (only once the recursion probe of the function's entry head gave up: a recursive function keeps its continuation heads
                // for the recursion machinery)
                && (if cfg.limits.stitch & 64 != 0 {
                    // section 78.7 (`stitch` bit 6): only a continuation that a stitching exit of an installed trace leads into
                    cache::head_stitch_fed(st, pr, pc)
                        && !mutants::active("stitch_fed_ignored")
                        && cache::fed_fire(
                            st,
                            pr,
                            pc,
                            if cfg.limits.stitch & 32 != 0 { 0 } else { cache::STITCH_FED_FIRES },
                        )
                } else {
                    cache::fn_probe_settled(st, pr, pc, cfg.limits.stitch & 32 != 0)
                })
        })
        // (section 78.7: and the prototype is not running in a caller frame already: a method recursion `self:f()` that no probe has marked yet)
        && !(cfg.limits.stitch & 64 != 0 && recursion_on_stack(st, ci, 8))
        && !mutants::active("stitch_cont_refused");
    if cfg.limits.recany != 0
        && !cont_gen
        && pr.is_some_and(|pr| {
            cache::head_is_cont(st, pr, pc) && !cache::proto_recursive(st, pr) && !cok
        })
    {
        diag::set_why("ContNotRecursive");
        return false;
    }
    let deep =
        cfg.limits.deep != 0 && cache::rec_deep(st, id) && !mutants::active("deep_limits_ignored");
    let nest: Option<record::HeadQuery> = if cfg.limits.nest >= 1 {
        pr.map(|pr| {
            Rc::new(move |st: &mut State, pc| cache::head_traced(st, pr, pc)) as record::HeadQuery
        })
    } else {
        None
    };
    // (section 86.5: `innerlink` bit 4 asks too)
    let nest_frame: Option<record::FrameHeadQuery> = if cfg.limits.nest >= 2
        || cfg.limits.sidenest != 0
        || cfg.limits.innerlink & 17 != 0
        || cfg.limits.stitch & 8 != 0
    {
        Some(Rc::new(|st: &mut State, p: &rn_core::func::Proto, pc| {
            cache::proto_ref(p).and_then(|pr| cache::head_traced(st, pr, pc))
        }))
    } else {
        None
    };
    let rc = RecCfg {
        #[cfg(feature = "jit-knobs")]
        o: record::RecOpts::from_limits(&cfg.limits),
        hrefv: hrefv_enabled(),
        fold: cfg.opts.fold,
        cse: cfg.opts.cse,
        verify: cfg.opts.verify,
        lockstep: lockstep_on(&cfg),
        restarts: cfg.limits.restarts,
        deps: Some(record::cache_hooks(id, resolve)),
        nest,
        nest_frame,
        nest_frame_roots: cfg.limits.nest >= 2,
        inner_link: cfg.limits.innerlink & 1 != 0,
        stitch_min: cfg.limits.stitchmin,
        unroll: if deep {
            cfg.limits.unroll.max(cfg.limits.deep)
        } else {
            cfg.limits.unroll
        },
        max_depth: if deep {
            cfg.limits.maxdepth.max(cfg.limits.deep)
        } else {
            cfg.limits.maxdepth
        },
        max_ins: if deep { cfg.limits.deepins as usize } else { 0 },
        ncallee: pr.is_some_and(|pr| cache::head_ncallee(st, pr, pc)),
        uvsep: true,
        fn_root: pr.is_some_and(|pr| cache::head_is_fn(st, pr, pc)),
        rec_native: cfg.limits.recnat != 0,
        rec_conts: cfg.limits.recnat != 0,
        rec_seen: pr.is_some_and(|pr| cache::proto_recursive(st, pr))
            || (cfg.limits.contok >= 2 && cok),
        rec_only: cfg.limits.recnat != 0
            && cfg.limits.fnroot == 0
            && !promoted
            && !cont_gen
            && (pc == 0 || cfg.limits.recany != 0),
        rec_cont: pr.is_some_and(|pr| cache::head_is_cont(st, pr, pc)),
        // E1: the unroll factor of a function-entry recording (1 everywhere else, and for prototypes the policy demoted)
        rec_unroll: pr.map_or(1, |pr| cache::unroll_k(st, pr, pc)),
        // E2: folding and the region invariant of the family (lazy-aware prototypes only: `idfold_decide`)
        idfold: idf_fold,
        idfold_ident: idf_ident.is_some(),
        // E5: folding and the method invariant of the family (`midfold_decide`)
        midfold: mf_fold,
        mfkeys: if mf_fold.is_some() {
            pr.map(|pr| std::rc::Rc::new(cache::midfold_extra(st, pr)))
        } else {
            None
        },
        mfconst: if mf_fold.is_some() {
            pr.and_then(|pr| cache::mfconst_vals(st, pr))
        } else {
            None
        },
        midfold_ident: mf_ident.is_some(),
        fn_min: if pr.is_some_and(|pr| cache::fn_cent(st, pr))
            && !mutants::active("centry_fnmin_kept")
        {
            0
        } else if promoted
            && cfg.limits.t7 & 3 != 0
            && !mutants::active("t7_fnmin_kept")
            && (cfg.limits.t7 & 8 == 0 || mutants::active("t7_leaf_any") || proto_is_leaf(&proto))
        {
            // T7: a leaf head that the policy promoted to a generic function root (after its probe recordings were all too short) records its short bodies
            [0, 0, 4, 8][(cfg.limits.t7 & 3) as usize].min(cfg.limits.fnmin)
        } else {
            cfg.limits.fnmin
        },
        // BUNDLE-N: RETF (not with lazy frames: the pop assumes every frame below the running one is complete)
        retf: if lazy_root { 0 } else { cfg.limits.retf },
        hdrcse: cfg.limits.hdrcse & 1 != 0,
        rfwd: cfg.opts.fwd && cfg.limits.nofwd != 0,
        f1floor: std::is_x86_feature_detected!("sse4.1"),
        cont_gen,
        // section 78.2 (`fnleaf`): a promoted function root of a small prototype records its dynamic-leaf bodies at any length
        fn_min_leaf: (promoted
            && cfg.limits.fnleaf & 4095 != 0
            && proto.code().len() <= (cfg.limits.fnleaf & 4095) as usize
            && !proto_names_error(&proto)
            // (section 78.7: and holds no method call: a callback whose cold branch calls a method (apps/events' handlers `bus:emit`, `bus:off`)
            // is a leaf only on the path recorded)
            && !proto.code().iter().any(|&w| {
                rn_core::instruction::Instruction(w).opcode() == Some(rn_core::ver::active::OpCode::SelfOp)
            })
            && !mutants::active("fnleaf_never"))
        .then_some(0),
        cont_ret: cont_gen && cfg.limits.stitch & 8 != 0,
        cont_head: if cfg.limits.stitch & 8 != 0 {
            Some(Rc::new(|st: &mut State, p: &rn_core::func::Proto, pc| {
                cache::proto_ref(p).and_then(|pr| cache::cont_head_traced(st, pr, pc))
            }) as record::FrameHeadQuery)
        } else {
            None
        },
        // (section 78.1: the pop of a generic continuation root asks the caller's loop heads)
        retf_head: if cont_gen && cfg.limits.stitch & 8 != 0 && cfg.limits.retf & 1 != 0 {
            Some(Rc::new(|st: &mut State, p: &rn_core::func::Proto, pc| {
                cache::proto_ref(p).and_then(|pr| cache::head_traced(st, pr, pc))
            }) as record::FrameHeadQuery)
        } else {
            None
        },
        storm_step: storm_step(st, cfg.limits.allocguard),
        lzretf: false,
        lzretf_short: false,
        lzretf_loopmeth: false,
        lzretf_noret0: false,
        lzretf_noalloc: false,
        numsites: cache::numsites(st),
        dyn_ban: cache::dyn_ban(st),
        uvk: if cache::uvk_off(st) {
            0
        } else {
            cfg.limits.uvk
        },
        gcdefer: cfg.limits.gcdefer != 0 && cfg.opts.sink,
        coent: cfg.limits.coent,
        avoid: if cfg.limits.reroot != 0 {
            pr.and_then(|pr| cache::head_reroot_avoid(st, pr, pc))
        } else {
            None
        },
        // section 160R (`snapwaste`): a loop root's snapshots double in the loop pass (a function root is not copied)
        snap_cap: match pr {
            Some(pr)
                if cfg.limits.snapwaste != 0
                    && !cache::head_is_fn(st, pr, pc) =>
            {
                cache::snap_cap_for(st, pr)
            }
            _ => 0,
        },
        ..RecCfg::default()
    };
    // section 141C: the v3 recorder takes the heads the old one records as generic roots (a loop, a function root that is not a native-recursion
    // probe, a generic continuation root), with the old recorder's minimum lengths of a straight trace
    if crate::tr3::rec::mode() == 1 {
        let kind = if rc.fn_root {
            (!rc.rec_only).then_some((crate::tr3::rec::KIND_FN, rc.fn_min, rc.fn_min))
        } else if rc.rec_cont {
            rc.cont_gen.then_some((
                crate::tr3::rec::KIND_CONT,
                cache::STITCH_CONT_MIN as u32,
                cache::STITCH_CONT_MIN as u32,
            ))
        } else {
            Some((crate::tr3::rec::KIND_LOOP, 0, rc.stitch_min))
        };
        if let Some(k) = kind {
            if v3::arm(st, ci, id, pc, k) {
                return true;
            }
        }
    }
    match record::arm(st, ci, pc, rc) {
        Some(token) => {
            ACTIVE.with(|a| {
                *a.borrow_mut() = Some(Active {
                    token,
                    id,
                    root,
                    opts: {
                        let mut o = cfg.opts.clone();
                        o.hdrbar = cfg.limits.hdrbar;
                        o.sinkphi = cfg.limits.sinkphi;
                        o.hdrlib = cfg.limits.hdrlib
                            | if cfg.limits.tnextinl & 1 != 0 {
                                opt_mem::HDR_TNEXT
                            } else {
                                0
                            };
                        o.sinkmt = cfg.limits.sinkmt;
                        o.sinkside = cfg.limits.sinkside;
                        o.sinkseg = cfg.limits.sinkseg;
                        o.sinkdead = cfg.limits.sinkdead;
                        o.uvsep = 1;
                        o.selfst = cfg.limits.selfst;
                        o.fwdnil = cfg.limits.fwdnil;
                        o.dse = cfg.limits.dse;
                        o.tbardedupe = cfg.limits.tbardedupe;
                        o.arefhoist = cfg.limits.arefhoist;
                        o.nofwd = cfg.limits.nofwd;
                        o.aidx = cfg.limits.aidx;
                        o.nidx = cfg.limits.nidx;
                        o.ivreduce = cfg.limits.ivreduce;
                        o.ivreduce2 = cfg.limits.ivreduce2;
                        o.peelshare = cfg.limits.peelshare;
                        o.peelabort = cfg.limits.peelabort;
                        o.nopeel = cfg.limits.hdrbar & 16 != 0
                            && pr.is_some_and(|pr| cache::head_nopeel(st, pr, pc));
                        o.reflushed = pr.is_some_and(|pr| cache::head_reflushed(st, pr, pc));
                        o.bhoist = if pr.is_some_and(|pr| cache::head_nohoist(st, pr, pc)) {
                            0
                        } else {
                            cfg.limits.bhoist
                        };
                        o.eflazy = pr.map_or(0, |pr| cache::head_eflazy(st, pr, pc));
                        o
                    },
                    hot_exit: cfg.hot_exit,
                    verbose: cfg.verbose,
                    dump: cfg.dump.is_some(),
                    side: false,
                    prelude: false,
                    max_extent: 0,
                    max_ci: 0,
                    side_rooms: false,
                    guarddiet: cfg.limits.guarddiet != 0,
                    eager_side: false,
                    side_region: false,
                    v3_lazy: false,
                });
            });
            true
        }
        None => false,
    }
}

/// F2a: the side recorder entry the cache calls at a hot exit (`cache::StartSideFn`): arms the recorder for the frame
/// `ci` at the exit's pc with the exit snapshot's types as known types. `Some(rem)`: armed, `rem` = the instructions the
/// tier-1 label of that pc had prepaid (the handler adds them to the budget word before it leaves for the interpreter).
pub fn driver_start_side(
    st: &mut State,
    ci: Ci,
    id: TrId,
    start: &cache::SideStart,
) -> Option<u32> {
    #[cfg(feature = "jit-knobs")]
    costlog::rec_start();
    let t0 = phase::now();
    let r = driver_start_side_in(st, ci, id, start);
    phase::add(phase::REC_START, t0);
    r
}

fn driver_start_side_in(st: &mut State, ci: Ci, id: TrId, start: &cache::SideStart) -> Option<u32> {
    let cl = st.ci_lclosure(ci)?;
    let proto = cl.proto();
    let root = &*proto as *const rn_core::func::Proto as usize;
    let pr = cache::proto_ref(&proto)?;
    // (see `driver_start`)
    let cfg = crate::rt::trace_config(st);
    let lazy_root = cache::proto_lazy(st, pr);
    // section 86.2 (`retf` bit 11): a side recording of a lazy-aware family that never recursed (no native self-call compiled: no frame of it was
    // ever lazy) is recorded and compiled as an eager trace, so that it may pop (`RETF`); the family is pinned (`retf_pin`: a later native self-call
    // of it aborts its compile), so no lazy frame ever exists below it
    let eager_side = lazy_root
        && cfg.limits.retf & 2048 != 0
        && cfg.limits.retf & 1 != 0
        && !start.no_retf
        && cache::retf_side_demote(st, pr);
    let lazy_root = lazy_root && !eager_side;
    // Section 124B.1: the region a lazy-aware side trace runs in is its parent's. A parent that is not lazy-aware never started one (its
    // frames are complete, `lazy_root` is whatever an earlier region left, possibly a frame of another thread): the side starts its own.
    // A lazy-aware parent of another family cannot hand over its region (the completion fills frames with the side family's constants).
    if lazy_root && start.parent_lazy && start.parent_root != proto.code_ptr() as usize {
        cache::count_lazy_side(st, true);
        diag::set_why("LazyForeign");
        return None;
    }
    let side_region = lazy_root && !start.parent_lazy;
    if side_region {
        cache::count_lazy_side(st, false);
    }
    let low = cache::landing_cached(&proto)?;
    // S1: a start inside inlined frames lands at a label of the innermost frame's prototype
    let inner_low = if start.frames.is_empty() {
        low.clone()
    } else {
        let icl = st.ci_lclosure(st.ci())?;
        let ip = icl.proto();
        cache::landing_cached(&ip)?
    };
    if inner_low.label_kind(start.pc) == crate::lower::LabelKind::Dead {
        diag::set_why("DeadLabel");
        return None;
    }
    let rem = snap::land_info(&inner_low, start.pc).1;
    // section 92.1 (`sretry`): not at a `TFORCALL` unless bit 9 (the short side of an iterator call re-enters the loop's own exit: msgpack_pure)
    let sretry = start.sretry
        && (cfg.limits.sretry & 512 != 0
            || start.frames.is_empty()
                && proto.code().get(start.pc as usize).is_none_or(|&i| {
                    rn_core::instruction::Instruction(i).opcode()
                        != Some(rn_core::ver::active::OpCode::Tforcall)
                }));
    if sretry {
        cache::stat_sretry(st);
    }
    if sretry && cfg.verbose >= 2 {
        eprintln!(
            "[trace] sretry: side start at pc {} (exit of {:?}) without sidemin",
            start.pc, id
        );
    }
    let resolve: record::ResolveFn = Rc::new(|st, p| {
        cache::proto_ref(p).or_else(|| {
            crate::rt::ensure_compiled(st, p)
                .then(|| cache::proto_ref(p))
                .flatten()
        })
    });
    // section 129B.1 (`sidefnh`): the function-entry head answers too (its installed root trace): a backward edge of the side's root frame to pc 0
    // is a loop that starts the function, and the side links there instead of recording around the loop again until `TooLong`
    let fnh = cfg.limits.sidefnh != 0;
    let hs: record::HeadQuery = Rc::new(move |st, pc| {
        if fnh {
            cache::head_traced_any(st, pr, pc)
        } else {
            cache::head_traced(st, pr, pc)
        }
    });
    let fn_side = cache::head_is_fn(st, pr, 0);
    let (idf_fold, idf_ident) = cache::idfold_cfg(st, pr);
    let (mf_fold, mf_ident) = cache::midfold_cfg(st, pr);
    let deep =
        cfg.limits.deep != 0 && cache::rec_deep(st, id) && !mutants::active("deep_limits_ignored");
    let rc = RecCfg {
        #[cfg(feature = "jit-knobs")]
        o: record::RecOpts::from_limits(&cfg.limits),
        hrefv: hrefv_enabled(),
        fold: cfg.opts.fold,
        cse: cfg.opts.cse,
        verify: cfg.opts.verify,
        lockstep: lockstep_on(&cfg),
        deps: Some(record::cache_hooks(id, resolve)),
        landing: Some(low),
        side: Some(record::SideCfg {
            known: start.known.clone(),
            consts: start.consts.clone(),
            aliases: start.aliases.clone(),
            mem: start.mem.clone(),
            head_state: hs,
            // a prelude replaces a failing entry (type_entry): it pays at any length
            min_len: if start.prelude || sretry {
                0
            } else {
                cfg.limits.sidemin
            },
            frames: start.frames.clone(),
            max_extent: start.max_extent,
            max_ci: start.max_ci,
            frame_min: if start.fretry { 0 } else { cfg.limits.framemin },
            carry: start.carry.clone(),
            carry_link: start.carry_link,
            replay: start.replay.clone(),
        }),
        // C38 slice 1: a side recording that reaches a callee loop head with a root trace ends with the frame-linking exit
        nest_frame: if cfg.limits.sidenest != 0 || (cfg.limits.retf & 1 != 0 && !lazy_root) {
            Some(Rc::new(|st: &mut State, p: &rn_core::func::Proto, pc| {
                cache::proto_ref(p).and_then(|pr| cache::head_traced(st, pr, pc))
            }) as record::FrameHeadQuery)
        } else {
            None
        },
        retf_head: if cfg.limits.retf & 1 != 0 && !lazy_root && !start.no_retf {
            Some(Rc::new(|st: &mut State, p: &rn_core::func::Proto, pc| {
                cache::proto_ref(p).and_then(|pr| cache::head_traced(st, pr, pc))
            }) as record::FrameHeadQuery)
        } else {
            None
        },
        inner_ret: start.inner_ret,
        inner_link_sides: cfg.limits.innerlink & 8 != 0,
        // BUNDLE-N: RETF (not with lazy frames: the pop assumes every frame below the running one is complete)
        retf: if lazy_root || start.no_retf {
            0
        } else {
            cfg.limits.retf
        },
        hdrcse: cfg.limits.hdrcse & 2 != 0,
        uvsep: true,
        rfwd: cfg.opts.fwd && cfg.limits.nofwd != 0,
        f1floor: std::is_x86_feature_detected!("sse4.1"),
        side_cstitch: cfg.limits.stitch & 2 != 0,
        gm_end: cfg.limits.stitch & 4 != 0,
        cont_ret: cfg.limits.stitch & 8 != 0,
        outer_link: cfg.limits.outerlink != 0,
        cont_head: if cfg.limits.stitch & 8 != 0 {
            Some(Rc::new(|st: &mut State, p: &rn_core::func::Proto, pc| {
                cache::proto_ref(p).and_then(|pr| cache::cont_head_traced(st, pr, pc))
            }) as record::FrameHeadQuery)
        } else {
            None
        },
        side_ins: cache::side_ins_for(
            st,
            id,
            if start.leash {
                cfg.limits.sideins as usize / 4
            } else {
                cfg.limits.sideins as usize
            },
        ),
        fn_root: fn_side,
        // (section 86.2: an eager side of a lazy-aware family makes no native push, and folds nothing by the region invariants: after a pop its root
        // frame is not the region's)
        rec_native: cfg.limits.recnat != 0 && fn_side && !eager_side,
        rec_conts: cfg.limits.recnat != 0 && fn_side && !eager_side,
        rec_seen: cache::proto_recursive(st, pr),
        idfold: if eager_side { None } else { idf_fold },
        idfold_ident: idf_ident.is_some() && !eager_side,
        midfold: if eager_side { None } else { mf_fold },
        mfkeys: if mf_fold.is_some() && !eager_side {
            Some(std::rc::Rc::new(cache::midfold_extra(st, pr)))
        } else {
            None
        },
        mfconst: if mf_fold.is_some() {
            cache::mfconst_vals(st, pr)
        } else {
            None
        },
        midfold_ident: mf_ident.is_some() && !eager_side,
        unroll: if deep {
            cfg.limits.unroll.max(cfg.limits.deep)
        } else {
            cfg.limits.unroll + start.ubump
        },
        // (BUNDLE-N: a side recording honours `maxdepth` too; it read 0 = the compiled-in 4 unless a function side trace)
        max_depth: if deep {
            cfg.limits.maxdepth.max(cfg.limits.deep)
        } else {
            cfg.limits.maxdepth
        },
        max_ins: if deep { cfg.limits.deepins as usize } else { 0 },
        storm_step: storm_step(st, cfg.limits.allocguard),
        // (section 89.1: the native return after a pop needs its guards at the end of the trace, `t4` bit 0: in front of the first charge they
        // would test the entry frame, not the caller the trace returns from)
        lzretf: cfg.limits.lzretf != 0
            && cfg.limits.t4 & 1 != 0
            && lazy_root
            && fn_side
            && !start.no_retf,
        lzretf_short: cfg.limits.lzretf & 2 != 0,
        lzretf_loopmeth: cfg.limits.lzretf & 8 != 0,
        lzretf_noret0: cfg.limits.lzretf & 16 != 0,
        lzretf_noalloc: cfg.limits.lzretf & 32 != 0,
        numsites: cache::numsites(st),
        dyn_ban: cache::dyn_ban(st),
        uvk: if cache::uvk_off(st) {
            0
        } else {
            cfg.limits.uvk
        },
        gcdefer: cfg.limits.gcdefer != 0 && cfg.opts.sink,
        ..RecCfg::default()
    };
    if crate::tr3::rec::mode() == 1 && crate::tr3::rec::why_on() {
        // debugging aid (`RUSTYNAIL_JIT_V3_WHY`): what a side start hands over that the v3 recorder does not take
        eprintln!(
            "[v3] side start pc {} parent_v3 {} lazy {} frames {} carry {} replay {} prelude {}",
            start.pc,
            start.parent_v3,
            start.parent_lazy,
            start.frames.len(),
            start.carry.len(),
            start.replay.len(),
            start.prelude
        );
    }
    // section 141C: a side trace from an exit of the root frame (no frames, carried registers, replayed tables or prelude) is recorded by v3.
    // Section 142C: also below a parent of the old recorder; under a lazy-aware parent the side trace continues in the parent's lazy region
    // (the exit's stub jumps into it with the lazy frames incomplete): its exits complete the region first (`ExitMeta::lazy`) and it does not
    // link. The inlined frames of a frame-cell exit (S1) are virtual frames of the recording. Carried registers and replayed sunk tables are
    // offers the v3 side trace does not take: without a carry entry (`ce_off`) or a replay cell the parent's exit restores and
    // materialises everything before it continues in the side trace.
    let v3_lazy = start.parent_lazy && !start.parent_v3;
    if crate::tr3::rec::mode() == 1
        && (start.parent_v3 || v3::old_parents())
        && v3::set_side_lazy(v3_lazy, !start.parent_v3)
        && !(v3_lazy && start.parent_root != proto.code_ptr() as usize)
        && start.frames.iter().all(|f| !f.mm)
        && !start.prelude
        && !(v3::sidex() & 1 != 0 && !start.frames.is_empty())
        && (start.frames.is_empty() || v3::frmax_take())
        && !(v3::sidex() & 2 != 0 && !start.carry.is_empty())
        && !(v3::sidex() & 4 != 0 && !start.replay.is_empty())
        && {
            crate::tr3::rec::set_side_in(
                v3_lazy,
                start
                    .frames
                    .iter()
                    .map(|f| (f.func_slot, f.nresults, f.call_pc, f.tail))
                    .collect(),
            );
            true
        }
        && v3::arm(
            st,
            ci,
            id,
            start.pc,
            (
                crate::tr3::rec::KIND_SIDE,
                rc.side.as_ref().map_or(0, |s| s.min_len),
                0,
            ),
        )
    {
        return Some(rem);
    }
    let token = record::arm(st, ci, start.pc, rc)?;
    ACTIVE.with(|a| {
        *a.borrow_mut() = Some(Active {
            token,
            id,
            root,
            opts: {
                let mut o = cfg.opts.clone();
                o.hdrbar = cfg.limits.hdrbar;
                o.sinkphi = cfg.limits.sinkphi;
                o.hdrlib = cfg.limits.hdrlib
                    | if cfg.limits.tnextinl & 1 != 0 {
                        opt_mem::HDR_TNEXT
                    } else {
                        0
                    };
                o.sinkmt = cfg.limits.sinkmt;
                o.sinkside = cfg.limits.sinkside;
                o.sinkseg = cfg.limits.sinkseg;
                o.sinkdead = cfg.limits.sinkdead;
                o.uvsep = 1;
                o.selfst = cfg.limits.selfst;
                o.fwdnil = cfg.limits.fwdnil;
                o.dse = cfg.limits.dse;
                o.tbardedupe = cfg.limits.tbardedupe;
                o.arefhoist = cfg.limits.arefhoist;
                o.nofwd = cfg.limits.nofwd;
                o.aidx = cfg.limits.aidx;
                o.nidx = cfg.limits.nidx;
                o.ivreduce = cfg.limits.ivreduce;
                o.ivreduce2 = cfg.limits.ivreduce2;
                o.peelshare = cfg.limits.peelshare;
                o.peelabort = cfg.limits.peelabort;
                o.bhoist = cfg.limits.bhoist;
                o
            },
            hot_exit: cfg.hot_exit,
            verbose: cfg.verbose,
            dump: cfg.dump.is_some(),
            side: true,
            prelude: start.prelude,
            max_extent: start.max_extent,
            max_ci: start.max_ci,
            side_rooms: cfg.limits.siderooms != 0,
            guarddiet: cfg.limits.guarddiet != 0,
            eager_side,
            side_region,
            v3_lazy: false,
        });
    });
    Some(rem)
}

/// `RecVTable::step` of the driver: the recorder's step; when it ends the recording the pipeline runs (the
/// `Flow::Closed` arm of 4.2) before `Leave` returns to the VM, which then requests the entry into the new trace.
pub fn driver_step(st: &mut State, ci: Ci, pc: *const u32, token: u64) -> RecStep {
    let t0 = phase::now();
    // section 76.4 (`carena`): the recorder step and the pipeline it may run allocate from the compile arena
    rn_core::carena::enter();
    if t0 != 0 {
        phase::in_rec(true);
    }
    let r = if crate::tr3::rec::primary_on() {
        v3::step(st, ci, pc, token)
    } else if crate::tr3::rec::on() {
        // section 138P: the v3 shadow recorder sees the step first; both recorders' instructions on it are counted
        let a = phase::now();
        crate::tr3::rec::step(st, ci, pc);
        let b = phase::now();
        let r = record::step(st, ci, pc, token);
        let c = phase::now();
        phase::add(phase::V2REC, a);
        crate::tr3::rec::account(b.wrapping_sub(a), c.wrapping_sub(b));
        r
    } else {
        record::step(st, ci, pc, token)
    };
    if t0 != 0 {
        phase::in_rec(false);
    }
    phase::add(phase::REC_STEP, t0);
    if r == RecStep::Leave {
        v3::finish(st);
        finish_outcome(st);
    }
    rn_core::carena::leave();
    r
}

/// `RecVTable::abort` of the driver: the VM ended the recording (error, hook, frame switch, close).
pub fn driver_abort(st: &mut State, why: Abort, token: u64) {
    if crate::tr3::rec::primary_on() {
        v3::abort(st, why, token);
        return;
    }
    record::abort(st, why, token);
    finish_outcome(st);
}

/// The recorder VTABLE with the pipeline attached (what [`install_driver`] registers).
pub const DRIVER_VTABLE: RecVTable = RecVTable {
    step: driver_step,
    abort: driver_abort,
};

/// Registers the driver for the process: the VM's recorder VTABLE and the cache's default recorder entry (first
/// registration wins; a test that installed its own recorder first is not disturbed).
pub fn install_driver() -> bool {
    jit_hooks::set_type_mt_hook(cache::type_mt_changed);
    jit_hooks::set_upval_hook(cache::upval_changed);
    jit_hooks::set_closure_free_hook(cache::uvk_closure_freed);
    let a = jit_hooks::install_rec(DRIVER_VTABLE);
    let b = cache::install_recorder(driver_start);
    cache::install_side_recorder(driver_start_side);
    a && b
}

/// Makes `st` use the driver's recorder entry (tests: the process-wide default is installed only when the environment
/// switches traces on).
pub fn attach_driver(st: &mut State) {
    jit_hooks::set_type_mt_hook(cache::type_mt_changed);
    jit_hooks::set_upval_hook(cache::upval_changed);
    jit_hooks::set_closure_free_hook(cache::uvk_closure_freed);
    cache::set_starter(st, Some(driver_start));
    cache::set_side_starter(st, Some(driver_start_side));
}

fn finish_outcome(st: &mut State) {
    let Some((tok, out)) = record::take_outcome() else {
        return;
    };
    let Some(act) = ACTIVE.with(|a| {
        let mut a = a.borrow_mut();
        match &*a {
            Some(x) if x.token == tok => a.take(),
            _ => None,
        }
    }) else {
        return; // not the driver's recording (a test recorder), or a stale outcome
    };
    let end_why = match &out {
        RecOutcome::Aborted(why) => abort_name(*why),
        RecOutcome::Closed(_) => "closed",
    };
    // (section 160R: the recording ended at the `snapwaste` cap: its prototype remembers the overflow)
    if record::take_snapwaste() && !act.side {
        cache::snap_overflow_note(st, act.id);
    }
    let (rec_ins, rec_steps) = phase::rec_end(end_why, act.side);
    #[cfg(feature = "jit-knobs")]
    if costlog::on() {
        let (no, line, pc) = cache::rec_desc(st, act.id).unwrap_or((0, 0, 0));
        costlog::rec_done(no, act.side, end_why, rec_ins, rec_steps, line, pc);
    }
    if act.verbose >= 2 {
        let (sn, ni) = match &out {
            RecOutcome::Closed(r) => (r.ir.snaps.len(), r.ir.ins.len()),
            _ => (0, 0),
        };
        eprintln!(
            "[trace] --- rec end {end_why} steps {rec_steps} ins {rec_ins} snaps {sn} irins {ni} side {}",
            u8::from(act.side)
        );
    }
    match out {
        RecOutcome::Aborted(why) if act.side && record::take_retf_used() => {
            cache::abort_retf(st, act.id, abort_name(why));
        }
        RecOutcome::Aborted(why) => match why {
            // section 130V: the v2 recorder met a form it does not cover: the old recorder records the head / exit at its next trigger, no penalty
            AbortReason::V2Nyi => cache::abort_v2(st, act.id),
            AbortReason::Unstable => cache::abort_unstable(st, act.id),
            AbortReason::Reroot if !act.side => cache::abort_reroot(st, act.id),
            AbortReason::FnShort if !act.side => {
                cache::abort_recording(st, act.id, "FnShort", unchangeable(why));
            }
            w => cache::abort_recording(
                st,
                act.id,
                abort_name(w),
                if act.side {
                    side_unchangeable(w)
                } else {
                    unchangeable(w)
                },
            ),
        },
        RecOutcome::Closed(rec) => {
            // section 92.1: a constrained re-record of a peeled root that would not peel is dropped like one that completed the avoided prefix (a rolled
            // loop has no pre-roll: the probation of `rerootchk` never sees it, and the old peeled root was the better trace)
            // (section 94.2: not a function root: it never peels, every re-record would be dropped)
            if !act.side
                && !rec.ir.fn_root
                && cache::reroot_pending(st, act.id)
                && !opt_loop::peelable(&rec.ir, crate::rt::trace_config(st).limits.hdrlib)
            {
                cache::abort_reroot(st, act.id);
                return;
            }
            // section 59 (`reroot`): remember the path (the rule compares a root's path with its side trace's); a closed root recording ends its head's constraint
            cache::reroot_closed(
                st,
                act.id,
                act.side,
                &rec.path,
                &rec.path_proto,
                &rec.path_depth,
            );
            // section 38 (`deepprobe`): a deep site picks the iteration its root is recorded on (the longest of its probes)
            if !act.side
                && cache::deep_probe_drop(
                    st,
                    act.id,
                    u32::try_from(rec.path.len()).unwrap_or(u32::MAX),
                )
            {
                return;
            }
            // section 101.1 (`tailf0` bit 2): a side recording that starts at the `TAILCALL` (a function root's final exit), does not pop and
            // ends in a stitch at a C call inside the callee is refused as before the knob (`LeaveFrame`, an empty side): an extra transition
            // without the return it was for (real_dis_mips; stream_closures' TAILF sides end at once and keep their gain)
            if act.side
                && rec.tailf0_first
                && rec.stitch_use & 2 != 0
                && crate::rt::trace_config(st).limits.tailf0 & 4 != 0
                && rec.ir.segs.last().map_or(0, |g| g.pops) == 0
            {
                if act.verbose >= 2 {
                    eprintln!("[trace] --- tailf0: TAILF without a pop refused");
                }
                let why = AbortReason::LeaveFrame;
                cache::abort_recording(st, act.id, abort_name(why), side_unchangeable(why));
                return;
            }
            // (what the error handling below reads of the recording, which the pipeline consumes)
            let has_segs = !rec.ir.segs.is_empty();
            // (section 131B.2, `hdrbar` bit 4: a root whose peel across barriers the loop pass declines marks its head, see the end of the pipeline)
            opt_loop::take_declined();
            let unrolled = rec.ir.rec_call.is_some_and(|rc| rc.ninl != 0);
            let res = pipeline(st, &act, *rec);
            if opt_loop::take_declined() && !act.side && act.opts.hdrbar & 16 != 0 {
                cache::head_mark_nopeel(st, act.id);
            }
            if let Err(e) = res {
                if act.verbose >= 2 {
                    eprintln!("[trace] --- pipeline: {}", e.detail);
                }
                // (section 160R: the front end ran out of snapshots: the prototype remembers it like the cap)
                if !act.side && e.detail == "too many snapshots" {
                    cache::snap_overflow_note(st, act.id);
                }
                match e.kind {
                    Fail::Abort(why) if act.side && has_segs => {
                        cache::abort_retf(st, act.id, abort_name(why));
                    }
                    // E1: an unrolled trace that the pipeline refuses is an unroll failure (the policy counts it; `k = 1` may compile)
                    Fail::Abort(_) if unrolled => {
                        cache::abort_recording(st, act.id, "Unroll", false);
                    }
                    Fail::Abort(why) => {
                        let u = if act.side {
                            side_unchangeable(why)
                        } else {
                            unchangeable(why)
                        };
                        cache::abort_recording(st, act.id, abort_name(why), u);
                    }
                    // `install` already finished the recording (aborted it with its own reason)
                    Fail::Done => {}
                }
            }
        }
    }
}

enum Fail {
    /// Abort the recording (counted, penalty per TR21).
    Abort(AbortReason),
    /// The recording is already finished (`install` aborted it, or the trace was flushed).
    Done,
}

struct PipeErr {
    kind: Fail,
    detail: String,
}

fn abort_err(why: &'static str, detail: impl Into<String>) -> PipeErr {
    PipeErr {
        kind: Fail::Abort(AbortReason::Compile(why)),
        detail: detail.into(),
    }
}

/// The optimisation passes after recording (6): `fold` and `cse` run inside the recorder's builder
/// ([`RecCfg::fold`] / [`RecCfg::cse`]); P7's loop / forwarding / bounds-check passes are one line each in this list.
type Pass = fn(&mut Recorded, &TraceOpts) -> Result<(), String>;
/// The post-recording passes, in order. `entry_checks` and `split_type_snaps` are the PI passes that give the rolled
/// layout the entry / type-guard structure 3.3 relies on (see their documentation); P7 adds its passes here.
const PASSES: &[(&str, Pass)] = &[
    ("sink", sink::run),
    ("entry_checks", entry_checks),
    ("loop", opt_loop::run),
    ("split_type_snaps", split_type_snaps),
    ("relaxstr", relaxstr),
    ("farrdup", farrdup),
    ("tbar_coalesce", tbar_coalesce),
];

/// Section 116.4 (`farr`): a clear of the float-array bit (`ATOUCH` without a guard) of a table that an earlier clear of the same ref already
/// cleared, or whose array part a checked `ALOAD` found to hold a value that is neither a float nor nil (the invariant says such a table has no
/// bit), with nothing in between that could set the bit again (only [`ir::farr_safe`] instructions and other clears; not across the `LOOP`),
/// is marked [`ir::FARR_CLR_DUP`] and assembles to nothing. The recorder's own deduplication sees different refs where the
/// forwarding of the later passes finds one table (`self.v[i] = ...; self.v[j] = ...`: two `HLOAD`s become one).
fn farrdup(rec: &mut Recorded, _opts: &TraceOpts) -> Result<(), String> {
    use ir::{TOp, F_GUARD};
    if rn_core::table::BITFARR == 0 {
        return Ok(());
    }
    // the table of an array slot ref: `AREF (FLOAD t array) index`
    let table_of = |ir: &ir::TraceIr, aref: ir::Ref| -> Option<ir::Ref> {
        if !ir::TraceIr::is_ins(aref) {
            return None;
        }
        let ar = ir.at(aref);
        if ar.op != TOp::Aref || !ir::TraceIr::is_ins(ar.a) {
            return None;
        }
        let fl = ir.at(ar.a);
        (fl.op == TOp::Fload && fl.b == ir::Field::Array as ir::Ref).then_some(fl.a)
    };
    // tables cleared, or proven not to be float arrays (a checked load found a value that is neither a float nor nil in their array part),
    // since the last instruction that may set the bit again
    let mut live: Vec<ir::Ref> = Vec::new();
    for k in 0..rec.ir.ins.len() {
        let ins = rec.ir.ins[k];
        if ins.op == TOp::Atouch && ins.flags & F_GUARD == 0 {
            if live.contains(&ins.a) {
                rec.ir.ins[k].aux = ir::FARR_CLR_DUP;
            } else {
                live.push(ins.a);
            }
        } else if ins.op == TOp::Aload
            && ins.flags & F_GUARD != 0
            && (!matches!(ins.t, ir::Ty::Num | ir::Ty::Nil) || mutants::active("farrdup_load_any"))
        {
            if let Some(t) = table_of(&rec.ir, ins.a) {
                if !live.contains(&t) {
                    live.push(t);
                }
            }
        } else if ins.op == TOp::Loop
            || (!ir::farr_safe(&ins) && !mutants::active("farrdup_across_call"))
        {
            live.clear();
        }
    }
    Ok(())
}

/// Wave 31: coalesce repeated table write barriers (`TOp::Tbar` with `aux & 1 == 0`) on the same table ref within a GC-free region
/// (no `!header_safe` op, `POLL`, `BUDGET`, or `LOOP` in between). If the same `(table, val)` repeats, the duplicate is marked
/// [`ir::TBAR_DUP`]; if different values are stored into the same table, the first barrier is upgraded to [`ir::TBAR_TAB_ONLY`]
/// (skip the value colour test, gray the table whenever black) and all subsequent barriers on that table in the region are marked
/// [`ir::TBAR_DUP`].
fn tbar_coalesce(rec: &mut Recorded, opts: &TraceOpts) -> Result<(), String> {
    use ir::{TOp, TBAR_DUP, TBAR_TAB_ONLY};
    if opts.tbardedupe & 1 == 0 || mutants::any_active() {
        return Ok(());
    }
    let collectable = |t: ir::Ty| {
        matches!(
            t,
            ir::Ty::ShrStr
                | ir::Ty::LngStr
                | ir::Ty::Tab
                | ir::Ty::Lcf
                | ir::Ty::Ccl
                | ir::Ty::Udata
                | ir::Ty::Thread
        )
    };
    let mut seen: Vec<(ir::Ref, usize, ir::Ref)> = Vec::new();
    for k in 0..rec.ir.ins.len() {
        let ins = rec.ir.ins[k];
        if ins.op == TOp::Tbar {
            if ins.aux & 1 != 0 || ins.aux & TBAR_DUP != 0 || !collectable(rec.ir.ty_of(ins.b)) {
                continue;
            }
            if let Some(&(_, first_k, first_v)) = seen.iter().find(|&&(t, _, _)| t == ins.a) {
                rec.ir.ins[k].aux |= TBAR_DUP;
                if ins.b != first_v {
                    rec.ir.ins[first_k].aux |= TBAR_TAB_ONLY;
                }
            } else {
                seen.push((ins.a, k, ins.b));
            }
        } else if !opt_mem::header_safe(ins.op)
            || matches!(ins.op, TOp::Poll | TOp::Budget | TOp::Loop)
        {
            seen.clear();
        }
    }
    Ok(())
}

/// N5: string loads that do not specialise on the short / long variant. `ALOAD` / `HLOAD` type checks of a string (`ShrStr` or
/// `LngStr` by what the recording saw) compare the full tag, so a table whose strings straddle `LUAI_MAXSHORTLEN` made the
/// guard fail on every other load (a 30x cliff, bench/lj/cliff_mixed_strings.lua). A loaded string whose **every use** is a
/// plain snapshot slot (the interpreter state at an exit), or a `PHI` that is itself such a value, never has its variant
/// observed by the trace: the guard then checks "some string" (`F_ANYSTR`, tag with the variant bit masked) and the restore
/// reads the tag from the object header. Any other use (`Tlen`: `shrlen` / `u.len`, string equality: interned or not,
/// table keys, stores, concatenation, helper calls, the writeback, sunk fields) keeps the exact guard. Greatest fixed point: a
/// load stays relaxed only while all its `PHI` users do.
fn relaxstr(rec: &mut Recorded, opts: &TraceOpts) -> Result<(), String> {
    use ir::{aux_bits, TOp, Ty, F_ANYSTR, F_GUARD, F_OBS, REF_BIAS, SNAP_PSEUDO, SNAP_SUNK_ANY};
    if !opts.relaxstr {
        return Ok(());
    }
    let any_use = mutants::active("relaxstr_any_use");
    let ir = &mut rec.ir;
    let is_str = |t: Ty| matches!(t, Ty::ShrStr | Ty::LngStr);
    let idx = |r: ir::Ref| usize::from(r - REF_BIAS);
    // candidates: checked string loads and the string PHIs (skip allocating `cand` when there are none)
    let is_cand = |ins: &ir::Ins| {
        is_str(ins.t)
            && match ins.op {
                TOp::Aload | TOp::Hload => {
                    ins.flags & F_GUARD != 0
                        && (ins.flags & F_OBS == 0 || any_use)
                        && aux_bits(ins.aux) & 1 != 0
                        && aux_bits(ins.aux) & 2 == 0
                }
                TOp::Phi => true,
                _ => false,
            }
    };
    if !ir.ins.iter().any(is_cand) {
        return Ok(());
    }
    let n = ir.ins.len();
    let mut cand: Vec<bool> = ir.ins.iter().map(is_cand).collect();
    // uses that keep the exact variant (and everything a PHI user drags along)
    let mut changed = true;
    while changed {
        changed = false;
        let mut need = vec![false; n];
        for (j, ins) in ir.ins.iter().enumerate() {
            let (ra, rb) = ins.op.ref_operands();
            let ops = [
                if ra { ins.a } else { ir::NOREF },
                if rb { ins.b } else { ir::NOREF },
                ins.third().unwrap_or(ir::NOREF),
            ];
            for r in ops {
                if !ir::TraceIr::is_ins(r) {
                    continue;
                }
                let x = idx(r);
                // a PHI of a candidate PHI-or-load is the only consumer that keeps a value relaxed
                if !(ins.op == TOp::Phi && cand[j]) {
                    need[x] = true;
                }
            }
        }
        for e in &ir.snapmap {
            if (e.flags & SNAP_SUNK_ANY != 0 || e.slot >= SNAP_PSEUDO) && ir::TraceIr::is_ins(e.r) {
                need[idx(e.r)] = true;
            }
        }
        for e in &rec.writeback {
            if ir::TraceIr::is_ins(e.r) {
                need[idx(e.r)] = true;
            }
        }
        for x in 0..n {
            if cand[x] && need[x] && !any_use {
                cand[x] = false;
                changed = true;
            }
        }
    }
    // a PHI is relaxed only with both inputs candidates or non-candidates that are strings (a non-load input keeps its static type,
    // the restore reads the tag of the object anyway)
    for x in 0..n {
        if cand[x] {
            ir.ins[x].flags |= F_ANYSTR;
        }
    }
    Ok(())
}

/// Moves every checked `SLOAD` (the trace's live-in type checks) to the start of the iteration, right behind `POLL` and
/// `BUDGET`, and gives them all the *entry snapshot* (empty map at `H`, `Land::Pre`, `refund = n`: the state before the
/// iteration, after the charge). Sound in the rolled layout because a slot is read from the stack only until it is
/// first written, so its `SLOAD` observes the iteration's entry value wherever it sits, and a failing check at the
/// start leaves through the same state as the iteration's own first instruction would.
///
/// Why: the recorder puts each `SLOAD` at its first use, with a snapshot that holds every slot written before it (the
/// temporaries of earlier instructions). Such an exit is not an *entry check* for the assembler (empty map, 3.3), so
/// the free-peel bookkeeping (`pending` / `entry_fail`) never applied to it, and a live-in whose type differs at
/// every entry (`type_entry`: `local a = 0` that turns float) was counted as a hot type-guard exit and re-recorded
/// forever. With the check at the entry, persistent failures are handled by the entry-failure rule of 3.3 instead.
#[derive(Default)]
struct EntryChkScratch {
    moved: Vec<usize>,
    order: Vec<usize>,
    is_moved: Vec<bool>,
    newidx: Vec<usize>,
    ents: Vec<ir::SnapEntry>,
    old_ins: Vec<ir::Ins>,
}

thread_local! {
    static ENTRY_CHK_POOL: std::cell::Cell<Option<Box<EntryChkScratch>>> = const { std::cell::Cell::new(None) };
}

fn entry_checks(rec: &mut Recorded, opts: &TraceOpts) -> Result<(), String> {
    let mut sc = ENTRY_CHK_POOL.with(|c| c.take()).unwrap_or_default();
    let res = entry_checks_with(rec, opts, &mut sc);
    if sc.order.capacity() <= 32768 {
        sc.moved.clear();
        sc.order.clear();
        sc.is_moved.clear();
        sc.newidx.clear();
        sc.ents.clear();
        sc.old_ins.clear();
        ENTRY_CHK_POOL.with(|c| c.set(Some(sc)));
    }
    res
}

fn entry_checks_with(
    rec: &mut Recorded,
    opts: &TraceOpts,
    sc: &mut EntryChkScratch,
) -> Result<(), String> {
    use ir::{aux_bits, guard_aux, TOp, F_GUARD, REF_BIAS};
    let ir = &mut rec.ir;
    if ir.loop_at.is_some() {
        return Ok(()); // peeled layouts (P7) have their own entry segment
    }
    // (section 81.2, `eflazy`: a slot whose entry check failed persistently at this head keeps its check at its first use)
    let lazy = |i: &ir::Ins| {
        usize::from(i.a) < 64
            && opts.eflazy & (1u64 << i.a) != 0
            && !mutants::active("eflazy_ignored")
    };
    let checked = |i: &ir::Ins| {
        i.op == TOp::Sload && i.flags & F_GUARD != 0 && aux_bits(i.aux) & 1 != 0 && !lazy(i)
    };
    // POLL and BUDGET first. A side trace entered with carried values starts with its carried loads (unchecked, position-less: they have no code); they
    // belong to the prefix too, or the checks would be moved in front of the `BUDGET` charge, and a failing check there would leave with `refund = n`
    // for a charge that was never made (the budget word grows by `n`: 5.4 `r1_live_flip [on2 budget=200]` was 168 instructions short)
    // (section 52: in front of the `BUDGET` of a side trace stand its replay, `XLOAD`s and `TVIRT`s, or the unchecked loads a reverted replay leaves,
    // `sink::revert_replay`: they belong to the prefix, the checks go behind the charge as above. Only in front of the charge: a `TVIRT` behind it is an
    // allocation of the iteration, which a failing check must not have charged)
    let mut charged = false;
    let p = ir
        .ins
        .iter()
        .take_while(|i| {
            let pre_replay = !charged
                && (matches!(i.op, TOp::Xload | TOp::Tvirt | TOp::Kptr)
                    || (i.op == TOp::Sload && i.flags & F_GUARD == 0 && aux_bits(i.aux) == 0));
            charged |= i.op == TOp::Budget;
            matches!(i.op, TOp::Poll | TOp::Budget)
                || pre_replay
                || (i.op == TOp::Sload
                    && aux_bits(i.aux) & ir::SLOAD_CARRIED != 0
                    && !mutants::active("entry_checks_before_budget"))
        })
        .count();
    // (N2b: only the loads before the first `RETF` are entry values: later ones read the caller's frame)
    let first_retf = if ir.segs.is_empty() || mutants::active("retf_entry_checks_past") {
        ir.ins.len()
    } else {
        ir.ins
            .iter()
            .position(|i| i.op == TOp::Retf)
            .unwrap_or(ir.ins.len())
    };
    // (section 88.3: the loads it leaves at their first use are marked, so that their guards are body exits, see `ir::SLOAD_LAZY`)
    {
        for i in p..first_retf {
            let ins = &ir.ins[i];
            if ins.op == TOp::Sload
                && ins.flags & F_GUARD != 0
                && aux_bits(ins.aux) & 1 != 0
                && lazy(ins)
            {
                let bits = aux_bits(ins.aux) | ir::SLOAD_LAZY;
                ir.ins[i].aux = guard_aux(ir::aux_snap(ins.aux), bits);
            }
        }
    }
    sc.moved.clear();
    sc.moved
        .extend((p..first_retf).filter(|&i| checked(&ir.ins[i])));
    if sc.moved.is_empty() {
        return Ok(());
    }
    // Keep static-tag SLOADs ahead of `SLOAD_ANYNUM` checks so `lead_run_ex` (`e2`/`e2n`) covers every static entry guard.
    sc.moved
        .sort_by_key(|&i| u8::from(aux_bits(ir.ins[i].aux) & ir::SLOAD_ANYNUM != 0));
    let es = match rec.entry_snap {
        Some(e) => e,
        None => {
            let s = ir::Snap {
                pc: ir.head.1,
                land: ir::Land::Pre,
                refund: rec.n as i32,
                ..ir::Snap::default()
            };
            // (a side trace entered with carried values: the stack holds nothing for them, so the entry snapshot names them like snapshot 0 does, or
            // a failing check would resume the interpreter with stale slots; the recorder's `carry_entry_snap_bare` is the same rule. The mutant
            // `entry_checks_before_budget` restores both halves of the old behaviour: the bare snapshot alone is not observable, see docs/JIT_TRACE.md section 23)
            sc.ents.clear();
            if !(ir.carry_in.is_empty() && !ir.resink)
                && !mutants::active("entry_checks_before_budget")
            {
                sc.ents.extend_from_slice(ir.snap_entries(0));
            }
            let e = ir.snapshot(s, &sc.ents);
            rec.snap_step.push(0);
            rec.entry_snap = Some(e);
            e
        }
    };
    for &i in &sc.moved {
        let bits = aux_bits(ir.ins[i].aux);
        ir.ins[i].aux = guard_aux(es, bits);
    }
    // new order: the prefix, the checks, everything else
    sc.order.clear();
    sc.order.extend(0..p);
    sc.order.extend(sc.moved.iter().copied());
    // (T2: a mask, not `moved.contains` per instruction: that was quadratic in long recordings)
    sc.is_moved.clear();
    sc.is_moved.resize(ir.ins.len(), false);
    for &i in &sc.moved {
        sc.is_moved[i] = true;
    }
    sc.order
        .extend((p..ir.ins.len()).filter(|&i| !sc.is_moved[i]));
    if sc.order.iter().copied().eq(0..ir.ins.len()) {
        return Ok(());
    }
    sc.newidx.clear();
    sc.newidx.resize(sc.order.len(), 0);
    for (n, &o) in sc.order.iter().enumerate() {
        sc.newidx[o] = n;
    }
    let newidx = &sc.newidx;
    let map = |r: ir::Ref| -> ir::Ref {
        if r >= REF_BIAS {
            REF_BIAS + newidx[usize::from(r - REF_BIAS)] as ir::Ref
        } else {
            r
        }
    };
    std::mem::swap(&mut sc.old_ins, &mut ir.ins);
    ir.ins.clear();
    ir.ins.reserve(sc.old_ins.len());
    for &o in &sc.order {
        let mut i = sc.old_ins[o];
        let (ra, rb) = i.op.ref_operands();
        if ra {
            i.a = map(i.a);
        }
        if rb {
            i.b = map(i.b);
        }
        if let Some(v) = i.third() {
            i.aux = i.aux_with_third(map(v));
        }
        i.prev = map(i.prev);
        ir.ins.push(i);
    }
    for e in &mut ir.snapmap {
        e.r = map(e.r);
    }
    for e in &mut rec.writeback {
        e.r = map(e.r);
    }
    if let Some(l) = ir.loop_at.as_mut() {
        *l = map(*l);
    }
    Ok(())
}

/// Gives every `ALOAD` / `ULOAD` type check its own snapshot (a copy of its instruction's). The recorder shares one
/// snapshot between all guards of an instruction (TR3a), and exits are counted and classified per snapshot, so the
/// bounds and metatable guards of `t[i]` made its element type check look like any other exit: the hot type-guard
/// rule of 3.3 (flush and re-record from the observed types) never fired for `type_late`. A guard that is the only
/// user of its snapshot keeps it.
fn split_type_snaps(rec: &mut Recorded, _opts: &TraceOpts) -> Result<(), String> {
    use ir::{aux_bits, aux_snap, guard_aux, TOp, F_GUARD};
    let ir = &mut rec.ir;
    let nsnaps = ir.snaps.len();
    let mut users = vec![0u32; nsnaps];
    for i in &ir.ins {
        if i.flags & F_GUARD != 0 {
            users[aux_snap(i.aux) as usize] += 1;
        }
    }
    for n in 0..ir.ins.len() {
        let i = ir.ins[n];
        let tc = matches!(i.op, TOp::Aload | TOp::Uload | TOp::Hload)
            && i.flags & F_GUARD != 0
            && aux_bits(i.aux) & 1 != 0;
        if !tc {
            continue;
        }
        let s = aux_snap(i.aux);
        if users[s as usize] <= 1 {
            continue;
        }
        if ir.snaps.len() >= ir::MAX_SNAPS - 1 {
            return Err("too many snapshots".into());
        }
        let src = ir.snaps[s as usize];
        let entries: Vec<ir::SnapEntry> = ir.snap_entries(s).to_vec();
        let links: Vec<ir::FrameLink> = snap::frame_links(ir, s).to_vec();
        // the new snapshot is the last one, so its frame links go last too (links are in snapshot order)
        let ns = ir.snapshot(src, &entries);
        ir.frames.extend(links);
        rec.snap_step.push(rec.snap_step[s as usize]);
        users[s as usize] -= 1;
        ir.ins[n].aux = guard_aux(ns, aux_bits(i.aux));
    }
    Ok(())
}

/// The prototypes a trace names (its root and inlined callees) with their tier-1 pc label cells. Section 115C: the cells are read when an
/// exit asks (`TrProto::pc_cells`, rewritten only by a tier-1 version install, which no trace pipeline runs), not copied one address per
/// pc into a table per prototype and compile; the list is a reused per-thread vector searched linearly (a trace names a few prototypes).
struct Res {
    /// `(prototype key, its data, its pc label cells, the number of pcs that have a label)`.
    protos: Vec<(usize, ProtoInfoR, *const std::cell::Cell<usize>, usize)>,
}

thread_local! {
    /// Section 115C: the vector of the last pipeline's [`Res`], reused by the next.
    static RES_POOL: std::cell::Cell<Vec<(usize, ProtoInfoR, *const std::cell::Cell<usize>, usize)>> =
        const { std::cell::Cell::new(Vec::new()) };
}

impl Res {
    fn new() -> Res {
        let mut protos = RES_POOL.with(std::cell::Cell::take);
        protos.clear();
        Res { protos }
    }
    fn find(
        &self,
        key: usize,
    ) -> Option<&(usize, ProtoInfoR, *const std::cell::Cell<usize>, usize)> {
        self.protos.iter().find(|p| p.0 == key)
    }
}

impl Drop for Res {
    fn drop(&mut self) {
        let v = std::mem::take(&mut self.protos);
        RES_POOL.with(|c| c.set(v));
    }
}

impl Resolver for Res {
    fn proto(&self, key: ir::ProtoKey) -> Option<ProtoInfoR> {
        self.find(key.0).map(|p| p.1)
    }
    fn land_addr(&self, key: ir::ProtoKey, pc: u32, _land: ir::Land) -> Option<u64> {
        let p = self.find(key.0)?;
        // (MUTANT `res115_pc_next`: the cell of the next pc)
        let pc = pc + u32::from(mutants::active("res115_pc_next") && (pc as usize) + 1 < p.3);
        if pc as usize >= p.3 {
            return None;
        }
        // SAFETY: `p.2` points at the `p.3` (or more) pc label cells of a prototype the trace names; the prototype and its record live while
        // the pipeline runs (the root's closure is running, the callees are registered dependencies).
        match unsafe { (*p.2.add(pc as usize)).get() } {
            0 => None,
            a => Some(a as u64),
        }
    }
}

/// R1 (`regcarry`): makes every snapshot a root's guard-free second entry can leave through *dense* in the slots of the leading `SLOAD` run. A link that
/// enters the root behind the run (`HeadData::e3`) hands the run's values over in registers and does not write the stack, so the stack slots of those
/// values may be stale from there on: each snapshot used by a guard behind the run gets a `SNAP_CARRY` entry (slot -> the unmodified `SLOAD`) for every
/// carried slot it does not name itself, and the exit restores it (tag and payload) like any other entry. Carried slots are the run's `Int` / `Num` / table
/// slots that no `SSTORE` of the trace writes (an `SSTORE`d slot is omitted from snapshots because the stack holds its value: that would not be the
/// `SLOAD`'s). Returns the carried slots (also in `ir.carry`); a trace with a snapshot shared by a guard of the run and a later one is left alone.
fn carry_dense(ir: &mut ir::TraceIr, min: usize, live: bool) -> Vec<u16> {
    use ir::{aux_snap, SnapEntry, TOp, Ty, F_GUARD, REF_BIAS, SNAP_CARRY};
    ir.carry.clear();
    if ir.loop_at.is_none() {
        return Vec::new();
    }
    let Some((end, req)) = exit::lead_run(ir) else {
        return Vec::new();
    };
    let stored: Vec<u16> = ir
        .ins
        .iter()
        .filter(|i| i.op == TOp::Sstore)
        .map(|i| i.aux as u16)
        .collect();
    let mut slots: Vec<(u16, ir::Ref)> = Vec::new();
    for (k, &(slot, ty)) in req.iter().enumerate() {
        if matches!(ty, Ty::Int | Ty::Num | Ty::Tab) && !stored.contains(&slot) {
            slots.push((slot, REF_BIAS + (2 + k) as u16));
        }
    }
    // a dense entry keeps its `SLOAD`'s value live up to the last guard: carry only the values the trace keeps live anyway (used inside the loop body, which
    // holds them across the back-edge, or at or behind its last guard); the others would cost register pressure (spills) in every iteration
    // (section 135C: a root with too few candidates is decided before the uses are walked: the filter below only drops)
    if live && slots.len() >= min {
        let last_guard = ir
            .ins
            .iter()
            .rposition(|i| i.flags & F_GUARD != 0)
            .unwrap_or(0);
        let loop_idx = ir.loop_at.map(|r| usize::from(r - REF_BIAS));
        let fused = vec![false; ir.ins.len()];
        // (section 135C: the last use per instruction in a flat table, `u32::MAX`: none; it was a hash map written per operand)
        let mut last_use: Vec<u32> = vec![u32::MAX; ir.ins.len()];
        for i in 0..ir.ins.len() {
            for r in ra::operand_refs(ir, &fused, i) {
                if ir::TraceIr::is_ins(r) {
                    if let Some(u) = last_use.get_mut(usize::from(r - REF_BIAS)) {
                        *u = i as u32;
                    }
                }
            }
        }
        slots.retain(|&(_, r)| {
            last_use.get(usize::from(r - REF_BIAS)).is_some_and(|&u| {
                u != u32::MAX
                    && (u as usize >= last_guard || loop_idx.is_some_and(|l| u as usize > l))
            })
        });
    }
    // a root with few carried values gains too little from a carrying link to pay for the `stale` test on each of its exits
    if slots.len() < min {
        return Vec::new();
    }
    let n = ir.snaps.len();
    // which snapshots are used by guards of the run (index < end) and which behind it
    let (mut before, mut after) = (vec![false; n], vec![false; n]);
    for (k, i) in ir.ins.iter().enumerate() {
        if i.flags & F_GUARD != 0 {
            let s = aux_snap(i.aux) as usize;
            if s < n {
                if k < end {
                    before[s] = true;
                } else {
                    after[s] = true;
                }
            }
        }
    }
    // a snapshot shared by a guard of the run and a later one (the entry snapshot: callee identity guards placed behind the run keep it) is copied for the
    // later guards
    for s in 0..n {
        if before[s] && after[s] {
            let (snap, entries) = (ir.snaps[s], ir.snap_entries(s as u32).to_vec());
            let ns = ir.snapshot(snap, &entries);
            for (k, i) in ir.ins.iter_mut().enumerate() {
                if k >= end && i.flags & F_GUARD != 0 && aux_snap(i.aux) as usize == s {
                    i.aux = ir::guard_aux(ns, ir::aux_bits(i.aux));
                }
            }
            before.push(false);
            after.push(true);
            after[s] = false;
        }
    }
    for s in 0..ir.snaps.len() {
        if !after[s] {
            continue;
        }
        let old: Vec<SnapEntry> = ir.snap_entries(s as u32).to_vec();
        let mut new: Vec<SnapEntry> = slots
            .iter()
            .filter(|&&(slot, _)| !old.iter().any(|e| e.slot == slot))
            .map(|&(slot, r)| SnapEntry {
                slot,
                r,
                flags: SNAP_CARRY,
            })
            .collect();
        if new.is_empty() {
            continue;
        }
        new.extend(old);
        ir.snaps[s].map = (ir.snapmap.len() as u32, new.len() as u16);
        ir.snapmap.extend(new);
    }
    ir.carry = slots.iter().map(|&(s, _)| s).collect();
    ir.carry.clone()
}

/// R1 (half A): a side trace recorded with a carried load for every slot of the parent's exit map keeps only the loads its instructions use. The others
/// (slots it never reads: unchanged, or overwritten before any read) are dropped from the snapshots and the writeback, and the carry entry stores them to the
/// stack from the parent's registers (`TraceIr::carry_store`): the trace is then as sparse as one entered through the plain stub, and the stack is complete
/// behind the carry entry for them. A slot that no snapshot or writeback entry names (a dead temporary pruned by F4) needs no store at all.
fn carry_demote(rec: &mut Recorded, link_snap: Option<u32>) {
    use ir::{aux_bits, TOp, TraceIr, SLOAD_CARRIED};
    let n = rec.ir.ins.len();
    let fused = vec![false; n];
    let mut used = vec![false; n];
    for i in 0..n {
        for r in ra::operand_refs(&rec.ir, &fused, i) {
            if TraceIr::is_ins(r) {
                used[usize::from(r - ir::REF_BIAS)] = true;
            }
        }
    }
    let mut dropped: Vec<(ir::Ref, u16)> = Vec::new();
    // (section 50: one pass over the snapshot entries and the writeback marks the refs named in a slot other than their own; the per-load scan of every
    // snapshot was quadratic in long side traces, which carry links made common)
    let mut copied_in = vec![false; n];
    {
        let mut mark = |e: &ir::SnapEntry| {
            if TraceIr::is_ins(e.r) {
                let k = usize::from(e.r - ir::REF_BIAS);
                if k < n && rec.ir.ins[k].a != e.slot {
                    copied_in[k] = true;
                }
            }
        };
        for s in 0..rec.ir.snaps.len() {
            for e in rec.ir.snap_entries(s as u32) {
                mark(e);
            }
        }
        for e in &rec.writeback {
            mark(e);
        }
    }
    for k in 0..n {
        let i = rec.ir.ins[k];
        let r = ir::REF_BIAS + k as u16;
        // (a copy of the slot's value in another slot (`MOVE`) names the same ref: the load stays)
        let copied = copied_in[k];
        // (a dead numeric temporary at the link's pc stays carried: it is left out of the writeback like F4 leaves it out of a snapshot, so it costs nothing on
        // the hot path, while storing it at the entry would)
        let dead_at_link = link_snap.is_some_and(|ls| {
            rec.ir.prune.as_ref().is_some_and(|pi| {
                let e = ir::SnapEntry {
                    slot: i.a,
                    r,
                    flags: 0,
                };
                pi.drops(&rec.ir.snaps[ls as usize], &e, i.t)
            })
        });
        if i.op == TOp::Sload
            && aux_bits(i.aux) & SLOAD_CARRIED != 0
            && !used[k]
            && !dead_at_link
            && (!copied || mutants::active("carry_demote_copied"))
        {
            dropped.push((r, i.a));
        }
    }
    if dropped.is_empty() {
        return;
    }
    let mut named_in = vec![false; n];
    for e in rec.ir.snapmap.iter().chain(rec.writeback.iter()) {
        if TraceIr::is_ins(e.r) && usize::from(e.r - ir::REF_BIAS) < n {
            named_in[usize::from(e.r - ir::REF_BIAS)] = true;
        }
    }
    for &(r, slot) in &dropped {
        let named = named_in[usize::from(r - ir::REF_BIAS)];
        let Some(p) = rec.ir.carry_in.iter().position(|c| c.0 == slot) else {
            continue;
        };
        let (_, src, tagok) = rec.ir.carry_in.remove(p);
        if named {
            let ty = rec.ir.ins[usize::from(r - ir::REF_BIAS)].t;
            rec.ir.carry_store.push((slot, ty, src, tagok));
        }
    }
    let mut gone_m = vec![false; n];
    for d in &dropped {
        gone_m[usize::from(d.0 - ir::REF_BIAS)] = true;
    }
    let gone = |r: &ir::Ref| {
        TraceIr::is_ins(*r)
            && usize::from(*r - ir::REF_BIAS) < n
            && gone_m[usize::from(*r - ir::REF_BIAS)]
    };
    for s in 0..rec.ir.snaps.len() {
        if !rec.ir.snap_entries(s as u32).iter().any(|e| gone(&e.r)) {
            continue;
        }
        let old = rec.ir.snap_entries(s as u32).to_vec();
        let new: Vec<ir::SnapEntry> = old.into_iter().filter(|e| !gone(&e.r)).collect();
        rec.ir.snaps[s].map = (rec.ir.snapmap.len() as u32, new.len() as u16);
        rec.ir.snapmap.extend(new);
    }
    rec.writeback.retain(|e| !gone(&e.r));
}

/// R1: is `regcarry` on for this state?
fn carry_limit(st: &mut State) -> bool {
    // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
    matches!(
        unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).regcarry },
        1 | 2
    )
}

fn pipeline(st: &mut State, act: &Active, rec: Recorded) -> Result<(), PipeErr> {
    let t0 = phase::now();
    let side = rec.side.is_some();
    phase::set_root(!side);
    // (section 85.0: `RUSTYNAIL_JIT_PIPELOG=1`, one line per pipeline: side, total, front, sinking, root passes, allocator, exits, assembler,
    // encoder, IR instructions, snapshots, snapshot entries, micro-ops, code bytes)
    let log = phase::pipelog();
    const LOGPH: [usize; 7] = [
        phase::FRONT,
        phase::PASS_SINK,
        phase::PASS_OTHER,
        phase::RA,
        phase::EXITS,
        phase::ASM,
        phase::X86,
    ];
    const LOGSZ: [usize; 5] = [
        phase::SZ_INS,
        phase::SZ_SNAPS,
        phase::SZ_SNAPENTS,
        phase::SZ_OPS,
        phase::SZ_BYTES,
    ];
    let snap_log = || -> Vec<u64> {
        LOGPH
            .iter()
            .map(|&p| phase::acc(p))
            .chain(LOGSZ.iter().map(|&k| phase::size_acc(k)))
            .collect()
    };
    let before = if log { snap_log() } else { Vec::new() };
    #[cfg(feature = "jit-knobs")]
    if costlog::on() {
        let kind = if act.side {
            if act.prelude {
                "side_prelude"
            } else {
                "side"
            }
        } else if rec.stitched && rec.side.is_none() {
            "stitched"
        } else if side {
            "root_link"
        } else {
            "root"
        };
        costlog::pipe_begin(kind, rec.ir.ins.len(), rec.ir.snaps.len());
    }
    let r = pipeline_inner(st, act, rec);
    phase::add(phase::PIPELINE, t0);
    #[cfg(feature = "jit-knobs")]
    if costlog::on() {
        costlog::pipe_end(match &r {
            Ok(()) => Ok(()),
            Err(e) => Err(e.detail.as_str()),
        });
    }
    if log && r.is_ok() {
        let d: Vec<String> = snap_log()
            .iter()
            .zip(&before)
            .map(|(a, b)| (a - b).to_string())
            .collect();
        eprintln!(
            "[pipelog] {} {} {}",
            u8::from(side),
            phase::now().wrapping_sub(t0),
            d.join(" ")
        );
    }
    phase::set_root(false);
    if side {
        phase::add(phase::PIPE_SIDE, t0);
    }
    r
}

/// The passes of [`pipeline_inner`] before register allocation (sinking, the root passes or the side-trace subset, forwarding, the carry
/// rules, presizing), on `rec` in place.
fn pipeline_front(
    st: &mut State,
    act: &Active,
    rec: &mut Recorded,
    link_root: bool,
    stitched: bool,
) -> Result<(), PipeErr> {
    let opts = &act.opts;
    let side = rec.side;
    let rec = &mut *rec;
    let mut pt = phase::p0();
    // F2a: a side trace is a straight rolled segment: no entry-check hoisting, no peeling (it has no loop), no type
    // snapshot splitting (its type-guard exits keep the prototype's rule, see `cache::exit_hot`)
    if side.is_some() || stitched {
        // BUNDLE-5 (`sinkside`): allocation sinking is the one pass of the list that also runs on side and stitched traces
        let t0 = phase::now();
        // Section 202BK: a side trace that starts its own lazy region (`side_region`) has the checked entry (`idfold` / `midfold`), which fails
        // through `entry_fail` like the room checks: it replays nothing (the tables the parent's exit leaves in its replay words would not be restored).
        // Section 207BP: defensive; no program of the trace suites reaches it (docs/JIT_TRACE.md 207BP.1), so it has no mutant.
        if act.side_region && !rec.ir.replay.is_empty() {
            sink::drop_replay(rec).map_err(|e| abort_err("pass", e))?;
        }
        let r = sink::run(rec, opts).map_err(|e| abort_err("pass", e));
        phase::add(phase::PASS_SINK, t0);
        r?;
    }
    pt = phase::p1(0, pt);
    if side.is_none() && !stitched {
        for (name, pass) in PASSES {
            let t0 = phase::now();
            let r = pass(rec, opts).map_err(|e| abort_err("pass", e));
            phase::add(
                if *name == "sink" {
                    phase::PASS_SINK
                } else {
                    phase::PASS_OTHER
                },
                t0,
            );
            r?;
        }
    } else if link_root || stitched {
        entry_checks(rec, opts).map_err(|e| abort_err("pass", e))?;
        split_type_snaps(rec, opts).map_err(|e| abort_err("pass", e))?;
    } else if side.is_some_and(|s| s.start_rem == 0 && !s.frameful) {
        // a side trace that starts at a pre-count (head) label gets its live-in type checks hoisted to the start like a
        // rolled root (the pass builds the entry snapshot at that label); one that starts mid-block keeps the checks
        // at their first use
        entry_checks(rec, opts).map_err(|e| abort_err("pass", e))?;
    }
    pt = phase::p1(if side.is_none() && !stitched { 32 } else { 1 }, pt);
    if side.is_some() || stitched {
        // H1: forwarding / load CSE on the rolled segment of a side or stitched trace
        opt_loop::run_fwd_ex(rec, opts, !act.side).map_err(|e| abort_err("pass", e))?;
        // section 116.4: the duplicate clears of the float-array bit after the forwarding
        farrdup(rec, opts).map_err(|e| abort_err("pass", e))?;
    }
    pt = phase::p1(2, pt);
    // R1: dense snapshots for a root that a carrying link can enter
    let carry_on = side.is_none()
        && !stitched
        && !act.prelude
        // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
        && matches!(unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).regcarry }, 1 | 3);
    if carry_on {
        // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
        let lim = unsafe { &(*crate::rt::data_ptr(st)).tr.cfg.limits };
        carry_dense(&mut rec.ir, lim.carrymin as usize, lim.carrylive != 0);
    }
    if side.is_some() && !rec.ir.carry_in.is_empty() {
        carry_demote(
            rec,
            side.filter(|si| !si.no_link && !si.frame_link)
                .map(|si| si.link_snap),
        );
    }
    if let Some(si) = side.filter(|_| !rec.ir.carry_in.is_empty() || !rec.ir.carry_store.is_empty())
    {
        // the writeback stores the slots the parent's exit left stale too (carried loads stand for them); the dead numeric temporaries among them are left
        // out like F4 leaves them out of a snapshot at the link's pc
        if !si.no_link && !si.frame_link {
            if let Some(pi) = rec.ir.prune.clone() {
                let ls = rec.ir.snaps[si.link_snap as usize];
                let ir = &rec.ir;
                let carried = |r: ir::Ref| {
                    ir::TraceIr::is_ins(r) && {
                        let i = ir.at(r);
                        i.op == ir::TOp::Sload && ir::aux_bits(i.aux) & ir::SLOAD_CARRIED != 0
                    }
                };
                let keep: Vec<bool> = rec
                    .writeback
                    .iter()
                    .map(|e| {
                        !(carried(e.r)
                            && (pi.drops(&ls, e, ir.ty_of(e.r))
                                || mutants::active("carry_wb_prune_live")))
                    })
                    .collect();
                let mut k = keep.into_iter();
                rec.writeback.retain(|_| k.next().unwrap_or(true));
            }
        }
    }
    // P1: presized insertion groups (the notes are cleared either way: a NEWREF keeps its plain helper form)
    let groups = presize::run(&mut rec.ir);
    presize::GROUPS.fetch_add(groups as u64, std::sync::atomic::Ordering::Relaxed);
    phase::p1(3, pt);
    Ok(())
}

/// Section 107 (`headadapt`): loops that got variants / variant builds that did not fit the shape expected (`[trace] headadapt:`).
pub static HEADADAPT_BUILT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// See [`HEADADAPT_BUILT`].
pub static HEADADAPT_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Longest loop body (bytes) that gets variants (the copies cost code space).
const ADAPT_MAXLEN: usize = 640;

/// Section 107 (`headadapt`): see [`asm::add_head_variants`]. Rewrites `a.prog`, `em` and `want` on success.
fn head_variants(
    a: &mut asm::Asm,
    em: &mut x86::Emitted,
    want: &mut Vec<bool>,
    headadapt: u32,
) -> Option<cache::HeadSelInstall> {
    use std::sync::atomic::Ordering::Relaxed;
    let hp = a.head_pad?;
    let cur = match a.prog.ops.get(hp.0) {
        Some(&Op::Pad(n)) => n,
        _ => return None,
    };
    let len = match (
        em.label_off.get(a.loop_label as usize).copied().flatten(),
        em.label_off.get(hp.1 as usize).copied().flatten(),
    ) {
        (Some(h), Some(e)) if e > h && e - h <= ADAPT_MAXLEN => e - h,
        _ => return None,
    };
    let mut offs = asm::adapt_offsets(cur, len, (headadapt & 3) as usize);
    // (bit 2: the alternatives in the other order)
    if headadapt & 4 != 0 {
        offs.reverse();
    }
    if offs.is_empty() {
        return None;
    }
    let mut protected: Vec<u32> = [a.entry]
        .into_iter()
        .chain(a.inner)
        .chain(a.inner2)
        .chain(a.entry2)
        .chain(a.entry2n)
        .chain(a.entry3)
        .chain(a.entry_c)
        .chain(a.entry_dl)
        .chain(a.shared_label)
        .chain(a.dj_sites.iter().map(|s| s.label))
        .collect();
    protected.extend(a.defer_g.iter().map(|g| g.1));
    let mut p2 = a.prog.clone();
    let Some(v) = asm::add_head_variants(&mut p2, hp, a.loop_label, &protected, &offs) else {
        HEADADAPT_SKIPPED.fetch_add(1, Relaxed);
        return None;
    };
    let mut want2 = want.clone();
    if want2.len() <= v.sel as usize {
        want2.resize(v.sel as usize + 1, false);
    }
    want2[v.sel as usize] = true;
    let em2 = x86::emit_ex(&p2, &want2).ok()?;
    let off_of = |l: u32| em2.label_off.get(l as usize).copied().flatten();
    let line = usize::from(asm::LINE);
    // the heads sit where they were asked to, and the selector is the one `jmp rel32` to the original head
    let ok = off_of(a.loop_label).is_some_and(|h| h % line == usize::from(cur))
        && v.heads
            .iter()
            .zip(&v.offs)
            .all(|(&l, &o)| off_of(l).is_some_and(|h| h % line == usize::from(o)));
    let sites: Vec<(usize, usize)> = em2
        .refs
        .iter()
        .filter(|r| r.0 == v.sel)
        .map(|r| (r.1, r.2))
        .collect();
    let (pos, end) = match sites[..] {
        [(pos, end)] if pos >= 1 && em2.code[pos - 1] == 0xE9 && end == pos + 4 => (pos, end),
        _ => return None,
    };
    let sel_at = off_of(v.sel)?;
    if !ok || off_of(a.loop_label) != Some(sel_at) {
        HEADADAPT_SKIPPED.fetch_add(1, Relaxed);
        return None;
    }
    let mut heads = vec![sel_at];
    let mut offs = vec![cur];
    for (&l, &o) in v.heads.iter().zip(&v.offs) {
        heads.push(off_of(l)?);
        offs.push(o);
    }
    a.prog = p2;
    *em = em2;
    *want = want2;
    HEADADAPT_BUILT.fetch_add(1, Relaxed);
    Some(cache::HeadSelInstall {
        pos,
        end,
        heads,
        offs,
    })
}

/// Section 113D: `TrLimits::be2` as the pipeline uses it. (The mutant of the micro-op encoder, `enc2_label_shift`, lives in the path `be2`
/// replaces: with it active the traces take that path, so that it stays detectable.)
fn be2_knob(st: &mut State) -> u32 {
    if crate::tr_mut_old_encoder() {
        return 0;
    }
    // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
    unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).be2 }
}

/// Section 87.0: `RUSTYNAIL_JIT_OPSTAT=1` prints one line per pipeline (before allocation): side, the trace's traits and its op histogram (the coverage
/// measurement of the fused back end's class sets).
pub(crate) fn opstat_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| rn_core::env_cache::get("RUSTYNAIL_JIT_OPSTAT") == Some("1"))
}

fn opstat_line(ir: &ir::TraceIr, side: bool, act: &Active) {
    let mut h: std::collections::BTreeMap<&'static str, u32> = Default::default();
    for i in &ir.ins {
        let g = if i.flags & ir::F_GUARD != 0 { "g" } else { "" };
        let n = intern(format!("{}{}", i.op.name(), g));
        *h.entry(n).or_default() += 1;
    }
    let frames = ir.snaps.iter().any(|s| s.nframes != 0 || s.frame != 0);
    let sunk = ir
        .snapmap
        .iter()
        .any(|e| e.flags & !(ir::SNAP_FUNC | ir::SNAP_NEG) != 0);
    let ops: Vec<String> = h.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    eprintln!(
        "[opstat] side={} n={} loop={} carry={} segs={} rec={} frames={} sunk={} prelude={} ops={}",
        u8::from(side),
        ir.ins.len(),
        u8::from(ir.loop_at.is_some()),
        u8::from(!ir.carry_in.is_empty() || !ir.carry_store.is_empty() || !ir.carry.is_empty()),
        u8::from(!ir.segs.is_empty()),
        u8::from(ir.rec_call.is_some() || ir.rec_ret.is_some()),
        u8::from(frames),
        u8::from(sunk),
        u8::from(act.prelude),
        ops.join(",")
    );
}

/// Section 80.1 (`gexit`): the address of the state's shared exit routine (`resume`: with the resume path of the deferred stubs), assembled and
/// placed at its first use; `None` when it cannot be placed (the trace then embeds its copy).
fn global_exit(st: &mut State, resume: bool) -> Option<u64> {
    let dp = crate::rt::data_ptr(st);
    // SAFETY: the per-state data is live (see `rt::data_ptr`).
    let have = unsafe { (*dp).tr.gexit[usize::from(resume)] };
    if have != 0 {
        return Some(have);
    }
    let mut p = Program::default();
    let l = exit::append_shared_exit(
        &mut p,
        &exit::SharedExitEnv {
            handler: exit::jit_tr_exit as *const () as usize as u64,
            stack_off: thr::stack_ptr_offset(st) as i32,
            // (MUTANT `gexit_no_resume`: the routine of a state with deferred stubs lacks their resume path)
            resume: resume && !mutants::active("gexit_no_resume"),
        },
    );
    let em = crate::x86::with_htramp(false, || x86::emit(&p)).ok()?;
    let off = em.label_off.get(l as usize).copied().flatten()?;
    let placed = crate::rt::place_code(st, dp, &em.code, 16).ok()?;
    let addr = (placed.block.addr() + off) as u64;
    // SAFETY: as above.
    unsafe {
        (*dp).tr.gexit[usize::from(resume)] = addr;
    }
    // (the block is never freed: it lives until the arena is dropped with the state)
    let _ = placed;
    Some(addr)
}

fn pipeline_inner(st: &mut State, act: &Active, rec: Recorded) -> Result<(), PipeErr> {
    let opts = &act.opts;
    // Section 49 (`REC`): the pipeline owns the recording (nothing reads it after a compile)
    let mut rec = rec;
    let side = rec.side;
    // F2b: a root that ends with a link (a nest's outer loop): head bookkeeping and entry checks of a root, the end of a
    // side trace
    let link_root = side.is_some() && !act.side;
    // (a stitched *side* trace ends like a side trace: with an exit and no link, P-E2)
    let stitched = rec.stitched && side.is_none();
    let t_front = phase::now();
    let fr = pipeline_front(st, act, &mut rec, link_root, stitched);
    phase::add(phase::FRONT, t_front);
    fr?;
    let ir = &rec.ir;
    #[cfg(feature = "jit-knobs")]
    if costlog::on() {
        costlog::note_front(ir.ins.len(), ir.snaps.len());
    }
    if cache::verbose_aborts() {
        eprintln!(
            "[trace] install: extent {} depth {} (parent {} {})",
            ir.extent, ir.depth, act.max_extent, act.max_ci
        );
    }
    let mut side_room = false;
    if let Some(si) = side.filter(|s| s.frameful) {
        // S1: a side trace entered with virtual frames has no entry checks: it may not need more stack or spare `CallInfo`
        // nodes than the parent's checks guarantee. R2 (`siderooms`): one that does checks the room itself at its start.
        let _ = si;
        if (ir.extent > act.max_extent || ir.depth > act.max_ci)
            && !crate::tr::mutants::active("fside_room_ignored")
        {
            if !act.side_rooms {
                return Err(abort_err(
                    "side-room",
                    format!(
                        "extent {} > {} or depth {} > {}",
                        ir.extent, act.max_extent, ir.depth, act.max_ci
                    ),
                ));
            }
            side_room = true;
        }
    }
    // Section 202BK: a frameless side trace that replays tables of its parent (`ir.resink`) is entered by a jump through the parent's exit cell
    // *without* those tables in the frame (the stub left them in the replay words). The failing path of an entry room check (`entry_fail`: the
    // bookkeeping, `lazy_leave`, tier 1 at the start pc) restores nothing, so tier 1 would run on the stale slots of the sunk tables (`e6_00` case 5:
    // a function value where `self` should be). Such a trace checks its room like a frameful one (`side_room`): at its first `BUDGET`, behind the
    // replay prefix, through that snapshot, which materialises the replayed tables from the replay words. MUTANT `resink_room_entry_fail`: the old path.
    let replay_room = side.is_some_and(|s| !s.frameful)
        && ir.resink
        && (ir.extent > act.max_extent || ir.depth > act.max_ci)
        && !crate::tr::mutants::active("resink_room_entry_fail");
    if replay_room {
        side_room = true;
    }
    let end: Vec<ir::Ref> = if ir.loop_at.is_none() {
        rec.writeback.iter().map(|e| e.r).collect()
    } else {
        Vec::new()
    };
    let vbreg = (!opts.membudget).then_some(ra::BUDGET_GPR);
    let ropts = RaOpts {
        reserve_gpr: vbreg,
        // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
        // Non-loop traces always have `carried_spills == 0`, so `mod.rs` would unconditionally discard `r14` (`V10`) after running a second RA pass.
        xregs: {
            let xr = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).xregs } as u8;
            if ir.loop_at.is_none() && !mutants::active("xregs_rec_r14") {
                xr & !2
            } else {
                xr
            }
        },
        // SAFETY: as above.
        hkaddr: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).hkaddr } != 0,
        // SAFETY: as above.
        ixfuse: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).ixfuse } != 0,
        // SAFETY: as above.
        fcfuse: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).peep } & 1 != 0,
        // SAFETY: as above.
        pol: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).rapol },
        // SAFETY: as above.
        homes: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).sloadhome } & 1 != 0,
        // SAFETY: as above.
        homes_snap: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).sloadhome } & 2 != 0,
        inline_tbar: !opts.emurun && !opts.emuverify,
        carry_at: if ir.carry.is_empty() {
            0
        } else {
            exit::lead_run(ir).map_or(0, |r| r.0)
        },
        ..RaOpts::from_trace(opts)
    };
    // R1: a side trace that may link to the third entry of the root of its head wants its writeback values in the registers the root holds them in
    let end_hints: Vec<ra::Loc> = match side {
        Some(si)
            if matches!(
                // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
                unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).regcarry },
                1 | 3
            ) && !si.no_link
                && !si.frame_link
                && !si.frameful
                && si.link_proto.0 == act.root
                && ir.loop_at.is_none() =>
        {
            // SAFETY: the root prototype is live (running frame).
            let rootp = unsafe { &*(act.root as *const rn_core::func::Proto) };
            let am = cache::proto_ref(rootp).and_then(|pr| cache::active_member(st, pr));
            let sig = cache::proto_ref(rootp)
                .and_then(|pr| {
                    cache::with_tr(st, pr, |tp| {
                        tp.head_index_in(si.link_pc, am)
                            .map(|i| tp.head(i).e3_sig_inst.get())
                    })
                    .flatten()
                })
                .unwrap_or(0);
            match exit::carry_info(sig) {
                Some(info) if sig != 0 => rec
                    .writeback
                    .iter()
                    .map(|e| {
                        info.dsts
                            .iter()
                            .find(|d| d.slot == e.slot)
                            .map_or(ra::Loc::None, |d| d.reg)
                    })
                    .collect(),
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    };
    if opstat_on() {
        opstat_line(ir, side.is_some(), act);
    }
    // Section 112 (`cspeed` lever `BE2`): the facts of this trace that several stages of the back end ask for, kept until the pipeline ends
    let _facts = exit::facts_scope(ir);
    let t_env = phase::now();
    let pt = phase::p0();
    // tier-1 label addresses of the root and every inlined prototype (TR4: the code version installed now)
    let mut res = Res::new();
    for k in ir.deps.iter().map(|k| k.0).chain([act.root]) {
        if res.find(k).is_some() {
            continue;
        }
        // SAFETY: the keys are live prototypes: the root is the running closure's, the others are registered
        // dependencies (TR32), flushed before they are freed.
        let p = unsafe { &*(k as *const rn_core::func::Proto) };
        let pr =
            cache::proto_ref(p).ok_or_else(|| abort_err("no-descriptor", format!("{k:#x}")))?;
        let (cells, n) = cache::with_tr(st, pr, |tp| {
            let c = tp.pc_cells();
            (c.as_ptr(), c.len().min(p.code().len()))
        })
        .ok_or_else(|| abort_err("no-descriptor", format!("{k:#x}")))?;
        res.protos.push((
            k,
            ProtoInfoR {
                code: p.code_ptr(),
                k: p.k_ptr().cast(),
                maxstack: u16::from(p.maxstacksize),
            },
            cells,
            n,
        ));
    }
    let pc = ir.head.1;
    let root = act.root;
    // SAFETY: the root prototype is live (running frame).
    let rootp = unsafe { &*(root as *const rn_core::func::Proto) };
    let rpr = cache::proto_ref(rootp).ok_or_else(|| abort_err("no-descriptor", "root"))?;
    // E4 (`lazyloop`, docs/JIT_TRACE.md section 35.1): the lazy decision of a candidate prototype with loops, at the compile of its first root
    // trace (before anything below reads `proto_lazy`): lazy-aware when that trace is its function-entry trace ending in a native self-call
    if !act.side {
        let on = cache::lazy_loop_rule(pc, ir.rec_call.is_some(), !ir.segs.is_empty());
        cache::lazy_loop_decide(st, rpr, pc, on);
        // section 86.2 (`lazydec`): the same decision for a loop-free prototype lazy-aware by the static rule
        cache::lazy_static_decide(st, rpr, on, ir.idfold || ir.midfold);
        // E5: a first root trace without a folded method lookup turns folding off
        cache::midfold_first(st, rpr, ir.midfold);
    }
    let frame_cells_on = (!ir.fn_root && ir.rec_call.is_none() && ir.rec_ret.is_none())
        || !crate::tr::mutants::active("fcfn_cells_off");
    // R1: the carry cells of the exits (zero until a side trace compiled for register-carried entry is attached), behind the exit cells
    let carry_exits_on = carry_limit(st)
        && vbreg == Some(ra::BUDGET_GPR)
        && ir.rec_call.is_none()
        && ir.rec_ret.is_none()
        && ir.segs.is_empty()
        && !cache::proto_lazy(st, rpr);
    // (section 87: the exit cell, set below once the exits are built; the carry / replay / exit cells are allocated there too)
    let mut frame_link_cell: Option<(usize, u64, u64, u32)> = None;
    // (section 82.1: the family member of the head, 1-based; 0 = the head at `pc`)
    let mut head_ix = 0u32;
    let (head, pcl) = if act.side {
        // a side trace books no entry counters; a failing TR6 check lands at the tier-1 label it was entered at
        let si = side.expect("side recording without SideInfo");
        let pcl = res
            .land_addr(si.start_proto, si.start_pc, ir::Land::Pre)
            .ok_or_else(|| abort_err("no-label", format!("pc {}", si.start_pc)))?;
        (0, pcl)
    } else {
        let am = cache::active_member(st, rpr);
        let (head, pcl, ix) = cache::with_tr(st, rpr, |tp| {
            tp.head_index_in(pc, am).map(|i| {
                (
                    tp.head(i) as *const HeadData as u64,
                    tp.head(i).pcl_addr.get() as u64,
                    i as u32 + 1,
                )
            })
        })
        .flatten()
        .ok_or_else(|| abort_err("no-head", format!("pc {pc}")))?;
        head_ix = ix;
        (head, pcl)
    };
    let mut carry_env = (0u64, 0u32);
    let mut side_link_target: Option<(cache::ProtoRef, u32)> = None;
    let side_env = match side {
        None => None,
        // P-E2: a side trace that ends with its always-taken exit before the root `RETURN` has no link target
        Some(si) if si.no_link => Some(asm::SideEnv {
            link_cell: 0,
            link_snap: si.link_snap,
            link2_cell: 0,
            link2_sig: 0,
            link_rec_cell: 0,
            link_open_top: None,
        }),
        Some(si) => {
            // the link goes through the dispatch cell of the head the trace ends at (a prelude ends with a jump through
            // the `entry` cell of the head: the root trace's entry, skipping the dispatch; any other trace goes through
            // the dispatch cell, which is whatever tier 1 would reach)
            let prelude = act.prelude && si.link_pc == pc && si.link_proto.0 == root;
            let tpr = if si.link_proto.0 == root {
                rpr
            } else {
                // SAFETY: an inlined callee of the trace, registered as a dependency (TR32) and live.
                let p = unsafe { &*(si.link_proto.0 as *const rn_core::func::Proto) };
                cache::proto_ref(p).ok_or_else(|| abort_err("no-descriptor", "link proto"))?
            };
            side_link_target = Some((tpr, si.link_pc));
            let am = cache::active_member(st, tpr);
            let link_cell = cache::with_tr(st, tpr, |tp| {
                tp.head_index_in(si.link_pc, am).map(|i| {
                    if prelude {
                        &tp.head(i).entry as *const std::cell::Cell<usize> as u64
                    } else {
                        &tp.head(i).cell as *const std::cell::Cell<usize> as u64
                    }
                })
            })
            .flatten()
            .ok_or_else(|| abort_err("no-head", format!("link pc {}", si.link_pc)))?;
            if si.frame_link && !crate::tr::mutants::active("frame_link_cell_ignored") {
                // the exit continues at the dispatch cell of the callee's head (and optionally its guard-free `e2` cell when proven)
                let (e2_cell, e2_sig) = cache::with_tr(st, tpr, |tp| {
                    tp.head_index_in(si.link_pc, am).map(|i| {
                        let h = tp.head(i);
                        (
                            &h.e2 as *const std::cell::Cell<usize> as u64,
                            h.e2_sig_inst.get(),
                        )
                    })
                })
                .flatten()
                .filter(|&(_, sig)| sig != 0)
                .unwrap_or((0, 0));
                frame_link_cell = Some((si.link_snap as usize, link_cell, e2_cell, e2_sig));
            }
            // A2: the guard-free entry of the root the head has now (same prototype, a plain frameless link: no prelude, frames or segments)
            // (section 77.2, `flink`: also a frameful side trace; its slots are root-relative and `link_proof` refuses native frames / segments)
            // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
            let flink = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).flink } != 0;
            let (link2_cell, link2_sig) =
                if si.link_proto.0 == root && !si.frame_link && (!si.frameful || flink) && act.side
                {
                    cache::with_tr(st, tpr, |tp| {
                        tp.head_index_in(si.link_pc, am).map(|i| {
                            let h = tp.head(i);
                            (
                                &h.e2 as *const std::cell::Cell<usize> as u64,
                                h.e2_sig_inst.get(),
                            )
                        })
                    })
                    .flatten()
                    .filter(|&(_, sig)| sig != 0)
                    .unwrap_or((0, 0))
                } else {
                    (0, 0)
                };
            // R1: the root's third entry, offered to a link that may carry (`regcarry`)
            // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
            if link2_cell != 0
                && !prelude
                && matches!(
                    unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).regcarry },
                    1 | 3
                )
            {
                carry_env = cache::with_tr(st, tpr, |tp| {
                    tp.head_index_in(si.link_pc, am).map(|i| {
                        let h = tp.head(i);
                        if h.e3_code.get() != 0 && h.e3_sig_inst.get() != 0 {
                            (h as *const HeadData as u64, h.e3_sig_inst.get())
                        } else {
                            (0, 0)
                        }
                    })
                })
                .flatten()
                .unwrap_or((0, 0));
            }
            let (link_rec_cell, link_open_top) = if !prelude
                && si.link_proto.0 == root
                && !si.frame_link
                && !si.frameful
                && act.side
                && cache::proto_lazy(st, rpr)
                && !act.eager_side
            {
                let rc = cache::with_tr(st, tpr, |tp| {
                    tp.head_index_in(si.link_pc, am)
                        .map(|i| &tp.head(i).rec as *const std::cell::Cell<usize> as u64)
                })
                .flatten()
                .unwrap_or(0);
                let open_top = if rc != 0
                    && si.link_pc > 0
                    && (si.link_pc as usize) <= rootp.code().len()
                {
                    let ci =
                        rn_core::instruction::Instruction(rootp.code()[si.link_pc as usize - 1]);
                    if ci.opcode() == Some(rn_core::ver::active::OpCode::Call) && ci.c() == 0 {
                        let stop = rec.ir.snaps.get(si.link_snap as usize).map_or(0, |s| s.top);
                        if stop != 0 {
                            Some(i32::from(stop))
                        } else {
                            // Popped via RETF into an open CALL C=0 continuation of a fixed-return lazy family:
                            // compute `call.a + 1 + n_ret` from the prototype's unique reachable return count.
                            let code = rootp.code();
                            let last = code.len().saturating_sub(1);
                            let mut rn = None;
                            for (q, &w) in code.iter().enumerate() {
                                if q > 0
                                    && rn_core::instruction::Instruction(code[q - 1]).opcode()
                                        == Some(rn_core::ver::active::OpCode::Tailcall)
                                {
                                    continue;
                                }
                                let ins = rn_core::instruction::Instruction(w);
                                if q == last
                                    && ins.opcode() == Some(rn_core::ver::active::OpCode::Return0)
                                    && q > 0
                                    && matches!(
                                        rn_core::instruction::Instruction(code[q - 1]).opcode(),
                                        Some(
                                            rn_core::ver::active::OpCode::Return
                                                | rn_core::ver::active::OpCode::Return0
                                                | rn_core::ver::active::OpCode::Return1
                                                | rn_core::ver::active::OpCode::Tailcall
                                        )
                                    )
                                {
                                    continue;
                                }
                                rn = match ins.opcode() {
                                    Some(rn_core::ver::active::OpCode::Return0) => Some(0i32),
                                    Some(rn_core::ver::active::OpCode::Return1) => Some(1i32),
                                    Some(rn_core::ver::active::OpCode::Return) if ins.b() > 0 => {
                                        Some(ins.b() as i32 - 1)
                                    }
                                    _ => rn,
                                };
                                if rn.is_some() {
                                    break;
                                }
                            }
                            rn.map(|n| ci.a() as i32 + 1 + n)
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                (rc, open_top)
            } else {
                (0, None)
            };
            Some(asm::SideEnv {
                link_cell,
                link_snap: si.link_snap,
                link2_cell,
                link2_sig,
                link_rec_cell,
                link_open_top,
            })
        }
    };
    // P-M3: the continuation heads of the root prototype (the targets of a native return), and the function-entry head's
    // dispatch cell (the target of the native self-call of a continuation trace)
    // (section 86.2: the family rules below keep the family's mode; an eager side trace is assembled without lazy frames)
    let lazy_fam = cache::proto_lazy(st, rpr);
    let lazy = lazy_fam && !act.eager_side;
    if ir.entry_top != 0 && lazy_fam {
        // A lazy native return does not update `thread.top`, so allow `entry_top != 0` in a lazy family only when
        // it matches the exact `call.a() + 1 + n_ret` guaranteed by every reachable return of `rootp`.
        let etop_ok = pc > 0 && (pc as usize) <= rootp.code().len() && {
            let ci = rn_core::instruction::Instruction(rootp.code()[pc as usize - 1]);
            ci.opcode() == Some(rn_core::ver::active::OpCode::Call) && ci.c() == 0 && {
                let code = rootp.code();
                let last = code.len().saturating_sub(1);
                let mut rn: Option<u16> = None;
                let mut ok = true;
                for (q, &w) in code.iter().enumerate() {
                    if q > 0
                        && rn_core::instruction::Instruction(code[q - 1]).opcode()
                            == Some(rn_core::ver::active::OpCode::Tailcall)
                    {
                        continue;
                    }
                    let ins = rn_core::instruction::Instruction(w);
                    if q == last
                        && ins.opcode() == Some(rn_core::ver::active::OpCode::Return0)
                        && q > 0
                        && matches!(
                            rn_core::instruction::Instruction(code[q - 1]).opcode(),
                            Some(
                                rn_core::ver::active::OpCode::Return
                                    | rn_core::ver::active::OpCode::Return0
                                    | rn_core::ver::active::OpCode::Return1
                                    | rn_core::ver::active::OpCode::Tailcall
                            )
                        )
                    {
                        continue;
                    }
                    let n = match ins.opcode() {
                        Some(rn_core::ver::active::OpCode::Return0) => Some(0u16),
                        Some(rn_core::ver::active::OpCode::Return1) => Some(1u16),
                        Some(rn_core::ver::active::OpCode::Return) if ins.b() > 0 => {
                            Some((ins.b() - 1) as u16)
                        }
                        Some(rn_core::ver::active::OpCode::Return) => {
                            ok = false;
                            break;
                        }
                        _ => None,
                    };
                    if let Some(n) = n {
                        match rn {
                            None => rn = Some(n),
                            Some(x) if x == n => {}
                            Some(_) => {
                                ok = false;
                                break;
                            }
                        }
                    }
                }
                ok && rn.is_some_and(|n| ir.entry_top == ci.a() as u16 + 1 + n)
            }
        };
        if !etop_ok {
            return Err(abort_err(
                "etop-lazy",
                "a root recorded for one top in a lazy-aware family",
            ));
        }
    }
    // E2 (`idfold`, docs/JIT_TRACE.md section 34.3): the family rule. While the family is under the region invariant (folding on, or a folded
    // trace installed), no trace of it may store an upvalue (`(closure, index)` pairs may alias the self upvalue, P3d): the recording is
    // refused and folding goes off for good (the folded families are flushed at their next hot exit)
    let idf_env = if lazy_fam {
        cache::idfold_cfg(st, rpr).1
    } else {
        None
    };
    if idf_env.is_some()
        && ir.ins.iter().any(|i| i.op == ir::TOp::Ustore)
        && !crate::tr::mutants::active("idfold_ustore_family")
    {
        cache::idfold_ban(st, rpr);
        return Err(abort_err(
            "idfold_ustore",
            "an upvalue store in a family under the region invariant",
        ));
    }
    // E5 (`midfold`, docs/JIT_TRACE.md section 35.4): a folded trace needs the region's checked entries, which only a lazy-aware family has (a
    // candidate with loops that was decided eager at this compile: refused, folding off for good); the family rule: while the family is under
    // the method invariant, no trace of it may store with the key or `__index` (or a key not known) into any table, or set a metatable
    if ir.midfold && !lazy_fam {
        cache::midfold_ban(st, rpr);
        return Err(abort_err(
            "midfold_eager",
            "a folded method lookup in a family that is not lazy-aware",
        ));
    }
    let mf_env = if lazy_fam {
        cache::midfold_cfg(st, rpr).1
    } else {
        None
    };
    if mf_env.is_some() && !crate::tr::mutants::active("midfold_store_family") {
        let (k, ix) = cache::midfold_keys(st, rpr);
        let xk: Vec<u64> = cache::midfold_extra(st, rpr).iter().map(|e| e.1).collect();
        if !midfold_stores_ok(&ir, k, ix, &xk) {
            cache::midfold_ban(st, rpr);
            return Err(abort_err(
                "midfold_store",
                "a store that may change the method lookup in a family under the method invariant",
            ));
        }
    }
    // BUNDLE-K L1: the `callstatus` every lazy frame of this prototype gets when all of its `CALL`s want the same number of results
    // (section 115C: once per prototype)
    let lazy_cs_of = || {
        let mut cs: Option<u32> = None;
        let mut same = true;
        for &w in rootp.code() {
            let i = rn_core::instruction::Instruction(w);
            if i.opcode() == Some(rn_core::ver::active::OpCode::Call) {
                match cs {
                    None => cs = Some(i.c()),
                    Some(c) if c != i.c() => same = false,
                    _ => {}
                }
            }
        }
        if same {
            cs
        } else {
            None
        }
    };
    let lazy_cs = if lazy {
        cache::with_tr(st, rpr, |tp| tp.lazy_cs(lazy_cs_of)).unwrap_or_else(lazy_cs_of)
    } else {
        None
    };
    let mut rec_sites = [(0u64, 0u64, 0u8); cache::MAX_CONT_SITES];
    let mut rec_nsites = 0u8;
    let mut rec_open_mask = 0u16;
    let mut rec_link_cell = 0u64;
    if let Some(rc) = ir.rec_call {
        // (section 77.15: a conservative guard, no test program reaches it: a pop into a traced, never recursive lazy-aware frame)
        if cache::retf_pinned(st, rpr) {
            return Err(abort_err("retf-pin", "native self-call of a RETF target"));
        }
        cache::mark_recursive(st, rpr);
        if rc.ninl != 0 {
            cache::unroll_ok(st, rpr);
        }
    }
    // (section 89.1: a lazy `RETF` returns natively at the other sites, `lzretf` bit 2)
    let lz_retf = lazy && ir.ins.iter().any(|i| i.op == ir::TOp::Lroot);
    if ir.rec_ret.is_some() || ir.rec_call.is_some() || lz_retf {
        let code = rootp.code_ptr() as u64;
        let found = cache::with_tr(st, rpr, |tp| {
            // R2: a native return of `n` results continues only at sites whose `CALL` wants exactly `n` results or all of
            // them (`C == 0`): the interpreter's `RETURN1` / `RETURN0` would nil-fill a larger wanted count, the native one does not
            let n_ret = ir.rec_ret.map_or(0, |r| i32::from(r.n));
            let sites: Vec<(u64, u64, u8)> = tp
                .heads()
                .iter()
                .filter(|h| tp.is_cont_head(h.pc))
                .filter(|h| {
                    let call = rn_core::instruction::Instruction(rootp.code()[h.pc as usize - 1]);
                    let w = call.c() as i32 - 1;
                    // BUNDLE-K L1: a lazy native return leaves `thread.top` alone: a site that wants all results (`C == 0`) reads it
                    ir.rec_ret.is_none()
                        || w == n_ret
                        // (section 111B.6: a nil-filled `RETURN0` is one result only for a caller that wants exactly one)
                        || (w < 0 && !ir.rec_ret.is_some_and(|r| r.fill))
                        || mutants::active("rec_ret_wanted_unchecked")
                })
                .map(|h| {
                    let a = rn_core::instruction::Instruction(rootp.code()[h.pc as usize - 1]).a()
                        as u8;
                    (
                        code + 4 * u64::from(h.pc),
                        &h.rec as *const std::cell::Cell<usize> as u64,
                        a,
                    )
                })
                .collect();
            let c0 = tp.head_index(0).map_or(0, |i| {
                &tp.head(i).rec as *const std::cell::Cell<usize> as u64
            });
            (sites, c0)
        });
        let (mut sites, c0) = found.ok_or_else(|| abort_err("no-sites", "native return"))?;
        // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
        if unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).siteord } != 0
            && (mf_env.is_some() || idf_env.is_some())
            && sites.len() > 1
        {
            // Section 79.5 (`siteord`): in a family under the E5 / E2 region invariant, the site chains compare the self-call sites first (a `CALL` of a register that `SELF R 0 K`
            // of the E5 key or `GETUPVAL` of the E2 self upvalue loaded), then the sites inside more loops: the returns of a recursive family go
            // to those (permute: the in-loop self-call). Only the order of the compares changes (each site keeps its cell and `A`), so there is
            // no new invariant and no mutant.
            let code = rootp.code();
            let base = rootp.code_ptr() as u64;
            // (the loops once: back-edge target and the back edge itself)
            let loops: Vec<(i64, usize)> = code
                .iter()
                .enumerate()
                .filter_map(|(q, &w)| {
                    let w = rn_core::instruction::Instruction(w);
                    match w.opcode() {
                        Some(
                            rn_core::ver::active::OpCode::Forloop
                            | rn_core::ver::active::OpCode::Tforloop,
                        ) => Some((q as i64 + 1 - i64::from(w.bx()), q)),
                        Some(rn_core::ver::active::OpCode::Jmp) if w.sj() < 0 => {
                            Some((q as i64 + 1 + i64::from(w.sj()), q))
                        }
                        _ => None,
                    }
                })
                .collect();
            let rank = |addr: u64| -> (u32, u32) {
                let pc = ((addr - base) / 4) as usize;
                let call = rn_core::instruction::Instruction(code[pc - 1]);
                let a = call.a();
                let mut selfc = 0;
                for q in (pc.saturating_sub(9)..pc - 1).rev() {
                    let w = rn_core::instruction::Instruction(code[q]);
                    if w.a() != a {
                        continue;
                    }
                    selfc = match w.opcode() {
                        Some(rn_core::ver::active::OpCode::SelfOp) => {
                            u32::from(mf_env.is_some_and(|k| w.b() == 0 && w.c() == k))
                        }
                        Some(rn_core::ver::active::OpCode::Getupval) => {
                            u32::from(idf_env.is_some_and(|u| w.b() == u32::from(u)))
                        }
                        _ => 0,
                    };
                    break;
                }
                let depth = loops
                    .iter()
                    .filter(|&&(t, q)| t <= pc as i64 && pc <= q)
                    .count() as u32;
                (selfc, depth)
            };
            sites.sort_by_cached_key(|s| std::cmp::Reverse(rank(s.0)));
        }
        if cache::verbose_aborts() {
            eprintln!(
                "[trace] native sites for {}: {:x?} (rec_ret {:?}, rec_call {})",
                pc,
                sites,
                ir.rec_ret,
                ir.rec_call.is_some()
            );
        }
        // (section 111B.6, `recx` bit 5: an eager family's native return also takes callers that are no site: an empty list is fine there)
        // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
        let foreign =
            unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).recx } & 32 != 0 && !lazy;
        if ir.rec_ret.is_some()
            && ((sites.is_empty() && !foreign) || sites.len() > cache::MAX_CONT_SITES)
        {
            return Err(abort_err("no-sites", "native return: continuation heads"));
        }
        for (k, s) in sites.iter().take(cache::MAX_CONT_SITES).enumerate() {
            rec_sites[k] = *s;
            rec_nsites = k as u8 + 1;
            let spc = ((s.0 - code) / 4) as usize;
            if spc > 0
                && spc <= rootp.code().len()
                && rn_core::instruction::Instruction(rootp.code()[spc - 1]).c() == 0
            {
                rec_open_mask |= 1u16 << k;
            }
        }
        if ir.rec_call.is_some() && (pc != 0 || side.is_some()) {
            rec_link_cell = c0;
        }
    }
    // T4 (`t4` bit 0): the guards of a native return at the end of the trace
    // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
    let rec_late = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).t4 } & 1 != 0;
    let emurun = opts.emurun;
    let emuverify = opts.emuverify && !opts.emurun;
    // S1 (`lazystub`): deferred exit stubs. Not under the emulator (it runs the program it was given, not code assembled and patched in later).
    // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
    let defer_on = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).lazystub != 0 }
        && !emurun
        && !emuverify;

    if (ir.rec_ret.is_some() || ir.rec_call.is_some()) && (emurun || emuverify) {
        // (the emulator cannot run the pinned-register switch of a native frame push)
        return Err(abort_err("emu-unsupported", "native self-call"));
    }
    // Section 80.1 (`gexit`): the state's shared exit routine (not under the emulator modes)
    // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
    let shared_global = if unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).gexit } != 0
        && !emurun
        && !emuverify
    {
        global_exit(st, defer_on).unwrap_or(0)
    } else {
        0
    };
    let mut env = asm::AsmEnv {
        trace_id: act.id.slot,
        counters: 0,
        hot_exit: act.hot_exit,
        shared_exit: 0,
        shared_global,
        // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
        compact_exits: shared_global != 0
            && unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).gexit } & 2 != 0,
        exit_handler: exit::jit_tr_exit as *const () as usize as u64,
        stack_off: thr::stack_ptr_offset(st) as i32,
        pcl_h: pcl,
        head,
        head_pc: pc,
        head_ix,
        entry_fail_fn: cache::jit_tr_entry_fail as *const () as usize as u64,
        ci_spare_fn: cache::jit_tr_ci_spare as *const () as usize as u64,
        ci_spare_root_fn: if unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).cispare } & 2 != 0
        {
            cache::jit_tr_ci_spare_root as *const () as usize as u64
        } else {
            0
        },
        calln: asm::jit_tr_calln as *const () as usize as u64,
        barrier: asm::jit_tr_barrier as *const () as usize as u64,
        grayagain: if opts.emurun || opts.emuverify {
            0
        } else {
            st.heap().grayagain_ptr() as usize as u64
        },
        tbar_stub_off: if opts.emurun || opts.emuverify {
            0
        } else {
            crate::rt::tbar_stub_off(st)
        },
        alloc: asm::jit_tr_alloc as *const () as usize as u64,
        interrupt: jit_hooks::trace_poll_flag_addr() as u64,
        exitstorm: opts.exitstorm,
        // `+emuverify` compares at the handler, so every exit goes through it
        generic_only: emuverify,
        count_iterations: opts.verify,
        budget_reg: vbreg,
        // SAFETY: the per-state data is live while a trace of the state is compiled; read-only.
        exact_count: unsafe { (*crate::rt::data_ptr(st)).exact_count() },
        exit_cells: 0,
        side: side_env,
        entry_tags: if act.prelude {
            [0xFD; 256]
        } else {
            side.map_or([0xFD; 256], |si| si.entry_tags)
        },
        guarddiet: act.guarddiet,
        room_have: if act.prelude {
            (rec.ir.extent, rec.ir.depth)
        } else {
            (
                act.max_extent.max(rec.ir.extent),
                act.max_ci.max(rec.ir.depth),
            )
        },
        vcell: st.heap().virtual_cell() as u64,
        gc_cells: st.heap().jit_gc_cells(),
        onebyte: st.heap().jit_onebyte_ptr() as usize,
        num_names: [
            st.heap().num_type_name(false).as_ptr() as u64,
            st.heap().num_type_name(true).as_ptr() as u64,
        ],
        rec_sites,
        rec_nsites,
        rec_link_cell,
        // SAFETY: as above.
        rec_foreign: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).recx } & 32 != 0 && !lazy,
        lazy,
        side_region: act.side_region && lazy,
        seg_oracle: opts.verify && !ir.segs.is_empty(),
        link_mat: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).retf } & 2 != 0,
        prelude: act.prelude,
        lazy_leave_fn: exit::jit_tr_lazy_leave as *const () as usize as u64,
        // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
        lazy_poison: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).lazypoison } != 0,
        // SAFETY: as above.
        dlink_snaps: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).dlink } & 1 != 0
            && !emurun
            && !emuverify,
        // SAFETY: as above.
        dj: if emurun || emuverify {
            0
        } else {
            unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).dj }
        },
        // SAFETY: as above.
        nfroot: if emurun || emuverify {
            0
        } else {
            unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).nfroot }
        },
        // SAFETY: as above.
        rec_vb_keep: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).dlink } & 2 != 0,
        // SAFETY: as above.
        lzretf_alt: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).lzretf } & 4 != 0,
        // SAFETY: as above.
        slink_snaps: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).slink } & 3 != 0
            && !emurun
            && !emuverify,
        // SAFETY: as above.
        rec_late,
        // SAFETY: as above.
        rec_fuse: rec_late && unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).retfuse } != 0,
        // SAFETY: as above.
        push_tags: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).pushtag } != 0,
        // SAFETY: as above.
        ret_remat: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).retremat } != 0,
        // SAFETY: as above.
        ret_nopad: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).retpad } != 0,
        // SAFETY: as above. (Section 83.1: only at a continuation head, where native returns land.)
        lz_inner: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).lzinner } != 0
            && head_pc_is_cont(&rootp, pc)
            && !emurun
            && !emuverify,
        // SAFETY: as above.
        pre_dl: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).predl } != 0,
        // SAFETY: as above.
        rec_fuse_saved: rec_late
            && unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).retfuse } & 2 != 0,
        lazy_cs,
        lazy_tail: lazy
            && rootp.code().iter().any(|&w| {
                rn_core::instruction::Instruction(w).opcode()
                    == Some(rn_core::ver::active::OpCode::Tailcall)
            }),
        rec_open_mask,
        lazy_nparams: u16::from(rootp.numparams),
        // (section 86.2: an eager side trace has no checked region entry)
        idfold_uv: idf_env.filter(|_| lazy),
        midfold_kidx: mf_env.filter(|_| lazy),
        midfold_fn: cache::jit_tr_midfold_check as *const () as usize as u64,
        frame_link_e2_cell: 0,
        frame_link_e2_sig: 0,
        avx2_vec: !emurun && !emuverify && is_x86_feature_detected!("avx2"),
        root_maxstack: u16::from(rootp.maxstacksize),
        // S1: a frameful side trace has no entry checks. CP2: neither has a frameless one whose needs the parent's checks cover (it is entered
        // by an exit of the parent, in the very frame the parent's checks promised room for); a prelude is entered through the head's cell
        // from tier 1 and keeps them
        no_room_checks: side.is_some_and(|s| {
            s.frameful
                || replay_room
                || (!act.prelude
                    && ((ir.extent <= act.max_extent && ir.depth <= act.max_ci)
                        || crate::tr::mutants::active("side_nroom_skip")))
        }),
        side_room,
        frame_cells: frame_cells_on,
        // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
        chain: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).chainre } != 0,
        root_code: rootp.code_ptr() as usize as u64,
        frame_link_snap: side
            .filter(|s| s.frame_link)
            .map_or(u32::MAX, |s| s.link_snap),
        setmt_inline: true,
        // SAFETY: as below.
        tnext_inline: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).tnextinl } & 2 != 0,
        // SAFETY: as below.
        rand_inline: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).randinl } != 0,
        next_hint_cell: std::ptr::addr_of_mut!(st.heap().next_hint) as u64,
        b2_arr: true,
        b2_tag: true,
        b2_hk: true,
        // SAFETY: as above.
        shape_min: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).shapemin },
        nopay: true,
        divmagic: true,
        hk_fuse: true,
        // SAFETY: as above.
        cloop: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).cloop } != 0,
        // SAFETY: as above.
        cloop_mv: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).cloop } & 3 == 3,
        // SAFETY: as above.
        cloop_sp: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).cloop } & 11 == 11,
        // SAFETY: as above.
        cloop_fmv: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).cloop } & 4 != 0,
        // SAFETY: as above.
        lea_add: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).leaadd } != 0,
        // SAFETY: as above.
        budhoist: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).budhoist } != 0,
        // SAFETY: as above.
        bh_tbar: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).budhoist } & 2 != 0,
        // SAFETY: as above.
        pollk: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).pollk },
        // SAFETY: as above.
        entrytrim: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).entrytrim },
        // SAFETY: as above.
        bhmin: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).bhmin },
        hk_key64: true,
        // SAFETY: as above.
        peep: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).peep },
        budget_sub: vbreg.is_some(),
        // `+emuverify` runs the emulation on a private copy of the header, which the far `[r15 + disp]` poll word is not part of: the trace polls
        // by the absolute address there (the only code difference of that mode; the exit area and the `fpool` pool are copied)
        poll_off: if match unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).pollr15 } {
            _ if emuverify => false,
            0 => false,
            // 2: not in traces of native self-recursion (`rec_call` / `rec_ret`: call-frame stores in a store-forwarding chain, `programs/fib` +8 %)
            2 => ir.rec_call.is_none() && ir.rec_ret.is_none(),
            _ => true,
        } {
            let d = jit_hooks::trace_poll_flag_addr() as i64 - crate::rt::cnt_ptr(st) as i64;
            i32::try_from(d).ok()
        } else {
            None
        },
        fpool: crate::rt::fpool_ptr(st) as u64,
        fpool_off: crate::rt::fpool_off(),
        f2_byte: true,
        // SAFETY: as above.
        f2_byte_ext: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).bytext != 0 },
        // SAFETY: as above.
        strto_inline: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).strtoinl != 0 },
        // SAFETY: as above.
        byte_pure: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).purebx != 0 },
        // SAFETY: as above.
        byte_pure_x: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).bytenopush >> 1 },
        // SAFETY: as above.
        libx: unsafe {
            let l = &(*crate::rt::data_ptr(st)).tr.cfg.limits;
            u32::from(l.streqx != 0) | u32::from(l.bhcall != 0) << 1
        },
        // SAFETY: as above.
        denc: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).denc != 0 },
        // (section 113D: the micro-op list of a looping root is what `headadapt` rewrites, and what the emulator runs)
        // SAFETY: as above.
        be2: unsafe {
            let l = &(*crate::rt::data_ptr(st)).tr.cfg.limits;
            if l.headadapt != 0 || emurun || emuverify {
                0
            } else {
                (be2_knob(st) & 12) as u8
            }
        },
        ccalls_inline: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).ccalls != 0 },
        // SAFETY: as above.
        f2ifl: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).f2ifl != 0 },
        // SAFETY: as above.
        head_off: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).headoff } as u8,
        // SAFETY: as above.
        fibdiet: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).fibdiet },
        lean_sub: true,
        // SAFETY: as above.
        tnew_fast: unsafe {
            let l = &(*crate::rt::data_ptr(st)).tr.cfg.limits;
            // (section 212BU: bits 3 / 4 = the lean `TNEW` emitter in the generic walk, and its check mode: `fastemit` bits 128 / 256)
            l.tnewfast
                | if l.fastemit & asm::fastemit::FE_TNEW_OLD != 0 {
                    8 | if l.fastemit & asm::fastemit::FE_CHECK != 0 {
                        16
                    } else {
                        0
                    }
                } else {
                    0
                }
        },
        tnew_cells: st.heap().jit_tnew_cells(),
        libcall: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).libcall },
        // SAFETY: as above.
        regcall: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).regcall },
        sink_stub: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).sinkstub != 0 },
        // SAFETY: as above.
        top_stub: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).topstub != 0 }
            && !emurun
            && !emuverify,
        // SAFETY: as above.
        sink_mm: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).sinkmm != 0 },
        exit_rcells: 0,
        mat_fn: exit::jit_tr_mat as *const () as usize as u64,
        carry_head: carry_env.0,
        carry_sig: carry_env.1,
        stale_flag: if head != 0 && !ir.carry.is_empty() {
            head + cache::head_off::STALE as u64
        } else {
            0
        },
        carry_exits: carry_exits_on,
        // R1 (half A): the carry entry skips the room checks of the plain entry: the trace may not need more than the parent's checks guarantee
        // (section 50: a frameful side trace has no entry checks on either path; its R2 room checks, when it needs them, are in the body behind both
        // entries and save the two registers they use)
        carry_entry: (rec.ir.extent <= act.max_extent && rec.ir.depth <= act.max_ci)
            || side.is_some_and(|s| s.frameful),
        defer: defer_on,
        // section 122B.1: the poll's resume address (the shared exit routine's resume path exists only with deferred stubs; not under the emulator)
        // SAFETY: as above.
        pollgc: defer_on
            && !emurun
            && !emuverify
            && unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).gcdefer } & 4 != 0,
        // (section 114D: not for a prelude, whose cells read the heads' slot facts, nor for the emulator modes)
        // SAFETY: as above.
        xdefer: defer_on
            && !act.prelude
            && unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).xdefer } != 0
            && unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).lazyexit } != 0,
        co: None,
    };
    // section 121D (`coent` bit 10): the switch stub of a root that ends before a coroutine `CALL` (not for the emulator modes, whose programs
    // cannot call the helpers, nor for a lazy-aware trace, whose stubs complete the frame chain first)
    if let (Some((kind, instr, cpc)), false, false) = (rec.co_end, act.side, env.lazy) {
        if !env.generic_only && (cpc as usize) + 1 < rootp.code().len() {
            if let Some(p) = res.find(root) {
                let (co_thunk_off, co_enabled_off) = crate::rt::co_thunk_offs(st);
                env.co = Some(asm::CoEnd {
                    pc: cpc,
                    kind,
                    instr,
                    savedpc: rootp.code_ptr() as u64 + 4 * u64::from(cpc + 1),
                    // SAFETY: `p.2` points at the label cells of the root (one per pc, `p.3` of them; `cpc + 1 < p.3` checked below)
                    next_cell: if (cpc as usize) + 1 < p.3 {
                        unsafe { p.2.add(cpc as usize + 1) as u64 }
                    } else {
                        0
                    },
                    helper: match kind {
                        1 => rn_core::jit_helpers::jit_t1_yield_x as *const () as usize as u64,
                        3 => rn_core::jit_helpers::jit_t1_resume as *const () as usize as u64,
                        _ => cache::jit_tr_cowrap as *const () as usize as u64,
                    },
                    yield_fn: if kind == 3 {
                        rn_std::lib_coroutine::jit_resume_addr() as u64
                    } else {
                        rn_std::lib_coroutine::jit_yield_addr() as u64
                    },
                    co_thunk_off,
                    co_enabled_off,
                });
                if env
                    .co
                    .is_some_and(|c| (c.kind == 2 || c.kind == 3) && c.next_cell == 0)
                {
                    env.co = None;
                }
            }
        }
    }
    phase::add(phase::RES_ENV, t_env);
    phase::p1(34, pt);
    // Section 87 (`asmfuse`): the fused backward allocate + emit pass of an eligible trace (its allocation replaces `ra::allocate_hinted`)
    let t_ra = phase::now();
    // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
    let fuse_lim = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).asmfuse };
    // SAFETY: as above.
    let fuse_cov = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).fusecov };
    let be2 = be2_knob(st);
    // SAFETY: as above.
    let fastemit = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).fastemit };
    let mut fused = asm::fuse::body(
        ir,
        &rec.writeback,
        &end,
        &end_hints,
        &ropts,
        &env,
        opts,
        fuse_lim,
        fuse_cov,
        be2,
        fastemit,
    );
    if opstat_on() {
        eprintln!(
            "[fuse] {} n={} stats {:?}",
            if fused.is_some() { "fused" } else { "old" },
            ir.ins.len(),
            asm::fuse::stats()
        );
    }
    let pt_old = phase::p0();
    let al = if let Some(fz) = fused.as_mut() {
        let a = fz.allocation();
        phase::p1(35, pt_old);
        a
    } else {
        let mut al = ra::allocate_hinted(ir, &end, &end_hints, &ropts).map_err(|e| {
            abort_err(
                match e {
                    ra::RaError::Phi => "phi",
                    ra::RaError::Spill => "spill",
                    ra::RaError::BadIr(_) => "ra-badir",
                    ra::RaError::Pressure => "ra-pressure",
                },
                format!("ra: {e:?}"),
            )
        })?;
        // P2 bundle 1: `r14` (`V10`) costs a reload from `ci.kcache` in front of every jump out of the trace (a dependent load right before tier 1 reads its
        // constants; `rbp` (`V9`) costs nothing). A trace keeps the allocation with `V10` only if it removes a loop-carried memory round trip (a PHI in a spill
        // slot, a back-edge move through one) that the allocation without it has: spills off the loop-carried chain are cheap (store forwarding) and
        // never paid for the reload on the short, exit-heavy traces of the awfy / corpus programs (+2-6 % cycles measured).
        if ropts.xregs & 2 != 0 && al.uses_gpr(10) && !mutants::active("xregs_rec_r14") {
            let without = RaOpts {
                xregs: ropts.xregs & !2,
                ..ropts.clone()
            };
            if let Ok(a2) = ra::allocate_hinted(ir, &end, &end_hints, &without) {
                if a2.carried_spills(ir) <= al.carried_spills(ir) {
                    al = a2;
                }
            }
        }
        phase::p1(13, pt_old);
        al
    };
    phase::add(phase::RA, t_ra);
    // Section 136X.3: the IR and the allocation are kept with the installed trace: its exits are made from them when first needed (`EXIT3`), as
    // LuaJIT keeps the IR and the snapshots of every trace
    let td = std::rc::Rc::new(exit::TraceData {
        ir: std::mem::take(&mut rec.ir),
        al,
    });
    let ir: &ir::TraceIr = &td.ir;
    let al: &ra::Allocation = &td.al;
    // (the facts of the back end are keyed by the IR's address: opened again for the moved IR)
    let _facts2 = exit::facts_scope(ir);
    if act.verbose >= 2 && (!ir.carry_in.is_empty() || !ir.carry_store.is_empty()) {
        eprintln!(
            "[trace] carry-in: parent locs {:?}; stored at entry {:?}; allocation {:?}; writeback {:?}",
            ir.carry_in, ir.carry_store, al.carry, rec.writeback
        );
    }
    let t_ex = phase::now();
    let exit_tags =
        (act.guarddiet && side.is_some()).then(|| side.map_or([0xFD; 256], |si| si.entry_tags));
    // Section 111B-P (`lazyexit`): only the heads now; the slot lists when something reads them
    // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
    let lazyexit = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).lazyexit } != 0;
    let (mut snaps, mut descs) = if lazyexit {
        exit::build_snaps_kept(&td, &res, exit_tags, lazyexit, env.xdefer)
    } else {
        exit::build_snaps_x(ir, al, &res, exit_tags, lazyexit, env.xdefer)
    }
    .map_err(|e| abort_err("exits", e))?;
    phase::add(phase::EXITS, t_ex);
    let mut pt = phase::p0();
    // The entry snapshot's exits are entry-check failures: the entry-failure rule of 3.3 (`entry_fail` / free peel)
    // decides about them, not the hot type-guard rule, so they never flush.
    if let Some(e) = rec.entry_snap {
        for d in descs.iter_mut().filter(|d| d.snap == e) {
            d.site = cache::ExitSite::Other;
        }
    }
    let counters = cache::alloc_exit_counters(st, act.id, snaps.len())
        .ok_or_else(|| abort_err("counters", "alloc_exit_counters"))?;
    // TR8: every exit continues through its cell, which starts at the tier-1 landing address. A prelude (F2a) is
    // reached from the head's dispatch cell: when its entry checks fail it continues in the root trace's entry, which
    // is what tier 1 would have reached through the dispatch cell without it. That holds for the snapshots that are
    // the state at the head (empty map, the head's pc): the entry checks and the budget exits.
    let n_sn = snaps.len();
    let mut init: Vec<usize> = Vec::with_capacity(if carry_exits_on { n_sn * 2 } else { n_sn });
    for k in 0..n_sn {
        init.push(snaps.land(k) as usize);
    }
    // S1: the cell of an exit with virtual-able frames is 0 until a side trace is attached (the stub / handler then
    // restores the frames); a trace that ends with a native frame push or a function-entry root keeps its landings
    if frame_cells_on {
        for (k, c) in init.iter_mut().enumerate() {
            let linking = side.is_some_and(|si| si.frame_link && si.link_snap as usize == k);
            if snaps.frame_side_ok(k) && !linking {
                *c = 0;
            }
        }
    }
    if act.prelude && !crate::tr::mutants::active("prelude_no_chain") {
        let (root_entry, _) = cache::head_entry(st, rpr, pc)
            .filter(|e| e.0 != 0)
            .ok_or_else(|| abort_err("no-root-entry", format!("pc {pc}")))?;
        for (k, c) in init.iter_mut().enumerate() {
            if snaps.nframes(k) == 0 && snaps.pc(k) == pc && snaps.no_slots(k) {
                *c = root_entry;
            }
        }
    }
    if act.verbose >= 2 && act.side {
        eprintln!(
            "[trace] side cells: prelude {} pc {pc} init {:x?} snaps {:?}",
            act.prelude,
            init,
            (0..snaps.len())
                .map(|k| (snaps.pc(k), snaps.no_slots(k), snaps.nframes(k)))
                .collect::<Vec<_>>()
        );
    }
    if carry_exits_on {
        let n = init.len();
        init.extend(std::iter::repeat_n(0, n));
    }
    // Section 52 (`resink`): the replay cells of the exits (the stubs of replayable exits copy the field values and skip the materialisation when the
    // attached side trace keeps them sunk)
    let rcells = if unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).resink } != 0 {
        let n = if carry_exits_on {
            init.len() / 2
        } else {
            init.len()
        };
        cache::alloc_exit_rcells(st, act.id, n).map_or(0, |p| p as u64)
    } else {
        0
    };
    let cells = cache::alloc_exit_cells(st, act.id, init)
        .ok_or_else(|| abort_err("cells", "alloc_exit_cells"))?;
    if let Some((k, c, e2_cell, e2_sig)) = frame_link_cell {
        snaps.set_link_cell(k, c);
        if e2_cell != 0 && e2_sig != 0 && !env.lazy {
            if let Some(es) = snaps.get(k) {
                if let Some(last_fr) = es.frames.last() {
                    let base_off = last_fr.func_slot + 1;
                    let req = exit::e2_req(e2_sig);
                    let proven = !req.is_empty()
                        && req.iter().all(|&(rslot, rty)| {
                            let target_slot = base_off.saturating_add(rslot);
                            es.slots.iter().any(|s| {
                                s.slot == target_slot
                                    && !matches!(
                                        s.tag,
                                        exit::TAG_DYN_NUM | exit::TAG_DYN_STR | exit::TAG_NEG_INT
                                    )
                                    && exit::ty_of_tag(s.tag) == Some(rty)
                            })
                        });
                    if proven {
                        env.frame_link_e2_cell = e2_cell;
                        env.frame_link_e2_sig = e2_sig;
                        env.frame_link_snap = k as u32;
                    }
                }
            }
        }
    }
    env.counters = counters as u64;
    env.exit_cells = cells as u64;
    env.exit_rcells = rcells;
    pt = phase::p1(19, pt);
    let t_asm = phase::now();
    // E6 (`dlink`, docs/JIT_TRACE.md section 36.3): a side trace attached to an exit that can take a direct link gets a link entry: the parent's exit map
    // stores (the slot part of the parent's inline stub) and the exit's refund
    let carried = env.carry_entry
        && env.budget_reg.is_some()
        && !env.lazy
        && ir.rec_call.is_none()
        && ir.rec_ret.is_none()
        && ir.segs.is_empty()
        && ((!ir.carry_in.is_empty() && !al.carry.is_empty()) || !ir.carry_store.is_empty());
    let dlink_in = if act.side && !act.prelude && side.is_some() && !emurun && !emuverify {
        if carried {
            // Section 50 (`slink`): the carry link entry stores what the side trace does not take in registers (every entry of the exit map it does not
            // carry, and the carried ones whose tag the stack lacks: the stub's carry path stores those, tag and payload) and joins the carry entry
            cache::slink_source(st, act.id).map(|es| {
                let carried_slot = |slot: u16| -> Option<bool> {
                    ir.carry_in
                        .iter()
                        .find(|c| c.0 == slot)
                        .map(|c| c.2)
                        .or_else(|| ir.carry_store.iter().find(|c| c.0 == slot).map(|c| c.3))
                };
                let stores: Vec<exit::SlotRestore> = es
                    .slots
                    .iter()
                    .filter(|e| match carried_slot(e.slot) {
                        // (MUTANT `slink_store_skip`: the entries the side trace does not carry are not stored)
                        None => !mutants::active("slink_store_skip"),
                        // (MUTANT `slink_tag_skip`: the tags the stack lacks are not stored)
                        Some(stubbed) => stubbed && !mutants::active("slink_tag_skip"),
                    })
                    .copied()
                    .collect();
                let full =
                    exit::inline_stub_ops_slots(es, &stores, ra::Loc::G(ra::BUDGET_GPR), None);
                let tail = exit::inline_stub_ops_slots(es, &[], ra::Loc::G(ra::BUDGET_GPR), None);
                asm::DlinkIn {
                    ops: full[..full.len() - tail.len()].to_vec(),
                    refund: es.refund,
                    carry: true,
                    // (a side trace the stub's R1 carry path enters is not counted by the stub either: its counter is parked)
                    count: if ir.carry_link {
                        cache::slink_count(st, act.id)
                    } else {
                        None
                    },
                    pre_divert: if ir.carry_link {
                        cache::slink_pre_divert(st, act.id)
                    } else {
                        None
                    },
                }
            })
        } else {
            let count = cache::slink_count(st, act.id);
            let pre_divert = cache::slink_pre_divert(st, act.id);
            cache::dlink_source(st, act.id).map(|es| {
                let full =
                    exit::inline_stub_ops_slots(es, &es.slots, ra::Loc::G(ra::BUDGET_GPR), None);
                let tail = exit::inline_stub_ops_slots(es, &[], ra::Loc::G(ra::BUDGET_GPR), None);
                asm::DlinkIn {
                    ops: full[..full.len() - tail.len()].to_vec(),
                    refund: es.refund,
                    carry: false,
                    count,
                    pre_divert,
                }
            })
        }
    } else {
        None
    };
    phase::p1(20, pt);
    let pure_rec_plan = (ir.rec_call.is_some()
        && side.is_none()
        && pc == 0
        && opts.exitstorm.is_none()
        && !emurun
        && !emuverify)
        .then(|| pure_rec::analyze(&rootp))
        .flatten();
    let outer_simd_plan = (env.avx2_vec
        && side.is_none()
        && ir.rec_call.is_none()
        && ir.rec_ret.is_none()
        && ir.loop_at.is_some()
        && opts.exitstorm.is_none()
        && !emurun
        && !emuverify)
        .then(|| outer_simd::analyze(&rootp, pc))
        .flatten();
    let assembled = match fused.take() {
        Some(fz) => asm::assemble_dl_in(
            ir,
            &al,
            &snaps,
            &rec.writeback,
            &env,
            dlink_in.as_ref(),
            Some(fz.into_body()),
            pure_rec_plan.as_ref(),
            outer_simd_plan.as_ref(),
        ),
        None => asm::assemble_dl_in(
            ir,
            &al,
            &snaps,
            &rec.writeback,
            &env,
            dlink_in.as_ref(),
            None,
            pure_rec_plan.as_ref(),
            outer_simd_plan.as_ref(),
        ),
    };
    let mut a = assembled.map_err(|e| {
        if act.verbose >= 2 {
            eprintln!("[trace] FAILIR\n{}\n{}", print::dump(ir), ra::dump(ir, &al));
        }
        abort_err(
            match e {
                asm::AsmError::Unsupported(_) => "asm-unsupported",
                asm::AsmError::Inconsistent(_) => "asm-inconsistent",
                asm::AsmError::Spill => "asm-spill",
            },
            format!("asm: {e:?}"),
        )
    })?;
    phase::add(phase::ASM, t_asm);
    let hk_fused = a.hk_fused;
    let hk_split = a.hk_split;
    let dbl = a.dbl.clone();
    let dl_ok = a.dl_ok.clone();
    let emu_prog = (emurun || emuverify).then(|| a.prog.clone());
    let mut entry = a.entry;
    if emurun {
        a.prog = Program::default();
        entry = emurun_stub(&mut a.prog, &env, act.id.slot);
    } else if emuverify {
        entry = emuverify_stub(&mut a.prog, a.entry, act.id.slot);
    }
    // A2: the second entry exists only for the real program (the emulator stubs enter through `entry`)
    let e2_label = if emurun || emuverify { None } else { a.entry2 };
    let t_x86 = phase::now();
    // S1: the references to the deferred stubs' labels are wanted (the handler patches them to the stub)
    let mut want: Vec<bool> = Vec::new();
    for &(_, l) in a.defer_g.iter() {
        if want.len() <= l as usize {
            want.resize(l as usize + 1, false);
        }
        want[l as usize] = true;
    }
    let mut pt = phase::p0();
    // (section 113D, `be2` bit 1: a trace encoded while it was selected is only linked)
    let mut em = match a.direct.take() {
        Some(d) => d.link(&want),
        None => x86::emit_ex(&a.prog, &want),
    }
    .map_err(|e| abort_err("x86", format!("x86: {e:?}")))?;
    pt = phase::p1(28, pt);
    // Section 107 (`headadapt`): copies of the loop body at other head offsets behind the code, and the selector the run time patches to the fastest
    // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
    let headadapt = unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).headadapt };
    let mut hsel: Option<cache::HeadSelInstall> = None;
    if headadapt != 0 && !emurun && !emuverify && !act.side {
        hsel = head_variants(&mut a, &mut em, &mut want, headadapt);
    }
    phase::add(phase::X86, t_x86);
    pt = phase::p1(29, pt);
    // Section 192BA (`compilerep`, knobs builds): the back end again on the same inputs, results dropped (the warm-versus-cold experiment)
    #[cfg(feature = "jit-knobs")]
    {
        // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
        let k = costlog::reps(unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).compilerep });
        if k > 0 && !emurun && !emuverify {
            let mut first = [0u64; 3];
            let mut last = [0u64; 3];
            let mut done = 0;
            let t_rep0 = phase::now();
            for r in 0..k {
                let t = phase::now();
                let mut fz = asm::fuse::body(
                    ir,
                    &rec.writeback,
                    &end,
                    &end_hints,
                    &ropts,
                    &env,
                    opts,
                    fuse_lim,
                    fuse_cov,
                    be2,
                    fastemit,
                );
                let al2 = match fz.as_mut() {
                    Some(f) => f.allocation(),
                    None => match ra::allocate_hinted(ir, &end, &end_hints, &ropts) {
                        Ok(a) => a,
                        Err(_) => break,
                    },
                };
                let t_ra2 = phase::now();
                let a2 = match fz.take() {
                    Some(f) => asm::assemble_dl_in(
                        ir,
                        &al2,
                        &snaps,
                        &rec.writeback,
                        &env,
                        dlink_in.as_ref(),
                        Some(f.into_body()),
                        pure_rec_plan.as_ref(),
                        outer_simd_plan.as_ref(),
                    ),
                    None => asm::assemble_snaps(
                        ir,
                        &al2,
                        &snaps,
                        &rec.writeback,
                        &env,
                        dlink_in.as_ref(),
                    ),
                };
                let Ok(mut a2) = a2 else { break };
                let t_asm2 = phase::now();
                let em2 = match a2.direct.take() {
                    Some(d) => d.link(&want),
                    None => x86::emit_ex(&a2.prog, &want),
                };
                let t_x862 = phase::now();
                drop(em2);
                let cost = [
                    t_ra2.wrapping_sub(t),
                    t_asm2.wrapping_sub(t_ra2),
                    t_x862.wrapping_sub(t_asm2),
                ];
                if r == 0 {
                    first = cost;
                }
                last = cost;
                done += 1;
            }
            costlog::note_reps(first, last, done, phase::now().wrapping_sub(t_rep0));
        }
    }
    // Section 219CB: the shadow back end (a candidate; its result is dropped) and the census of the IR
    #[cfg(feature = "jit-knobs")]
    {
        match shadow::mode() {
            2 => shadow::census(ir, act.side),
            1 if !emurun && !emuverify => {
                let t0 = phase::now();
                let r = shadow::run(&shadow::In {
                    ir,
                    env: &env,
                    writeback: &rec.writeback,
                    side: act.side,
                    no: act.id.slot as u32,
                });
                let c = phase::now().wrapping_sub(t0);
                let tail = if ir.rec_call.is_some() {
                    "rc"
                } else if ir.rec_ret.is_some() {
                    "rr"
                } else if ir.loop_at.is_some() {
                    "loop"
                } else {
                    "plain"
                };
                costlog::note_shadow(
                    c,
                    r.map(|d| {
                        (
                            d.bytes,
                            d.stubs,
                            format!("ok-{tail}-s{}-g{}", d.spills, d.guards),
                        )
                    })
                    .map_err(|w| format!("{w:?}")),
                );
            }
            _ => {}
        }
    }
    phase::size(phase::SZ_INS, ir.ins.len());
    phase::size(phase::SZ_SNAPS, ir.snaps.len());
    phase::size(phase::SZ_SNAPENTS, ir.snapmap.len());
    // (section 80.5: the snapshot redundancy statistics only with `RUSTYNAIL_JIT_SNAPSTAT=1`: they cost instructions inside the timed pipeline)
    static SNAPSTAT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *SNAPSTAT.get_or_init(|| rn_core::env_cache::get("RUSTYNAIL_JIT_SNAPSTAT") == Some("1"))
        && phase::now() != 0
    {
        let (mut same, mut dup) = (0usize, 0usize);
        for s in 1..ir.snaps.len() as u32 {
            let (a, b) = (ir.snap_entries(s - 1), ir.snap_entries(s));
            let k = b.iter().filter(|e| a.contains(e)).count();
            same += k;
            if a == b && ir.snaps[s as usize].nframes == ir.snaps[s as usize - 1].nframes {
                dup += 1;
            }
        }
        phase::size(phase::SZ_SNAPSAME, same);
        phase::size(phase::SZ_SNAPDUP, dup);
        if side.is_some() {
            phase::size(phase::SZ_SIDESAME, same);
            phase::size(phase::SZ_SIDEENTS, ir.snapmap.len());
        }
    }
    phase::size(phase::SZ_OPS, a.prog.ops.len());
    phase::size(phase::SZ_BYTES, em.code.len());
    if let Some(dir) = crate::dump_dir() {
        // debugging aid (section 121D): the machine code of each trace as assembled (rel32 targets outside the block are not relocated yet)
        let _ = std::fs::write(format!("{dir}/trace-{}.bin", act.id.slot), &em.code);
    }
    let entry_off =
        em.label_off[entry as usize].ok_or_else(|| abort_err("x86", "entry unbound"))?;
    // S1: the offsets of the patchable `nop`s of the deferred snapshots and of the shared exit routine
    let mut doffs: Vec<(u32, usize)> = Vec::with_capacity(a.defer_g.len());
    for &(k, l) in &a.defer_g {
        let off =
            em.label_off[l as usize].ok_or_else(|| abort_err("x86", "deferred stub unbound"))?;
        doffs.push((k, off));
    }
    // (only with deferred stubs: under the emulator `a.prog` was replaced and the label means nothing in `em`)
    let shared_off = if doffs.is_empty() {
        None
    } else {
        a.shared_label
            .and_then(|l| em.label_off.get(l as usize).copied().flatten())
    };
    // S1: the branches to each deferred stub's `nop` (a `jmp` or `jcc rel32`, checked by their opcode bytes; anything else keeps going through the `nop`)
    let mut dsites: Vec<Vec<(usize, usize)>> = Vec::new();
    if !doffs.is_empty() {
        dsites = vec![Vec::new(); snaps.len()];
        let mut snap_of: Vec<u32> = vec![u32::MAX; want.len()];
        for &(k, l) in &a.defer_g {
            snap_of[l as usize] = k;
        }
        for &(l, pos, end) in &em.refs {
            let k = snap_of.get(l as usize).copied().unwrap_or(u32::MAX);
            let branch = (pos >= 1 && em.code[pos - 1] == 0xE9)
                || (pos >= 2 && em.code[pos - 2] == 0x0F && em.code[pos - 1] & 0xF0 == 0x80);
            if k != u32::MAX && branch {
                dsites[k as usize].push((pos, end));
            }
        }
    }
    let defer_ctx = a.defer.take();
    let e2_off = e2_label.and_then(|l| em.label_off[l as usize]).unwrap_or(0);
    let i2_off = a.inner2.and_then(|l| em.label_off[l as usize]).unwrap_or(0);
    let i2_sig = if i2_off != 0 {
        exit::e2_intern(&a.i2_req)
    } else {
        0
    };
    let e2n_off = if e2_off != 0 {
        a.entry2n
            .and_then(|l| em.label_off[l as usize])
            .unwrap_or(0)
    } else {
        0
    };
    let e2_sig = if e2_off != 0 {
        exit::e2_intern_room(&a.e2_req, ir.extent, ir.depth)
    } else {
        0
    };
    // R1: the third entry (only for the real program, like the second)
    let (e3_off, e3_sig) = match a.entry3 {
        Some(l) if e2_off != 0 && !emurun && !emuverify && !a.carry.is_empty() => {
            match (em.label_off[l as usize], vbreg) {
                (Some(off), Some(r)) if off != 0 => (
                    off,
                    exit::carry_intern(exit::CarryInfo {
                        dsts: a.carry.clone(),
                        budget: a.carry_budget,
                        budget_reg: r,
                        room: (ir.extent, ir.depth),
                        e2sig: e2_sig,
                    }),
                ),
                _ => (0, 0),
            }
        }
        _ => (0, 0),
    };
    if act.verbose >= 2 && (e3_off != 0 || carry_env.1 != 0) {
        eprintln!(
            "[trace] carry: root e3 {e3_off:#x} sig {e3_sig} dsts {:?}; link to sig {} (head {:#x})",
            a.carry, carry_env.1, carry_env.0
        );
    }
    phase::p1(30, pt);
    // Q3: the shape of the compile (IR + register allocation text, free of trace numbers and addresses of the
    // trace's own counters) identifies a re-compile that would repeat a flushed generation
    // (P-G: hashed from the structures; the text itself is built only for `RUSTYNAIL_JIT_DUMP`)
    let t_h = phase::now();
    // Section 53 (`SIDEHASH`): only a root trace's hash is ever compared
    // Section 136X.3: with the kept data a root's hash is made now only when the install compares it (its head has a flushed generation); a trace
    // flushed for a re-record makes it from the kept data then (`cache::flush`), so the rule sees the same hashes
    let hash = if act.side || lazyexit && cache::flushed_hash_of(st, act.id) == 0 {
        0
    } else {
        cache::shape_hash_ir(ir, al)
    };
    phase::add(phase::HASH, t_h);
    let t_inst = phase::now();
    let pt = phase::p0();
    let text = act
        .dump
        .then(|| format!("{}\n{}", print::dump(ir), ra::dump(ir, &al)));
    // section 122B.1: the label behind each poll's branch is where the trace resumes (124B.2: bound in the body)
    let poll_offs: Vec<(u32, usize)> = a
        .poll_back
        .iter()
        .map(|&(k, l)| (k, em.label_off[l as usize].unwrap_or(0)))
        .collect();
    if asm::asmmap_on() {
        // debugging aid: per IR instruction its code offset, op and guard flag (written by `cache::install` as `code-<no>.irmap`)
        let m: Vec<(u32, usize, String, bool)> = a
            .irmap
            .iter()
            .map(|&(r, l)| {
                let ins = ir.ins[r as usize];
                (
                    r,
                    em.label_off[l as usize].unwrap_or(0),
                    format!("{:?}", ins.op),
                    ins.flags & ir::F_GUARD != 0,
                )
            })
            .collect();
        cache::set_irmap(m);
    }
    // Section 187AV (`dj`): where the proven link sequence of this side trace starts
    let dj_at: Vec<(usize, asm::DjKind, u64, u32)> = if emurun || emuverify {
        Vec::new()
    } else {
        a.dj_sites
            .iter()
            .filter_map(|s| em.label_off[s.label as usize].map(|o| (o, s.kind, s.cell, s.facts)))
            .collect()
    };
    #[cfg(feature = "jit-knobs")]
    if costlog::on() {
        costlog::note_final(
            ir.ins.len(),
            ir.snaps.len(),
            ir.snapmap.len(),
            snaps.len(),
            a.defer_g.len(),
            em.code.len(),
        );
    }
    let newid = cache::install(
        st,
        act.id,
        cache::TraceInstall {
            code: em.code,
            entry_off,
            inner_off: a.inner.and_then(|l| em.label_off[l as usize]).unwrap_or(0),
            i2_off,
            i2_sig,
            e2_off,
            e2n_off,
            e2_sig,
            e3_off,
            e3_sig,
            ce_off: if emurun || emuverify {
                0
            } else {
                a.entry_c
                    .and_then(|l| em.label_off[l as usize])
                    .unwrap_or(0)
            },
            rec_ret: ir.rec_ret.is_some(),
            noretf_exits: ir
                .ins
                .iter()
                .filter(|i| i.op == ir::TOp::Lroot)
                .map(|i| ir::aux_snap(i.aux))
                .collect(),
            ret_late_snap: (ir.rec_ret.is_some() && rec_late)
                .then(|| ir.ins.last().map(|i| ir::aux_snap(i.aux)))
                .flatten(),
            dl_off: if emurun || emuverify {
                0
            } else {
                a.entry_dl
                    .and_then(|l| em.label_off[l as usize])
                    .unwrap_or(0)
            },
            carry_link: ir.carry_link,
            hsel,
            text,
            hash,
            weight: ir.ins.len() as u32,
            unrolled: ir.rec_call.is_some_and(|rc| rc.ninl != 0),
            idfold: ir.idfold,
            midfold: ir.midfold,
        },
    )
    .map_err(|e| PipeErr {
        kind: Fail::Done,
        detail: format!("install: {e:?}"),
    })?;
    phase::add(phase::INSTALL, t_inst);
    phase::p1(31, pt);
    // Section 195BD: the manifest's shape hash is made after the install window; its cost is booked in the cost log's `man_tot` column (out of `pipeline`)
    #[cfg(feature = "jit-knobs")]
    if costlog::manifest_on() {
        let t = phase::now();
        let shape = cache::shape_hash_ir(ir, al);
        costlog::note_shape(
            shape,
            if t != 0 {
                phase::now().wrapping_sub(t)
            } else {
                0
            },
        );
    }
    // Section 77.3 (`uvk`): the closures the trace holds by identity flush it when collected; writes into read-only variables flush it
    if let Some(cls) = record::take_uvk_closures() {
        cache::uvk_register(st, newid, &cls);
    }
    for (off, kind, cell, facts) in dj_at {
        match (kind, side_env) {
            (asm::DjKind::Rec, _) => cache::dj_register(st, newid, off, kind, cell, 0),
            (asm::DjKind::RecF, _) => cache::dj_register(st, newid, off, kind, cell, facts),
            (_, Some(sd)) if sd.link2_cell != 0 => {
                cache::dj_register(st, newid, off, kind, sd.link2_cell, sd.link2_sig)
            }
            _ => {}
        }
    }
    // Section 52 (`resink`): the parent's exit enters this side trace without materialising the tables it replays
    if act.side {
        cache::set_rcell(
            st,
            newid,
            ir.resink && !crate::tr::mutants::active("resink_rcell_skip"),
        );
    }
    if link_root {
        cache::note_nest(st, side.is_some_and(|s| s.frame_link));
    }
    cache::set_trace_loop_info(
        st,
        newid,
        ir.loop_at.is_some(),
        act.side.then_some(side_link_target).flatten(),
    );
    cache::note_inner(st, rec.inner_link && !act.side, rec.inner_ret);
    cache::note_stitch_use(st, rec.stitch_use);
    // section 78.7 (`stitch` bit 6): the continuation head the final stitching exit leads into
    if let (Some((p, pc)), true) = (rec.stitch_feeds, rec.stitched) {
        // SAFETY: the prototype is one of the recording's frames or the caller of its root frame, alive while the trace is installed (its closure is on the stack).
        if let Some(pr) = cache::proto_ref(unsafe { &*(p as *const rn_core::func::Proto) }) {
            cache::mark_stitch_fed(st, pr, pc);
        }
    }
    // T9 (`innerlink`): the head this root's frame-linking exit enters (the return half reads it)
    if let Some(si) = side.filter(|s| s.frame_link && !act.side) {
        // SAFETY: an inlined callee of the trace, registered as a dependency (TR32) and live.
        let p = unsafe { &*(si.link_proto.0 as *const rn_core::func::Proto) };
        if let Some(lpr) = cache::proto_ref(p) {
            cache::mark_linked_in(st, lpr, si.link_pc);
        }
    }
    if act.side && side.is_some_and(|s| s.frame_link) {
        cache::note_side_frame_link(st);
    }
    if stitched {
        cache::note_stitch(st);
    }
    cache::note_hk_fused(st, hk_fused, hk_split);
    let gk = exit::guard_kinds(ir);
    let la = record::last_la_sites();
    // S1: the deferred stubs (where their `nop`s are)
    let defer = match (defer_ctx, shared_off, cache::trace_block(st, newid)) {
        (Some(ctx), Some(so), Some((base, _))) if !doffs.is_empty() => {
            let n = snaps.len();
            let mut patch_at = vec![0usize; n];
            for &(k, off) in &doffs {
                patch_at[k as usize] = base + off;
            }
            for v in dsites.iter_mut() {
                for (pos, end) in v.iter_mut() {
                    *pos += base;
                    *end += base;
                }
            }

            Some(Box::new(exit::DeferInfo {
                ctx,
                patch_at,
                sites: dsites,
                shared_exit: base + so,
                built: (0..n).map(|_| std::cell::Cell::new(0)).collect(),
                failed: (0..n).map(|_| std::cell::Cell::new(false)).collect(),
                seen: (0..n).map(|_| std::cell::Cell::new(0)).collect(),
                count: (0..n).map(|_| std::cell::Cell::new(None)).collect(),
                // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
                stubn: unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).stubn }.min(255) as u8,
                shared: Default::default(),
                dl_ok: {
                    let v: Vec<std::cell::Cell<bool>> =
                        (0..n).map(|_| std::cell::Cell::new(false)).collect();
                    for &k in &dl_ok {
                        if let Some(x) = v.get(k as usize) {
                            x.set(true);
                        }
                    }
                    v
                },
            }))
        }
        _ => None,
    };
    if !doffs.is_empty() && defer.is_none() {
        // (never: a deferred stub always jumps to the embedded shared exit routine, and the trace was installed just now)
        cache::request_flush(st, newid, cache::FlushWhy::Off);
        return Err(PipeErr {
            kind: Fail::Done,
            detail: "lazystub: no shared exit routine".into(),
        });
    }
    // section 122B.1: the address behind each poll, per snapshot (a snapshot with two polls at different places gets none)
    let mut poll_back: Vec<(u32, usize)> = Vec::new();
    if let Some((base, _)) = cache::trace_block(st, newid) {
        for &(k, off) in &poll_offs {
            match poll_back.iter_mut().find(|(s, _)| *s == k) {
                Some(e) => e.1 = 0,
                None => poll_back.push((k, if off == 0 { 0 } else { base + off })),
            }
        }
    }
    // section 122B.1: the collector keeps the room this trace's entry checks ask for (`keeproom`)
    // SAFETY: the per-state data is live.
    if unsafe { (&(*crate::rt::data_ptr(st)).tr.cfg.limits).gcdefer } & 8 != 0 {
        rn_core::state::jit_keep_room(usize::from(ir.extent), usize::from(ir.depth));
    }
    let mut shape_back: Vec<(u32, usize)> = Vec::new();
    if let Some((base, _)) = cache::trace_block(st, newid) {
        for &(k, l) in &a.shape_back {
            let Some(off) = em.label_off.get(l as usize).copied().flatten() else {
                continue;
            };
            match shape_back.iter_mut().find(|(s, _)| *s == k) {
                Some(e) if e.1 != base + off => e.1 = 0,
                Some(_) => {}
                None => shape_back.push((k, base + off)),
            }
        }
    }
    let meta = ExitMeta {
        poll_back,
        shape_back,
        root_code: rootp.code_ptr(),
        snaps,
        exits: descs,
        vb: env.vb(),
        counters,
        cells,
        peeled: ir.loop_at.is_some(),
        root_loop_memo: std::cell::Cell::new((0, false)),
        // R2: a side trace that checks its own room fails through its start snapshot BEFORE the check: the room an exit of it
        // can promise to a side trace attached to that exit is the parent's (the later exits could promise more, which is not worth a
        // second number: a child that needs more checks its own room)
        extent: if side_room && !crate::tr::mutants::active("side_room_meta_full") {
            act.max_extent
        } else {
            ir.extent
        },
        depth: if side_room && !crate::tr::mutants::active("side_room_meta_full") {
            act.max_ci
        } else {
            ir.depth
        },
        frame_cells: frame_cells_on,
        lazy,
        seg_oracle: if opts.verify && !ir.segs.is_empty() {
            al.nspill + asm::ORACLE_SLOT_K + 1
        } else {
            0
        },
        defer,
        v3_rerec: false,
    };
    let attached = cache::attach_exits(st, newid, meta);
    if attached.is_some() && !gk.is_empty() {
        cache::set_gkinds(st, newid, gk, &dbl);
    }
    if attached.is_some() && !la.is_empty() {
        cache::set_la_sites(st, newid, la);
    }
    if attached.is_some() && !act.side && ir.hoisted {
        cache::set_hoisted(st, newid, true);
    }
    if attached.is_some() && !ir.dyn_sites.is_empty() {
        cache::set_dyn_sites(st, newid, ir.dyn_sites.clone());
    }
    if attached.is_some() && !act.side {
        // P3 (`ncallee`): does the entry segment of this root hold a callee identity guard (the guards `Asm::entry_kind` treats as entry checks)?
        let lp = ir.loop_at.map(|l| (l - ir::REF_BIAS) as usize);
        let ec = ir.ins.iter().enumerate().any(|(k, i)| {
            i.flags & ir::F_GUARD != 0 && i.op == ir::TOp::Eqref && lp.is_none_or(|l| k < l) && {
                let s = &ir.snaps[ir::aux_snap(i.aux) as usize];
                s.map.1 == 0 && s.nframes == 0 && s.frame == 0 && s.top == 0
            }
        });
        if ec {
            cache::set_entry_callee(st, newid, true);
        }
        // Section 81.2 (`eflazy`): the type checks of the entry segment (checked `SLOAD`s on an empty-map snapshot), compared with the stack of a failing
        // entry when the head's entry failures get persistent
        let et: Vec<(u16, ir::Ty)> = ir
            .ins
            .iter()
            .enumerate()
            .filter(|&(k, i)| {
                i.flags & ir::F_GUARD != 0
                    && i.op == ir::TOp::Sload
                    && ir::aux_bits(i.aux) & 1 != 0
                    && ir::aux_bits(i.aux) & ir::SLOAD_LAZY == 0
                    && lp.is_none_or(|l| k < l)
                    && usize::from(i.a) < 64
                    && {
                        let s = &ir.snaps[ir::aux_snap(i.aux) as usize];
                        s.map.1 == 0 && s.nframes == 0 && s.frame == 0 && s.top == 0
                    }
            })
            .map(|(_, i)| (i.a, i.t))
            .collect();
        if !et.is_empty() {
            cache::set_entry_tys(st, newid, et);
        }
    }
    if attached.is_none() {
        // never leave a trace without exit metadata
        cache::request_flush(st, newid, cache::FlushWhy::Off);
        return Err(PipeErr {
            kind: Fail::Done,
            detail: "attach_exits: stale".into(),
        });
    }
    if let Some(prog) = emu_prog {
        let labels = Arc::new(crate::emu::label_table_of(&prog));
        let verifiable = !ir.ins.iter().any(|i| {
            matches!(
                i.op,
                ir::TOp::Astore
                    | ir::TOp::Ustore
                    | ir::TOp::Hstore
                    | ir::TOp::Tbar
                    | ir::TOp::Atouch
                    // F3: class-A helpers allocate / insert / move the length hint on the live heap
                    | ir::TOp::Tnew
                    | ir::TOp::Newref
                    | ir::TOp::Tlen
                    | ir::TOp::Tset
                    | ir::TOp::Tvirt
                    | ir::TOp::Tnext
                    | ir::TOp::Snew
                    | ir::TOp::Strto
                    | ir::TOp::Concat
                    | ir::TOp::Lib
                    // N2b: the native run moves the frame below the private copy the re-run uses (`+emurun` runs on the live frame)
                    | ir::TOp::Retf
                    | ir::TOp::Lroot
                    | ir::TOp::Tailf
            ) || is_uv_identity_guard(&ir, i)
        });
        let t = EmuTrace {
            labels,
            entry: a.entry,
            prog,
            extent: usize::from(ir.extent),
            verifiable,
            root,
            head_pc: pc,
            head_ptr: env.head,
            exit_fn: env.exit_handler,
            calln_fn: env.calln,
            entry_fail_fn: env.entry_fail_fn,
            ci_spare_fn: env.ci_spare_fn,
            ci_spare_root_fn: env.ci_spare_root_fn,
            midfold_fn: env.midfold_fn,
        };
        let key = (crate::rt::data_ptr(st) as usize, newid.slot);
        EMU.with(|e| e.borrow_mut().insert(key, Rc::new(t)));
        if emuverify {
            exit::set_probe(Some(verify_probe));
        }
    }
    if !ir.segs.is_empty() {
        sink::RETF_TRACES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // E1: the code-growth rule of an unrolled family (after everything above used the new trace: it may flush the family)
    if act.side {
        cache::unroll_code_rule(st, newid);
    }
    jit_hooks::rec_request_enter();
    Ok(())
}

fn area_arg0() -> M {
    M {
        base: Base::Cnt,
        off: (exit_area::FROM_R15 as usize + exit_area::ARGS) as i32,
    }
}

/// N1: `EQ UVREL(uref), 16 * slot`, the identity guard of an upvalue that is a slot of the root frame. `UVREL` is the address of
/// the upvalue's value relative to the frame base, which the `+emuverify` re-run (a private copy of the frame at another address)
/// cannot reproduce: such a trace is not verifiable (`+emurun` runs on the live frame and does check it).
fn is_uv_identity_guard(ir: &ir::TraceIr, i: &ir::Ins) -> bool {
    i.op == ir::TOp::Eq
        && [i.a, i.b].iter().any(|&o| {
            ir::TraceIr::is_ins(o) && ir.ins[usize::from(o - ir::REF_BIAS)].op == ir::TOp::Uvrel
        })
}

/// `+emurun`: the installed code is this stub; it runs the trace in the emulator ([`jit_tr_emurun`]) and then continues
/// at the landing address the emulation (the exit handler or an inline stub) produced, re-establishing the pinned
/// registers for `thread.ci` as the shared exit routine does.
fn emurun_stub(p: &mut Program, env: &asm::AsmEnv, slot: u32) -> L {
    let l = p.label();
    p.push(Op::Bind(l));
    p.push(Op::CallH {
        f: jit_tr_emurun as *const () as usize as u64,
        a: slot,
        b: 0,
    });
    // F6: non-zero = the emulated exit handler recorded a memory error (TR29.3); like the shared exit routine, leave
    // compiled code with `JitExit::Error` (the frame was restored by the handler)
    let err = p.label();
    p.push(Op::Br {
        cc: crate::ir::Cc::Ne,
        a: 0,
        b: crate::ir::Src::Imm(0),
        to: err,
    });
    p.push(Op::Ld {
        dst: 1,
        w: W::B8,
        m: M {
            base: Base::Thread,
            off: thr::CI as i32,
        },
    });
    p.push(Op::SetCi(1));
    p.push(Op::ReloadFrame {
        stack_off: env.stack_off,
    });
    p.push(Op::Ld {
        dst: 2,
        w: W::B8,
        m: M {
            base: Base::Reg(1),
            off: ci_layout::KCACHE as i32,
        },
    });
    p.push(Op::SetK(2));
    p.push(Op::Ld {
        dst: 3,
        w: W::B8,
        m: area_arg0(),
    });
    // landing address 0: the handler started a side recording, leave for the interpreter (as the shared routine does)
    let go = p.label();
    p.push(Op::Br {
        cc: crate::ir::Cc::Ne,
        a: 3,
        b: crate::ir::Src::Imm(0),
        to: go,
    });
    p.push(Op::Ret(jit_hooks::JitExit::Continue as u32));
    p.push(Op::Bind(go));
    p.push(Op::JmpR(3));
    p.push(Op::Bind(err));
    p.push(Op::Ret(jit_hooks::JitExit::Error as u32));
    l
}

/// `+emuverify`: a new entry in front of the native trace snapshots the entry state ([`jit_tr_emuverify_pre`]).
fn emuverify_stub(p: &mut Program, native_entry: L, slot: u32) -> L {
    let l = p.label();
    p.push(Op::Bind(l));
    p.push(Op::CallH {
        f: jit_tr_emuverify_pre as *const () as usize as u64,
        a: slot,
        b: 0,
    });
    p.push(Op::Jmp(native_entry));
    l
}

/// The frame base (`rbx`): register 0 of the frame of `ci`.
///
/// # Safety
/// `th` and `ci` are the live thread and one of its frames.
unsafe fn frame_of(th: *mut Thread, ci: *mut CallInfo, stack_off: usize) -> *mut u8 {
    // SAFETY: contract; the offsets are the layout of `Thread` / `CallInfo` (jit_layout).
    unsafe {
        let stack = *th.cast::<u8>().add(stack_off).cast::<usize>();
        let func = *ci.cast::<u8>().add(ci_layout::FUNC).cast::<usize>();
        (stack + (func + 1) * 16) as *mut u8
    }
}

/// Helpers of an emulation that runs on the live state: every `CallH` calls the real `extern "C"` helper.
struct LiveHelpers;

impl Helpers for LiveHelpers {
    unsafe fn call(&mut self, f: u64, a: u32, b: u32, env: &Env, _frame: *mut u8) -> HelperOut {
        // SAFETY: `f` is the address of an `extern "C" fn(thread, ci, u32, u32) -> u32` the assembler embedded
        // (exit handler, helpers); the arguments are the live thread and root frame.
        let r = unsafe {
            let func: unsafe extern "C" fn(*mut u8, *mut u8, u32, u32) -> u32 =
                std::mem::transmute(f as usize);
            func(env.thread, env.ci, a, b)
        };
        HelperOut {
            result: r,
            new_frame: None,
        }
    }
}

fn emu_lookup(st: &mut State, slot: u32) -> Rc<EmuTrace> {
    let key = (crate::rt::data_ptr(st) as usize, slot);
    EMU.with(|e| e.borrow().get(&key).cloned())
        .expect("`+emurun` trace without an emulation entry")
}

/// `jit_tr_emurun(thread, ci, slot, 0)`: runs trace `slot` in the emulator on the live state (`+emurun`, 9.6). The
/// emulation ends at a `JmpR` out of the program (an exit); its target is left in `ExitArea.args[0]`.
///
/// # Safety
/// Called only from the `+emurun` stub with the running thread and its current Lua frame.
pub unsafe extern "C" fn jit_tr_emurun(
    th: *mut Thread,
    ci: *mut CallInfo,
    slot: u32,
    _b: u32,
) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`.
    let mut st = unsafe { jit_hooks::state_from_thread(th.cast()) };
    let t = emu_lookup(&mut st, slot);
    let budget = crate::rt::cnt_ptr(&mut st);
    let stack_off = thr::stack_ptr_offset(&mut st);
    // SAFETY: the live thread and frame (contract).
    let (frame, k) = unsafe {
        (
            frame_of(th, ci, stack_off),
            *ci.cast::<u8>().add(ci_layout::KCACHE).cast::<*const u8>(),
        )
    };
    let env = Env {
        frame,
        ci: ci.cast(),
        thread: th.cast(),
        k,
        cnt: budget,
    };
    let mut emu = Emu::with_labels(Arc::clone(&t.labels), t.entry);
    // SAFETY: `env` describes the live frame; the helpers are the real ones (as the native code would call).
    let u = unsafe { emu.run(&t.prog, &[], &env, u64::MAX, &mut LiveHelpers) };
    let target = match u {
        // the shared exit routine returned to the interpreter (F2a: a side recording started at the exit)
        Until::Stop(Stop::Ret(c)) if c == jit_hooks::JitExit::Continue as u32 => 0,
        // F6: the emulated shared routine returned `JitExit::Error` (memory error while materialising a sunk table):
        // tell the stub to leave compiled code with the same status
        Until::Stop(Stop::Ret(c)) if c == jit_hooks::JitExit::Error as u32 => return 1,
        Until::Stop(Stop::Unsupported) => emu.jmp_target().expect("emurun: a JmpR target"),
        u => panic!("emurun: {u:?}"),
    };
    // SAFETY: the area follows the budget word.
    unsafe {
        (*budget
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<ExitArea>())
        .args[0] = target;
    }
    0
}

/// `jit_tr_emuverify_pre(thread, ci, slot, 0)`: records the entry state of a trace without stores (the frame, the
/// budget word and the exit area).
///
/// # Safety
/// Called only from the `+emuverify` stub with the running thread and its current Lua frame.
pub unsafe extern "C" fn jit_tr_emuverify_pre(
    th: *mut Thread,
    ci: *mut CallInfo,
    slot: u32,
    _b: u32,
) -> u32 {
    // SAFETY: `th` is the live thread.
    let mut st = unsafe { jit_hooks::state_from_thread(th.cast()) };
    let t = emu_lookup(&mut st, slot);
    VERIFY.with(|v| *v.borrow_mut() = None);
    if !t.verifiable {
        return 0;
    }
    let budget = crate::rt::cnt_ptr(&mut st);
    let stack_off = thr::stack_ptr_offset(&mut st);
    let n = (t.extent + 1) * 2;
    // SAFETY: the frame has at least `extent` slots (TR6a ran before the stub? no: the stub runs before TR6, so
    // clamp to the stack): the closure slot sits right below register 0 and `extent + 1` slots are in the stack
    // whenever the trace is going to run; when TR6 would fail the copy is merely larger than needed but inside the
    // stack limit check below.
    let frame = unsafe { frame_of(th, ci, stack_off) };
    let stack_size = st.stack_size();
    // SAFETY: as above.
    let func = unsafe { *ci.cast::<u8>().add(ci_layout::FUNC).cast::<usize>() };
    if func + 1 + t.extent + 1 >= stack_size {
        return 0; // TR6 fails: no trace run to verify
    }
    let mut fr = vec![0u64; n];
    // SAFETY: `[frame - 16, frame + extent * 16)` is inside the stack (checked above).
    unsafe { std::ptr::copy_nonoverlapping(frame.sub(16), fr.as_mut_ptr().cast::<u8>(), n * 8) };
    // the whole `BudgetHdr`: budget word, exit area and (P2-3c `fpool`) the double-constant pool the trace addresses as `[r15 + disp]`
    let hbytes = std::mem::size_of::<crate::rt::BudgetHdr>();
    let hsz = hbytes.div_ceil(8);
    let mut hdr = vec![0u64; hsz];
    // SAFETY: the header and area are one allocation behind the budget word.
    unsafe {
        std::ptr::copy_nonoverlapping(budget.cast::<u8>(), hdr.as_mut_ptr().cast::<u8>(), hbytes);
    }
    // SAFETY: `ci` is the live running frame (contract).
    let trap = unsafe { *ci.cast::<u8>().add(ci_layout::TRAP).cast::<i32>() };
    VERIFY.with(|v| {
        *v.borrow_mut() = Some(VerifyPre {
            slot,
            th,
            ci,
            frame: fr,
            hdr,
            trap,
        });
    });
    0
}

/// Helpers of the verification re-run: the exit handler is intercepted (the native run already did the exit), pure
/// helpers run on the copy.
struct VerifyHelpers<'a> {
    t: &'a EmuTrace,
    exit_reached: bool,
}

impl Helpers for VerifyHelpers<'_> {
    unsafe fn call(&mut self, f: u64, a: u32, _b: u32, env: &Env, _frame: *mut u8) -> HelperOut {
        // SAFETY: `env.cnt` is the private copy of the budget word and area.
        let area = unsafe {
            &mut *env
                .cnt
                .cast::<u8>()
                .add(exit_area::FROM_R15 as usize)
                .cast::<ExitArea>()
        };
        if f == self.t.exit_fn {
            self.exit_reached = true;
            area.args[0] = VERIFY_SENTINEL;
        } else if f == self.t.calln_fn {
            area.args[0] = asm::calln_core(a, area.args[0], area.args[1]);
        } else if f == self.t.entry_fail_fn
            || f == self.t.ci_spare_fn
            || f == self.t.ci_spare_root_fn
        {
            // the head counters are restored by the caller
        } else if f == self.t.midfold_fn && f != 0 {
            // E5 / section 79.4: the region check only reads the frame (its receiver and closure, which no trace writes): run it for real
            // SAFETY: as `LiveHelpers::call`: the address of `cache::jit_tr_midfold_check`, the live thread and root frame.
            let r = unsafe {
                let func: unsafe extern "C" fn(*mut u8, *mut u8, u32, u32) -> u32 =
                    std::mem::transmute(f as usize);
                func(env.thread, env.ci, a, _b)
            };
            return HelperOut {
                result: r,
                new_frame: None,
            };
        } else {
            panic!("emuverify: unexpected helper {f:#x}");
        }
        HelperOut {
            result: 0,
            new_frame: None,
        }
    }
    unsafe fn call_d(&mut self, f: u64, _args: [u64; 4], _env: &Env) -> u64 {
        panic!("emuverify: unexpected helper {f:#x}");
    }
}

const VERIFY_SENTINEL: u64 = 0xE0E0_0000_0000_0001;

static VERIFIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Number of native exits `+emuverify` has re-run in the emulator and compared so far (tests).
pub fn emuverify_count() -> u64 {
    VERIFIED.load(std::sync::atomic::Ordering::Relaxed)
}

/// The `+emuverify` probe (called inside the exit handler after the native exit was restored): re-runs the trace in the
/// emulator from the entry copy and compares the exit and the values of every slot the snapshot restores.
fn verify_probe(st: &mut State, id: TrId) {
    let Some(pre) = VERIFY.with(|v| v.borrow_mut().take()) else {
        return;
    };
    if pre.slot != id.slot {
        return;
    }
    let t = emu_lookup(st, id.slot);
    let Some((_, meta)) = cache::exit_meta(st, id.slot) else {
        return;
    };
    let real = crate::rt::cnt_ptr(st);
    // SAFETY: the area follows the budget word.
    let real_area = unsafe {
        &*real
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<ExitArea>()
    };
    // S4: a native shape-guard exit is not replayed: its handler has just filled the table's layout id, so the emulation (which reads the live table) would
    // pass the guard that the native run missed and leave somewhere else
    if real_area.exitno & exit::EXIT_SHAPE != 0 {
        return;
    }
    let mut fr = pre.frame;
    let mut hdr = pre.hdr;
    let stack_off = thr::stack_ptr_offset(st);
    // SAFETY: the thread and frame of the activation that is exiting (still live inside its handler).
    let k = unsafe {
        *pre.ci
            .cast::<u8>()
            .add(ci_layout::KCACHE)
            .cast::<*const u8>()
    };
    let _ = stack_off;
    let env = Env {
        // SAFETY: slot 0 of the copy is slot 1 of `fr` (two words per slot).
        frame: unsafe { fr.as_mut_ptr().cast::<u8>().add(16) },
        ci: pre.ci.cast(),
        thread: pre.th.cast(),
        k,
        cnt: hdr.as_mut_ptr().cast::<i32>(),
    };
    // the emulation books entries in the head's counters again: save and restore them
    let head_state = head_counters(st, t.root, t.head_pc, t.head_ptr);
    let mut hl = VerifyHelpers {
        t: &t,
        exit_reached: false,
    };
    let mut emu = Emu::with_labels(Arc::clone(&t.labels), t.entry);
    // the live `ci.trap` as it was at entry for the duration of the emulation (see `VerifyPre::trap`)
    // SAFETY: `pre.ci` is the live frame of the activation that is exiting; the field is restored right after the run.
    let live_trap = unsafe {
        let p = pre.ci.cast::<u8>().add(ci_layout::TRAP).cast::<i32>();
        let old = *p;
        *p = pre.trap;
        old
    };
    // SAFETY: `env` describes private copies plus the live thread/ci, which the trace only reads (no stores).
    let u = unsafe { emu.run(&t.prog, &[], &env, u64::MAX, &mut hl) };
    // SAFETY: as above.
    unsafe { *pre.ci.cast::<u8>().add(ci_layout::TRAP).cast::<i32>() = live_trap };
    set_head_counters(st, t.root, t.head_pc, t.head_ptr, head_state);
    assert!(
        matches!(u, Until::Stop(Stop::Unsupported)),
        "emuverify: emulator stopped with {u:?}"
    );
    assert!(
        hl.exit_reached && emu.jmp_target() == Some(VERIFY_SENTINEL),
        "emuverify: the emulation did not exit through the handler (target {:?})",
        emu.jmp_target()
    );
    // SAFETY: as above.
    let emu_area = unsafe {
        &*hdr
            .as_ptr()
            .cast::<u8>()
            .add(exit_area::FROM_R15 as usize)
            .cast::<ExitArea>()
    };
    // S4: the emulation reads the live tables, which the native run has already changed: an inline `NEWREF` cleared a layout id (the emulated shape guard
    // misses where the native one passed), and a native shape-miss exit filled a zero id before this probe (the emulated guard passes where the native one
    // missed). Such a pair of runs is not comparable (the exits agree up to the shape guard, which tests the table, not the trace's state).
    if emu_area.trace_id == real_area.trace_id
        && emu_area.exitno != real_area.exitno
        && (emu_area.exitno | real_area.exitno) & exit::EXIT_SHAPE != 0
    {
        return;
    }
    assert_eq!(
        (emu_area.trace_id, emu_area.exitno),
        (real_area.trace_id, real_area.exitno),
        "emuverify: native and emulated runs left through different exits"
    );
    // the generic twin of an entry stub tags the number with `EXIT_ENTRY` (compared raw above, so the flag agrees)
    let exitno = real_area.exitno & !exit::EXIT_FLAGS;
    let ex = meta.exits[exitno as usize];
    let snap = &meta.snaps[ex.snap as usize];
    let val = |a: &ExitArea, s: exit::ValSrc| -> Option<u64> {
        match s {
            exit::ValSrc::Reg(r) => Some(a.gpr[usize::from(r)]),
            exit::ValSrc::Xmm(x) => Some(a.xmm[usize::from(x)]),
            exit::ValSrc::Spill(k) => Some(a.spill[usize::from(k)]),
            exit::ValSrc::Imm(_) | exit::ValSrc::Stack(_) => None,
        }
    };
    for s in &snap.slots {
        let (n, e) = (val(real_area, s.src), val(emu_area, s.src));
        assert_eq!(
            n, e,
            "emuverify: slot {} of exit {} differs: native {:?} emulated {:?}",
            s.slot, exitno, n, e
        );
    }
    if let ra::Loc::G(r) = meta.vb {
        assert_eq!(
            real_area.gpr[usize::from(r)],
            emu_area.gpr[usize::from(r)],
            "emuverify: the budget differs at exit {}",
            exitno
        );
    }
    VERIFIED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

thread_local! {}

fn head_counters(st: &mut State, root: usize, pc: u32, hp: u64) -> (u32, u32, u32) {
    if hp != 0 {
        // SAFETY: `hp` is the `HeadData` of the trace's head, in the head table of its live root prototype (address-stable).
        let h = unsafe { &*(hp as *const HeadData) };
        return (h.entry_fail.get(), h.entry_ok.get(), h.pending.get());
    }
    // SAFETY: the root prototype is live (the trace is running in it).
    let p = unsafe { &*(root as *const rn_core::func::Proto) };
    cache::proto_ref(p)
        .and_then(|pr| {
            cache::with_tr(st, pr, |tp| {
                let h = tp.head(tp.head_index(pc)?);
                Some((h.entry_fail.get(), h.entry_ok.get(), h.pending.get()))
            })
        })
        .flatten()
        .unwrap_or((0, 0, 0))
}

fn set_head_counters(st: &mut State, root: usize, pc: u32, hp: u64, c: (u32, u32, u32)) {
    if hp != 0 {
        // SAFETY: as in `head_counters`.
        let h = unsafe { &*(hp as *const HeadData) };
        h.entry_fail.set(c.0);
        h.entry_ok.set(c.1);
        h.pending.set(c.2);
        return;
    }
    // SAFETY: as in `head_counters`.
    let p = unsafe { &*(root as *const rn_core::func::Proto) };
    if let Some(pr) = cache::proto_ref(p) {
        cache::with_tr(st, pr, |tp| {
            if let Some(i) = tp.head_index(pc) {
                let h = tp.head(i);
                h.entry_fail.set(c.0);
                h.entry_ok.set(c.1);
                h.pending.set(c.2);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_area_layout_is_frozen() {
        assert_eq!(exit_area::TRACE_ID, 0);
        assert_eq!(exit_area::EXITNO, 4);
        assert_eq!(exit_area::GPR, 8);
        // (P2 bundle 1: 11 general registers, `V9` = `rbp` and `V10` = `r14` added)
        assert_eq!(exit_area::XMM, 8 + 88);
        assert_eq!(exit_area::SPILL, 8 + 88 + 128);
        assert_eq!(exit_area::ARGS, 8 + 88 + 128 + 8 * NSPILL);
        // (BUNDLE-K L1: `lazy_root` right behind `args`; asm reads it only through `exit_area::LAZY_ROOT`)
        assert_eq!(exit_area::LAZY_ROOT, exit_area::ARGS + 32);
        assert_eq!(exit_area::SHAPE_NOFILL, exit_area::LAZY_ROOT + 8);
        // (E5: the verified method pair behind `shape_fills`)
        assert_eq!(exit_area::MF_RECV, exit_area::LAZY_ROOT + 24);
        assert_eq!(exit_area::MF_CL, exit_area::LAZY_ROOT + 32);
        assert_eq!(exit_area::RP, exit_area::LAZY_ROOT + 40);
        assert_eq!(exit_area::SIZE, exit_area::RP + 8 * RP_MAX);
    }

    #[test]
    fn options_parse() {
        assert_eq!(TraceOpts::parse("").unwrap(), TraceOpts::default());
        let o = TraceOpts::parse(
            "-loop -sink,+randra=7 +exitstorm=61 +verify +emurun +emuverify +tracemove",
        )
        .unwrap();
        assert!(!o.loop_opt && !o.sink && o.fold && o.cse && o.fwd && o.abc);
        assert_eq!((o.randra, o.exitstorm), (Some(7), Some(61)));
        assert!(o.verify && o.emurun && o.emuverify && o.tracemove);
        assert!(TraceOpts::parse("-nosuch").is_err());
        assert!(TraceOpts::parse("+exitstorm=0").is_err());
        assert!(TraceOpts::parse("+randra=x").is_err());
    }
}

/// R1: the active mutants of the inline `TAILCALL` of tier 1 as the bits `calls::TM_*` (the injection sites are in `calls.rs`; the
/// names are looked up here so that the mutant table finds them under `src/tr`).
pub(crate) fn tail_mutants() -> u8 {
    u8::from(mutants::active("tailfast_args_skip"))
        | u8::from(mutants::active("tailfast_copy_short")) << 1
        | u8::from(mutants::active("tailfast_status_skip")) << 2
        | u8::from(mutants::active("tailfast_close_skip")) << 3
        | u8::from(mutants::active("tailfast_dyn_count_short")) << 4
        | u8::from(mutants::active("tailfast_dyn_top_high")) << 5
}

/// BUNDLE-B item 2: the active `tset` mutants as the bit set of `templates_table::NS_*`.
pub(crate) fn nilset_mutants() -> u8 {
    use crate::templates_table::{
        NS_ARR_MT_SKIP, NS_BARRIER_SKIP, NS_FLAGS_SKIP, NS_GET_NIL_HIT, NS_GET_TAG_SKIP,
        NS_INT_KEY_SKIP, NS_MT_SKIP, NS_STR_TAG_SKIP,
    };
    u8::from(mutants::active("nilset_flags_skip")) * NS_FLAGS_SKIP
        | u8::from(mutants::active("nilset_mt_skip")) * NS_MT_SKIP
        | u8::from(mutants::active("nilset_barrier_skip")) * NS_BARRIER_SKIP
        | u8::from(mutants::active("nilset_arr_mt_skip")) * NS_ARR_MT_SKIP
        | u8::from(mutants::active("tset_str_tag_skip")) * NS_STR_TAG_SKIP
        | u8::from(mutants::active("tset_int_key_unchecked")) * NS_INT_KEY_SKIP
        | u8::from(mutants::active("tget_nil_hit")) * NS_GET_NIL_HIT
        | u8::from(mutants::active("tget_tag_skip")) * NS_GET_TAG_SKIP
}

/// H2b: the active mutants of the inline insertion of a new key (tier-1 `SETFIELD`) as the bit set of `templates_table::NK_*`.
pub(crate) fn newkey_mutants() -> u8 {
    use crate::templates_table::{
        NK_BLACK_SKIP, NK_DUMMY_SKIP, NK_FLAGS_SKIP, NK_LAYOUT_SKIP, NK_MAINPOS, NK_MT_SKIP,
        NK_NIL_VALUE, NK_NONEMPTY,
    };
    u8::from(mutants::active("newkey_black_skip")) * NK_BLACK_SKIP
        | u8::from(mutants::active("newkey_nil_value")) * NK_NIL_VALUE
        | u8::from(mutants::active("newkey_nonempty_skip")) * NK_NONEMPTY
        | u8::from(mutants::active("newkey_mt_skip")) * NK_MT_SKIP
        | u8::from(mutants::active("newkey_flags_skip")) * NK_FLAGS_SKIP
        | u8::from(mutants::active("newkey_layout_skip")) * NK_LAYOUT_SKIP
        | u8::from(mutants::active("newkey_mainpos_off")) * NK_MAINPOS
        | u8::from(mutants::active("newkey_dummy_skip")) * NK_DUMMY_SKIP
}

/// Section 44.1 (T6): the active mutants of the fused constructor of tier 1 as the bit set of `templates_ctor::CT_*`.
pub(crate) fn ctor_mutants() -> u8 {
    use crate::templates_ctor::{
        CT_ANY_REG, CT_COLLIDE, CT_FLAGS_SKIP, CT_LAYOUT_SKIP, CT_MAINPOS, CT_NIL_VALUE,
    };
    u8::from(mutants::active("ctor_nil_value")) * CT_NIL_VALUE
        | u8::from(mutants::active("ctor_flags_skip")) * CT_FLAGS_SKIP
        | u8::from(mutants::active("ctor_layout_skip")) * CT_LAYOUT_SKIP
        | u8::from(mutants::active("ctor_mainpos_off")) * CT_MAINPOS
        | u8::from(mutants::active("ctor_collide")) * CT_COLLIDE
        | u8::from(mutants::active("ctor_any_reg")) * CT_ANY_REG
}

/// Section 44.1 (T6): the active mutants `(t6_mm_big_skip, t6_mm_conv_skip)` of the mixed integer / float `math.min` / `math.max` of tier 1.
pub(crate) fn t6_minmax_mut() -> (bool, bool) {
    (
        mutants::active("t6_mm_big_skip"),
        mutants::active("t6_mm_conv_skip"),
    )
}

/// BUNDLE-K item B: the active mutants `(strself_tag_skip, strself_mt_skip, strself_nil_hit)` of the inline string `SELF` of tier 1.
pub(crate) fn strself_mut() -> (bool, bool, bool) {
    (
        mutants::active("strself_tag_skip"),
        mutants::active("strself_mt_skip"),
        mutants::active("strself_nil_hit"),
    )
}

/// BUNDLE-T1I: the active mutants of the inline built-ins of tier 1 (bits of `lower::t1inline::M_*`).
pub(crate) fn t1inline_mut() -> u16 {
    use crate::lower::t1inline as t;
    let mut m = 0;
    if mutants::active("t1i_type_ident_skip") {
        m |= t::M_TYPE_IDENT;
    }
    if mutants::active("t1i_lcf_ident_skip") {
        m |= t::M_LCF_IDENT;
    }
    if mutants::active("t1i_floor_inexact") {
        m |= t::M_FLOOR_EXACT;
    }
    if mutants::active("t1i_minmax_le") {
        m |= t::M_MM_LE;
    }
    if mutants::active("t1i_byte_lo_skip") {
        m |= t::M_BYTE_LO;
    }
    if mutants::active("t1i_abs_float_sign") {
        m |= t::M_ABS_FLT;
    }
    if mutants::active("t1i_select_count") {
        m |= t::M_SELECT_N;
    }
    if mutants::active("t1i_rawlen_next_skip") {
        m |= t::M_RAWLEN_NEXT;
    }
    if mutants::active("t1i_sqrt_int_bits") {
        m |= t::M_SQRT_INT;
    }
    if mutants::active("t1i_type_index") {
        m |= t::M_TYPE_IDX;
    }
    if mutants::active("t1i_setmt_gc_skip") {
        m |= t::M_SETMT_GC;
    }
    if mutants::active("t1i_setmt_black_skip") {
        m |= t::M_SETMT_BLACK;
    }
    if mutants::active("t1i_setmt_old_skip") {
        m |= t::M_SETMT_OLD;
    }
    if mutants::active("t1i_setmt_arg_skip") {
        m |= t::M_SETMT_ARG;
    }
    if mutants::active("t1i_tail_count_extra") {
        m |= t::M_TAIL_COUNT;
    }
    if mutants::active("t1i_tail_mm_skip") {
        m |= t::M_TAIL_MM;
    }
    m
}

/// T3: the active mutants `(t3idx_nil_hit, t3idx_use_mt)' of the inline `__index` level of the tier-1 table templates.
pub(crate) fn t3idx_mut() -> (bool, bool) {
    (
        mutants::active("t3idx_nil_hit"),
        mutants::active("t3idx_use_mt"),
    )
}

/// The active inline-`#t` mutants `(prev_skip, next_skip, dummy_skip, metatable_skip, hint_skip, zero_bound_skip)` (queried by `templates_alloc`).
pub(crate) fn tlen_mut() -> (bool, bool, bool, bool, bool, bool) {
    (
        mutants::active("tlen_inline_prev_skip"),
        mutants::active("tlen_inline_next_skip"),
        mutants::active("tlen_inline_dummy_skip"),
        mutants::active("tlen_inline_mt_skip"),
        mutants::active("tlen_inline_hint_skip"),
        mutants::active("tlen_inline_zero_bound_skip"),
    )
}

/// BUNDLE-D: the active `armm` code mutants as bits (queried by `templates_alloc`): 1 `armm_count_skip`, 2 `armm_land_skip`, 4 `armm_pay_skip`.
pub(crate) fn armm_mut() -> u8 {
    u8::from(mutants::active("armm_count_skip"))
        | u8::from(mutants::active("armm_land_skip")) << 1
        | u8::from(mutants::active("armm_pay_skip")) << 2
        | u8::from(mutants::active("armm_never")) << 3
}

/// BUNDLE-B: mutant `mmcmp_savedpc_skip` (queried by `templates_alloc`): the comparison does not save `savedpc` before `jit_cmp`.
pub(crate) fn mmcmp_savedpc_skip() -> bool {
    mutants::active("mmcmp_savedpc_skip")
}

/// R2: the active `t1g` mutants as bits of the `CallEnv::t1g` word: 0x100 `t1g_close_tbc_skip` (the `CLOSE` skip ignores registered to-be-closed
/// variables), 0x200 `t1g_close_level_skip` (it skips although an open upvalue lies at or above the level), 0x400 `t1g_next_fn_skip` (`TFORCALL` takes the
/// lean `next` path for any light C function iterator).
pub(crate) fn t1g_mut() -> u32 {
    u32::from(mutants::active("t1g_close_tbc_skip")) << 8
        | u32::from(mutants::active("t1g_close_level_skip")) << 9
        | u32::from(mutants::active("t1g_next_fn_skip")) << 10
}

/// BUNDLE-Q: the active `t1q` mutants as bits of the `CallEnv::t1q` word: 0x100 `t1q_eq_same_false`, 0x200 `t1q_eq_nomm_true`, 0x400 `t1q_eq_second_mm_skip`,
/// 0x800 `t1q_mod_sign_skip`, 0x1000 `t1q_mod_negzero`, 0x2000 `t1q_mod_inf_fix`, BUNDLE-S: bits 14..20 `s1_self_skip`, `s1_get_dst_off`, `s1_savedpc_skip`, `s1_count_skip`, `s1_pay_skip`, `s1_land_skip`, `s1_obj_orig`.
pub(crate) fn t1q_mut() -> u32 {
    u32::from(mutants::active("t1q_eq_same_false")) << 8
        | u32::from(mutants::active("t1q_eq_nomm_true")) << 9
        | u32::from(mutants::active("t1q_eq_second_mm_skip")) << 10
        | u32::from(mutants::active("t1q_mod_sign_skip")) << 11
        | u32::from(mutants::active("t1q_mod_negzero")) << 12
        | u32::from(mutants::active("t1q_mod_inf_fix")) << 13
        | u32::from(mutants::active("s1_self_skip")) << 14
        | u32::from(mutants::active("s1_get_dst_off")) << 15
        | u32::from(mutants::active("s1_savedpc_skip")) << 16
        | u32::from(mutants::active("s1_count_skip")) << 17
        | u32::from(mutants::active("s1_pay_skip")) << 18
        | u32::from(mutants::active("s1_land_skip")) << 19
        | u32::from(mutants::active("s1_obj_orig")) << 20
        | u32::from(mutants::active("s1_close_skip")) << 21
        | u32::from(mutants::active("bv_tail_nil")) << 22
        | u32::from(mutants::active("bv_ret_first_nil")) << 23
}

/// C2: the active tier-1 comparison mutants `(c2cmp_swap, c2cmp_exit_skip)` (queried by `templates_alloc`).
/// Section 98.4: mutant `t1_err_refund_skip` (tier 1's slow-path error exit keeps the pre-paid rest of the block).
pub(crate) fn t1_err_refund_mut() -> bool {
    mutants::active("t1_err_refund_skip")
}

pub(crate) fn c2cmp_mut() -> (bool, bool) {
    (
        mutants::active("c2cmp_swap"),
        mutants::active("c2cmp_exit_skip"),
    )
}

/// Section 83.1 (`lzinner`): `pc` is a continuation head (the instruction before it is a `CALL`, so native returns land there).
fn head_pc_is_cont(p: &rn_core::func::Proto, pc: u32) -> bool {
    pc > 0
        && p.code().get(pc as usize - 1).is_some_and(|&w| {
            rn_core::instruction::Instruction(w).opcode_raw()
                == rn_core::ver::active::OpCode::Call as u8
        })
}
