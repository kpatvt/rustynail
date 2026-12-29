//! Section 140I (docs/JIT_TRACE.md): the v3 core (`crate::tr3`) as the primary compiler of root loop traces (`RUSTYNAIL_JIT_V3=1`).
//!
//! The driver arms the old recorder for the VM's hook as always ([`super::driver_start`]), then the v3 recorder; while the v3 recording
//! runs, the old recorder's steps are not run. When the v3 recorder closes the loop, its IR is assembled by the v3 back end for the trace
//! ABI (`tr3::asm::Asm::assemble_trace`) and installed as an ordinary trace of the cache: exit counters and cells, the code placed and
//! registered, an [`ExitMeta`] whose exit descriptions are made from the v3 snapshots and the assembler's locations ([`exit_snaps`]), so
//! the shared exit routine, `jit_tr_exit`, the hot-exit policy, side traces (recorded by the old recorder from a v3 parent's exits), the
//! flush and blacklisting all work unchanged. When the v3 recorder stops at a bytecode outside its subset, the recording ends without a
//! penalty (`cache::abort_v2`) and the head is remembered (`tr3::rec::refuse`): the old recorder records it at its next trigger.

use super::exit::{ExitDesc, ExitMeta, ExitSnap, FrameRestore, SlotRestore, ValSrc};
use super::*;
use crate::tr3::asm::{tag_of, Asm, StubInfo, TraceEnv, V_OF_X86};
use crate::tr3::ir::*;
use crate::tr3::rec::Rec3;
use crate::tr3::snap::{snap_ref, snap_slot, SNAP_FRAME};

/// Arms a primary v3 recording of the root head `id` at `pc` of `ci` without the old recorder: the v3 recorder, the VM's hook
/// (`jit_hooks::rec_arm`) and the driver state. False: nothing armed (the head fell back before, the v3 recorder refused it, or the hook
/// is taken): the caller arms the old recorder as usual.
pub(super) fn arm(st: &mut State, ci: Ci, id: TrId, pc: u32, kind: (u8, u32, u32)) -> bool {
    let Some(cl) = st.ci_lclosure(ci) else {
        return false;
    };
    let root = &*cl.proto() as *const rn_core::func::Proto as usize;
    let side = kind.0 == crate::tr3::rec::KIND_SIDE;
    let key = if side { pc | 1 << 31 } else { pc };
    if crate::tr3::rec::refused(root, key) || st.hook_mask() != 0 {
        return false;
    }
    if !crate::tr3::rec::start_primary(st, ci, pc, kind.0, kind.1, kind.2) {
        return false;
    }
    // (142C: a side trace starting inside the virtual frames of its exit: its first step is in the innermost frame, `trap` on the chain)
    let inner = st.ci();
    let armed = if side && inner.as_ptr() != ci.as_ptr() {
        jit_hooks::rec_arm_chain(st, ci, inner)
    } else {
        jit_hooks::rec_arm(st, ci)
    };
    let Some(token) = armed else {
        crate::tr3::rec::end_primary();
        return false;
    };
    // SAFETY: the per-state data is live (see `rt::data_ptr`); read-only.
    let cfg = unsafe { &(*crate::rt::data_ptr(st)).tr.cfg };
    let (opts, hot_exit, verbose) = (cfg.opts.clone(), cfg.hot_exit, cfg.verbose);
    let defer = cfg.limits.gcdefer != 0 && cfg.opts.sink;
    st.heap().unwatch_all();
    st.heap().set_jit_defer(defer);
    ACTIVE.with(|a| {
        *a.borrow_mut() = Some(Active {
            token,
            id,
            root,
            opts,
            hot_exit,
            verbose,
            dump: false,
            side,
            prelude: false,
            max_extent: 0,
            max_ci: 0,
            side_rooms: false,
            guarddiet: false,
            eager_side: false,
            side_region: false,
            v3_lazy: side && SIDE_LAZY.with(std::cell::Cell::get),
        });
    });
    true
}

/// 142C: side traces of exits of the old recorder's traces are recorded by v3 (debugging aid `RUSTYNAIL_JIT_V3_OLDP=0`: only of v3 parents).
pub(super) fn old_parents() -> bool {
    static K: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *K.get_or_init(|| std::env::var("RUSTYNAIL_JIT_V3_OLDP").as_deref() != Ok("0"))
}

/// 142C (debugging aid `RUSTYNAIL_JIT_V3_SIDEX`): side starts left to the old recorder: bit 0 with frames, 1 with carried registers, 2 with
/// replayed sunk tables.
pub(super) fn sidex() -> u32 {
    static K: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *K.get_or_init(|| {
        std::env::var("RUSTYNAIL_JIT_V3_SIDEX")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

/// Debugging aid (`RUSTYNAIL_JIT_V3_SIDEX` bits 8..): the frameful side starts v3 may take (bisection).
pub(super) fn frmax_take() -> bool {
    thread_local! { static N: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }
    let max = sidex() >> 8;
    max == 0
        || N.with(|n| {
            let k = n.get() + 1;
            n.set(k);
            k <= max
        })
}

/// 142C: the next side recording armed by [`arm`] runs below a lazy-aware parent (true) or not; returns true (a condition of the arming).
pub(super) fn set_side_lazy(on: bool, old_parent: bool) -> bool {
    SIDE_LAZY.with(|c| c.set(on));
    OLD_PARENT.with(|c| c.set(old_parent));
    true
}

/// The VM ended a primary v3 recording (an error, a hook, a frame switch, the state's close): the recording is aborted in the cache as
/// the old recorder's would be.
pub(super) fn abort(st: &mut State, why: Abort, token: u64) {
    crate::tr3::rec::end_primary();
    st.heap().unwatch_all();
    let Some(act) = ACTIVE.with(|a| {
        let mut a = a.borrow_mut();
        match &*a {
            Some(x) if x.token == token => a.take(),
            _ => None,
        }
    }) else {
        return;
    };
    let why = match why {
        Abort::Error => AbortReason::Error,
        Abort::Frame => AbortReason::Frame,
        Abort::Hook => AbortReason::Hook,
        Abort::Close => AbortReason::Close,
    };
    cache::abort_recording(st, act.id, abort_name(why), unchangeable(why));
}

thread_local! {
    /// 142C: the side recording being armed runs below a lazy-aware parent of the old recorder (see [`set_side_lazy`]).
    static SIDE_LAZY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 142C: the side recording armed last runs below a parent of the old recorder (statistics).
    static OLD_PARENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The primary recording that ended at the last step: its driver state and whether it closed (compiled by [`finish`], outside the
    /// recorder's step phase).
    static ENDED: std::cell::RefCell<Option<(Active, bool)>> = const { std::cell::RefCell::new(None) };
}

/// One VM step while a primary v3 recording runs.
pub(super) fn step(st: &mut State, ci: Ci, pc: *const u32, token: u64) -> RecStep {
    match crate::tr3::rec::step_primary(st, ci, pc) {
        0 => RecStep::Keep,
        k => {
            crate::tr3::rec::end_primary();
            st.heap().unwatch_all();
            let act = ACTIVE.with(|a| {
                let mut a = a.borrow_mut();
                match &*a {
                    Some(x) if x.token == token => a.take(),
                    _ => None,
                }
            });
            if let Some(act) = act {
                ENDED.with(|e| *e.borrow_mut() = Some((act, k == 1)));
            }
            RecStep::Leave
        }
    }
}

/// Compiles the primary recording that closed at the last step, or falls back for one that stopped.
pub(super) fn finish(st: &mut State) {
    let Some((act, closed)) = ENDED.with(|e| e.borrow_mut().take()) else {
        return;
    };
    if !closed {
        if crate::tr3::rec::last_short() {
            // 141C: too short to end: the old recorder would abort it `FnShort` as well (its probe budget, no second recording)
            crate::tr3::rec::prim_stat(|s| s.short += 1);
            let why = AbortReason::FnShort;
            cache::abort_recording(st, act.id, abort_name(why), unchangeable(why));
            return;
        }
        crate::tr3::rec::prim_stat(|s| s.fallback += 1);
        fall_back(st, &act);
        return;
    }
    let t0 = phase::now();
    let r = compile(st, &act);
    phase::add(phase::PIPELINE, t0);
    if let Err(e) = r {
        if act.verbose >= 2 {
            eprintln!("[trace] --- v3 compile: {}", e.detail);
        }
        crate::tr3::rec::prim_stat(|s| s.failed += 1);
        match e.kind {
            Fail::Abort(_) => fall_back(st, &act),
            // (`install` finished the recording itself, or the trace was flushed)
            Fail::Done => refuse_head(),
        }
    }
}

/// The recording ends without a penalty; the old recorder records the head from now on.
fn fall_back(st: &mut State, act: &Active) {
    refuse_head();
    cache::abort_v2(st, act.id);
}

fn refuse_head() {
    if let Some((p, pc)) = crate::tr3::rec::head_of() {
        crate::tr3::rec::refuse(p, pc);
    }
}

/// The site class of every snapshot's exits (as `exit::site_classes`: a type-check exit when every guard on it is one), except that the
/// type checks of stack slots are ordinary exits: the rolled loop re-checks them every iteration, and a slot whose type differs at the loop's
/// entry (`local a = 0` summed with floats) is an entry variant that a side trace covers, while an unstable element or field type re-records
/// (`ExitMeta::v3_rerec`).
fn sites(rec: &Rec3, asm: &Asm, n: usize) -> Vec<ExitDesc> {
    // (143F: one state byte per snapshot on the stack, the descriptions made in one pass: bit 0 a guard exits there, bit 1 one that is no
    // type check)
    let mut st = [0u8; crate::tr3::snap::MAX_SNAPS as usize];
    for r in REF_FIRST..rec.ir.nins {
        let i = rec.ir.at(r);
        if !t_isguard(i.t) {
            continue;
        }
        let k = usize::from(asm.guard_snap[(r - BIAS) as usize]);
        if k >= n {
            continue;
        }
        // (143F: measured, making the type checks of `false` / `true` elements ordinary exits (side traces) costs sieve +79 % instructions:
        // the re-recording converges on its `if flags[i]` loop, the side traces from the pre-roll are refused as short)
        st[k] |= 1 | u8::from(!matches!(i.o, ULOAD | HLOAD | ALOAD | ALOADF | FARR)) << 1;
    }
    st[..n]
        .iter()
        .enumerate()
        .map(|(k, &b)| ExitDesc {
            snap: k as u32,
            site: if b == 1 {
                cache::ExitSite::TypeGuard
            } else {
                cache::ExitSite::Other
            },
            pre: false,
        })
        .collect()
}

/// 141L (stage 3): the facts of each snapshot's exit that do not depend on the assembly (the inline stubs need them before it): the budget
/// refund, the tier-1 landing and its address.
fn snap_landings(rec: &Rec3, res: &Res) -> Result<Vec<(i32, ir::Land, u64)>, PipeErr> {
    let n = rec.sn.nsnap as usize;
    let total = rec.cost as i32;
    let mut out = Vec::with_capacity(n);
    for k in 0..n {
        let m = rec.meta[k];
        let pc = rec.sn.pc(k as u32);
        let inner = usize::from(m.fr[usize::from(m.depth)]);
        let (land, amt) = snap::land_info(&rec.lows[inner], pc);
        let refund = if m.uncharged {
            -(amt as i32)
        } else {
            total - m.fetched as i32 - amt as i32
        };
        let land_addr = res
            .land_addr(ir::ProtoKey(rec.protos[inner]), pc, land)
            .ok_or_else(|| abort_err("v3-exit", format!("no landing label for pc {pc}")))?;
        out.push((refund, land, land_addr));
    }
    Ok(out)
}

/// 143F: the kept exit data of the compile (LuaJIT keeps the snapshots and the register assignment and restores from them at the exit,
/// `snap_restoreval`): per snapshot the facts resolved now (pc, refund, landing, frames), and one copy of the snapshot entries, the
/// locations, the types and the constants' bits; [`v3_build`] makes a snapshot's description at its first question.
fn exit_data(
    rec: &Rec3,
    asm: &Asm,
    res: &Res,
    lands: &[(i32, ir::Land, u64)],
) -> Result<exit::Snaps, PipeErr> {
    let n = rec.sn.nsnap as usize;
    let mut snaps = Vec::with_capacity(n);
    let mut frames = Vec::new();
    for (k, &(refund, land, land_addr)) in lands.iter().enumerate().take(n) {
        let s = rec.sn.snaps[k];
        let m = rec.meta[k];
        let f0 = frames.len() as u32;
        for (d, &w) in rec.sn.frames(k as u32).iter().enumerate() {
            let p = rec.protos[usize::from(m.fr[d + 1])];
            let pi = res
                .proto(ir::ProtoKey(p))
                .ok_or_else(|| abort_err("v3-exit", "frame proto"))?;
            frames.push(FrameRestore {
                // (MUTANT `v3_frame_slot_off`: the frame's function slot one higher)
                func_slot: ((w >> 16) - 2 + u32::from(mutants::active("v3_frame_slot_off"))) as u16,
                nresults: i16::from(m.nres[d + 1]),
                call_pc: w & 0xFFFF,
                code: pi.code,
                k: pi.k,
                maxstack: pi.maxstack,
                tail: m.tail & (1 << (d + 1)) != 0,
                nextra: -1,
                mm: false,
            });
        }
        snaps.push(exit::V3SnapX {
            ent: s.mapofs,
            nent: s.nent,
            pc: rec.sn.pc(k as u32),
            refund,
            land,
            land_addr,
            fr: (f0, s.nframes),
            // (143I: 142C's facts of the exit, kept for the lazy description)
            // (MUTANT `v3_top_exit_none`: the exit of a `B == 0` consumer does not set `top`)
            top: (m.top != 0 && !mutants::active("v3_top_exit_none")).then(|| m.top - 1),
            // (142C: behind a `RETF` the root frame runs the caller's prototype)
            root_code: if m.fr[0] != 0 {
                res.proto(ir::ProtoKey(rec.protos[usize::from(m.fr[0])]))
                    .map_or(0, |pi| pi.code as usize)
            } else {
                0
            },
        });
    }
    let ni = (rec.ir.nins - BIAS) as usize;
    let (reg, spill) = asm.locs(ni);
    let kbase = rec.ir.nk;
    let ty = rec.ir.ins[kbase as usize..rec.ir.nins as usize]
        .iter()
        .map(|i| i.t)
        .collect();
    let kbits = (kbase..BIAS).map(|r| asm.kbits(&rec.ir, r)).collect();
    let x = exit::V3Exits {
        snaps,
        ents: rec.sn.map[..rec.sn.nmap as usize].to_vec(),
        reg: reg.to_vec(),
        spill: spill.to_vec(),
        kbase,
        ty,
        kbits,
        build: v3_build,
    };
    Ok(exit::Snaps::from_v3(x, frames))
}

/// 143F: the description of snapshot `k` from the kept data (what `exit_snaps` made for every snapshot at compile time before): per entry
/// the slot, the tag and where the exit finds the payload (spill slot first, then the register; constants as immediates); a frame's function
/// slot the callee closure. An entry with no location makes the snapshot unusable (the handler then ends the trace's run differently).
fn v3_build(x: &exit::V3Exits, k: usize, link: u64, frames: &[FrameRestore]) -> ExitSnap {
    let s = x.snaps[k];
    let src = |r: u32| -> Option<ValSrc> {
        if is_k(r) {
            // (MUTANT `v3_lzexit_kbits_off`: a constant's bits are read one constant off)
            let o = usize::from(mutants::active("v3_lzexit_kbits_off") && r > x.kbase);
            return Some(ValSrc::Imm(x.kbits[(r - x.kbase) as usize - o]));
        }
        let i = (r - BIAS) as usize;
        let (g, sp) = (x.reg[i], x.spill[i]);
        if sp != 0 {
            Some(ValSrc::Spill(u16::from(sp) - 1))
        } else if g == crate::tr3::asm::RID_NONE {
            None
        } else if g >= 16 {
            Some(ValSrc::Xmm(g - 16))
        } else {
            match V_OF_X86[usize::from(g)] {
                0xFF => None,
                v => Some(ValSrc::Reg(v)),
            }
        }
    };
    let mut usable = true;
    let ents = &x.ents[s.ent as usize..s.ent as usize + usize::from(s.nent)];
    let mut slots = Vec::with_capacity(ents.len());
    for &e in ents {
        let sl = snap_slot(e);
        let r = snap_ref(e);
        // (the recorder never names slot 0, the root function: its frame is the trace's)
        usable &= sl != 0;
        let sl = sl.max(1);
        if e & SNAP_FRAME != 0 {
            let v = src(r);
            usable &= v.is_some();
            slots.push(SlotRestore {
                slot: (sl - 1) as u16,
                tag: rn_core::value::ctb(rn_core::value::LUA_VLCL),
                src: v.unwrap_or(ValSrc::Imm(0)),
                func: true,
                dense: false,
                k: ValSrc::Imm(0),
            });
            continue;
        }
        let t = x.ty[(r - x.kbase) as usize] & T_MASK;
        let v = if t <= T_TRUE {
            Some(ValSrc::Imm(0))
        } else {
            src(r)
        };
        usable &= v.is_some();
        slots.push(SlotRestore {
            slot: (sl - 1) as u16,
            tag: tag_of(t),
            src: v.unwrap_or(ValSrc::Imm(0)),
            func: false,
            dense: false,
            k: ValSrc::Imm(0),
        });
    }
    let (max_slot, simple_slots) = exit::slot_restore_summary(&slots);
    let (fast_regs, fast_imms) = exit::build_fast_slots(&slots, simple_slots);
    ExitSnap {
        pc: s.pc,
        slots,
        frames: frames.to_vec(),
        refund: s.refund,
        land: s.land,
        land_addr: s.land_addr,
        usable,
        sunk: Vec::new(),
        link_cell: link,
        top: s.top,
        root_code: s.root_code as *const u32,
        seg_shift: 0,
        seg_pops: 0,
        ents: std::sync::Arc::from(Vec::new()),
        max_slot,
        simple_slots,
        fast_regs,
        fast_imms,
    }
}

/// 143F: `RUSTYNAIL_JIT_V3_DUMP` (read once: a lookup per compile cost ~2k instructions per trace).
fn dump_ir() -> bool {
    static K: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *K.get_or_init(|| std::env::var_os("RUSTYNAIL_JIT_V3_DUMP").is_some())
}

/// 143F: `RUSTYNAIL_JIT_DUMP` (read once).
fn dump_dir() -> Option<&'static str> {
    static K: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    K.get_or_init(|| std::env::var("RUSTYNAIL_JIT_DUMP").ok())
        .as_deref()
}

/// FNV-1a of the IR and the snapshot maps (the identity of a compile for the identical re-record rule of the cache; never 0).
fn shape_hash(rec: &Rec3) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |x: u64| h = (h ^ x).wrapping_mul(0x0000_0100_0000_01b3);
    for r in REF_FIRST..rec.ir.nins {
        let i = rec.ir.at(r);
        mix(u64::from(i.op12()) | u64::from(i.o) << 32 | u64::from(i.t) << 40);
    }
    // (143F: the snapshot map's words in one pass: entries, pcs and frame words)
    for &e in &rec.sn.map[..rec.sn.nmap as usize] {
        mix(u64::from(e));
    }
    h | 1
}

/// Assembles the closed v3 recording and installs it as a trace of `act.id`.
fn compile(st: &mut State, act: &Active) -> Result<(), PipeErr> {
    let root = act.root;
    // SAFETY: the root prototype is live (its closure is running).
    let rootp = unsafe { &*(root as *const rn_core::func::Proto) };
    let rpr = cache::proto_ref(rootp).ok_or_else(|| abort_err("no-descriptor", "root"))?;
    let t_env = phase::now();
    let shared = global_exit(st, false).ok_or_else(|| abort_err("gexit", "no shared exit"))?;
    let d = jit_hooks::trace_poll_flag_addr() as i64 - crate::rt::cnt_ptr(st) as i64;
    // the tier-1 label cells of the recording's prototypes (TR4: the code version installed now)
    let (protos, extent0, depth0, head0, stitch, nretf, ntailf) =
        crate::tr3::rec::with_rec_asm(|rec, _| {
            let count = |o: u8| (REF_FIRST..rec.ir.nins).any(|r| rec.ir.at(r).o == o);
            (
                rec.protos.clone(),
                rec.extent,
                rec.maxdepth,
                rec.head,
                rec.stitched.then_some(rec.stitch_at),
                count(RETF),
                count(TAILF),
            )
        })
        .ok_or_else(|| abort_err("v3", "no recorder"))?;
    let mut res = Res::new();
    for &k in &protos {
        // SAFETY: the recording's prototypes are live: the root's closure runs, the callees were called by the recording.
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
            exit::ProtoInfoR {
                code: p.code_ptr(),
                k: p.k_ptr().cast(),
                maxstack: u16::from(p.maxstacksize),
            },
            cells,
            n,
        ));
        // TR32: an inlined callee is a dependency of the trace (flushed before the prototype is freed)
        if k != root && !cache::register_dep(st, act.id, pr) {
            return Err(abort_err("dep", "register_dep"));
        }
    }
    // TR6a / TR6b for a trace with inlined frames: a failing check continues at the head's pre-count label (141C: a side trace's failure is
    // the exit of its snapshot 0)
    let room = if depth0 > 0 {
        Some(crate::tr3::asm::Room {
            extent: extent0 as i32 - 1,
            depth: depth0,
            pcl: if act.side {
                0
            } else {
                res.land_addr(ir::ProtoKey(root), head0, ir::Land::Pre)
                    .ok_or_else(|| abort_err("no-label", format!("pc {head0}")))?
            },
            repair: cache::jit_tr_ci_spare_root as *const () as usize as u64,
        })
    } else {
        None
    };
    // (141L stage 3) the exits' landings, counters and cells before the assembly: the inline stubs embed them (sized by the looped
    // recording: a rolled fallback has the same leading snapshots)
    let lands = crate::tr3::rec::with_rec_asm(|rec, _| snap_landings(rec, &res))
        .ok_or_else(|| abort_err("v3", "no recorder"))??;
    let nsn = lands.len();
    let counters = cache::alloc_exit_counters(st, act.id, nsn)
        .ok_or_else(|| abort_err("counters", "alloc_exit_counters"))?;
    let cells = cache::alloc_exit_cells(st, act.id, lands.iter().map(|l| l.2 as usize).collect())
        .ok_or_else(|| abort_err("cells", "alloc_exit_cells"))?;
    // 143I: an inline stub does only the slot stores, the refund and the jump through the cell; the exits that need the handler keep the
    // generic stub: every exit of a trace below a lazy-aware parent (the handler completes the region, `ExitMeta::lazy`), a snapshot that
    // sets `thread.top` (a `B == 0` consumer, 141C) and one whose root frame runs another prototype (behind a `RETF` / `TAILF`, 142C)
    let istubs = crate::tr3::asm::inline_stubs_on() && !act.v3_lazy;
    let plain: Vec<bool> = crate::tr3::rec::with_rec_asm(|rec, _| {
        (0..nsn)
            .map(|k| rec.meta[k].top == 0 && rec.meta[k].fr[0] == 0)
            .collect()
    })
    .ok_or_else(|| abort_err("v3", "no recorder"))?;
    let stubs: Vec<StubInfo> = lands
        .iter()
        .zip(&plain)
        .map(|(l, &p)| StubInfo {
            refund: l.0,
            inline: istubs && p,
        })
        .collect();
    let env = TraceEnv {
        trace_id: act.id.slot,
        shared_exit: shared,
        poll_disp: i32::try_from(d).ok(),
        poll_addr: jit_hooks::trace_poll_flag_addr() as u64,
        storm: act.opts.exitstorm.unwrap_or(0),
        poll_flag: exit::EXIT_POLL,
        room,
        counters: counters as u64,
        cells: cells as u64,
        hot1: act.hot_exit.clamp(1, i32::MAX as u32) as i32 - 1,
    };
    phase::add(phase::RES_ENV, t_env);
    let t_asm = phase::now();
    let first = crate::tr3::rec::with_rec_asm(|rec, asm| {
        if dump_ir() {
            // debugging aid: the v3 IR and the snapshots (slot = trace slot, slot 0 the root function)
            let mut s = format!("[trace] v3 IR of {:?} (head pc {head0}):\n", act.id);
            let mut k = 0;
            for r in REF_FIRST..rec.ir.nins {
                while k < rec.sn.nsnap && u32::from(rec.sn.snaps[k as usize].r) <= r {
                    s += &format!(
                        "  ---- snap {k} pc {} {:?} frames {:x?}\n",
                        rec.sn.pc(k),
                        rec.sn
                            .entries(k)
                            .iter()
                            .map(|&e| (snap_slot(e), snap_ref(e) as i64 - i64::from(BIAS)))
                            .collect::<Vec<_>>(),
                        rec.sn.frames(k)
                    );
                    k += 1;
                }
                s += &format!("  {}\n", rec.ir.fmt_ins(r));
            }
            eprint!("{s}");
        }
        asm.straight = !rec.looped;
        asm.link = rec.link_cell;
        asm.assemble_trace(&rec.ir, &rec.sn, env, &stubs)
    })
    .ok_or_else(|| abort_err("v3", "no recorder"))?;
    // 141L: a loop the back end cannot assemble (PHI registers, a cross-iteration register shuffle) is assembled rolled
    let first = if first.is_err() && crate::tr3::rec::undo_loop() {
        crate::tr3::rec::with_rec_asm(|rec, asm| asm.assemble_trace(&rec.ir, &rec.sn, env, &stubs))
            .ok_or_else(|| abort_err("v3", "no recorder"))?
    } else {
        first
    };
    let built = crate::tr3::rec::with_rec_asm(|rec, asm| {
        let r = first;
        let t1 = phase::now();
        phase::add(phase::V3ASM, t_asm);
        let size = r.map_err(|e| abort_err("v3-asm", format!("{e:?}")))?;
        let code = asm.code().to_vec();
        let n = rec.sn.nsnap as usize;
        let snaps = exit_data(rec, asm, &res, &lands)?;
        let site = sites(rec, asm, n);
        phase::add(phase::EXITS, t1);
        let _ = size;
        Ok::<_, PipeErr>((
            code,
            asm.entry_off,
            snaps,
            site,
            shape_hash(rec),
            rec.ir.len() as u32,
            rec.extent,
            rec.maxdepth,
            rec.head,
        ))
    })
    .ok_or_else(|| abort_err("v3", "no recorder"))??;
    let (code, entry_off, snaps, site, hash, weight, extent, maxdepth, pc) = built;
    let t_inst = phase::now();
    let n = snaps.len();
    phase::size(phase::SZ_INS, weight as usize);
    phase::size(phase::SZ_SNAPS, n);
    phase::size(phase::SZ_BYTES, code.len());
    // the per-prototype decisions the first root trace of a prototype makes (as the old pipeline)
    if !act.side {
        let on = cache::lazy_loop_rule(pc, false, false);
        cache::lazy_loop_decide(st, rpr, pc, on);
        cache::lazy_static_decide(st, rpr, on, false);
        cache::midfold_first(st, rpr, false);
    }
    let nbytes = code.len();
    if let Some(dir) = dump_dir() {
        // debugging aid (as the old pipeline's): the machine code of each trace (absolute addresses as placed in the arena)
        let _ = std::fs::write(format!("{dir}/v3trace-{}.bin", act.id.slot), &code);
    }
    let newid = cache::install(
        st,
        act.id,
        cache::TraceInstall {
            code,
            entry_off,
            inner_off: 0,
            i2_off: 0,
            i2_sig: 0,
            e2_off: 0,
            e2n_off: 0,
            e2_sig: 0,
            e3_off: 0,
            e3_sig: 0,
            ce_off: 0,
            rec_ret: false,
            noretf_exits: Vec::new(),
            ret_late_snap: None,
            dl_off: 0,
            carry_link: false,
            hsel: None,
            text: None,
            hash,
            weight,
            unrolled: false,
            idfold: false,
            midfold: false,
        },
    )
    .map_err(|e| PipeErr {
        kind: Fail::Done,
        detail: format!("install: {e:?}"),
    })?;
    let descs = site;
    let meta = ExitMeta {
        poll_back: Vec::new(),
        shape_back: Vec::new(),
        root_code: rootp.code_ptr(),
        snaps,
        exits: descs,
        vb: ra::Loc::None,
        counters,
        cells,
        peeled: false,
        root_loop_memo: std::cell::Cell::new((0, false)),
        extent: (extent - 1) as u16,
        depth: maxdepth as u8,
        frame_cells: false,
        // 142C: below a lazy-aware parent the handler completes the region at every exit (`ExitMeta::lazy`)
        lazy: act.v3_lazy,
        seg_oracle: 0,
        defer: None,
        v3_rerec: true,
    };
    if cache::attach_exits(st, newid, meta).is_none() {
        cache::request_flush(st, newid, cache::FlushWhy::Off);
        return Err(PipeErr {
            kind: Fail::Done,
            detail: "attach_exits: stale".into(),
        });
    }
    phase::add(phase::V3INST, t_inst);
    // 141C: a trace that ends at a C call (stitching) feeds the continuation head behind the call (section 78.7)
    if let Some((p, spc)) = stitch {
        // SAFETY: the prototype is one of the recording's frames, alive while the trace is installed.
        if let Some(pr) = cache::proto_ref(unsafe { &*(p as *const rn_core::func::Proto) }) {
            cache::mark_stitch_fed(st, pr, spc);
        }
        cache::note_stitch(st);
    }
    let (oldp, lz) = (
        act.side && OLD_PARENT.with(std::cell::Cell::get),
        act.v3_lazy,
    );
    crate::tr3::rec::prim_stat(|s| {
        s.installed += 1;
        s.old_parent += u64::from(oldp);
        s.lazy_sides += u64::from(lz);
        s.retf += u64::from(nretf);
        s.tailf += u64::from(ntailf);
        s.ir += u64::from(weight);
        s.snaps += n as u64;
        s.bytes += nbytes as u64;
    });
    if act.verbose >= 2 {
        eprintln!("[trace] v3 installed {newid:?} ir {weight} snaps {n} bytes {nbytes}");
    }
    if !act.side {
        jit_hooks::rec_request_enter();
    }
    Ok(())
}
