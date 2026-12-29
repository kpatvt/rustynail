//! Section 87 (`asmfuse`, docs/JIT_TRACE.md section 87): the fused back end. One backward pass over the IR of an eligible trace allocates each
//! instruction (its result register is the one its later uses chose, its operands get registers at the use, an evicted value gets its spill store at its
//! definition and its reload right behind the evicting instruction, a guard's exit map is the register state at that guard) and selects its micro-ops at
//! once (the per-instruction emitters of [`Cx`], fed with the allocation record just made). The micro-ops of each instruction are appended in reverse to
//! a buffer that grows backwards; there is no `Allocation` materialised before the emission, no snapshot pin pass and no forward re-walk of the IR.
//! The entry sequence, the writeback / link tail and the exit stubs are the old code ([`finish`](FuseBody::finish)), placed around the body once the
//! exits are built from the maps the pass recorded.
//!
//! Eligible: side traces without loop, carry, segments, native frames, lazy region, prelude or body room checks, whose every instruction is in
//! [`converted`]; anything else (and any situation the pass does not handle: only pinned eviction victims, more than [`FUSE_EXT`] spill slots)
//! falls back to the old pipeline, which is unchanged.

use super::*;
use crate::tr::ra::{self, RaOpts, Reload};
use crate::tr::TraceOpts;

/// The spill slots a fused trace may use: its extension slots start here (the pass does not know its slot count before the instructions that
/// use the extension slots are emitted).
pub const FUSE_EXT: u16 = 24;
/// Section 91 (`fusecov` bit 0): the extension slots of a fused trace start here (high in the exit area, so that the pass does not run out of spill
/// slots on large traces: every spill slot is a disp32 access either way).
pub const FUSE_EXT_COV: u16 = asm_ext_base();

const fn asm_ext_base() -> u16 {
    super::ITER_SLOT - 16
}

const NOREG: u8 = 255;
const NONE: u32 = u32::MAX;
const NOSLOT: u16 = u16::MAX;
/// [`ra`]'s general register pool as a mask (`V7` never, `V10` never in a fused trace).
const GPR_POOL_MASK: u16 = 0x37F;

/// Section 91 (`fusecov` bit 0): side traces with body room checks (R2).
pub const COV_ROOM: u32 = 1;
/// Section 91 (`fusecov` bit 1): native-recursion traces (`rec_call` / `rec_ret`: the placeholder guard emits nothing, the guards and tails are
/// [`assemble_dl_in`]'s).
pub const COV_NATIVE: u32 = 2;
/// Section 91 (`fusecov` bit 2): rolled root traces (entry bookkeeping, first-iteration flag, second / inner entries: [`assemble_dl_in`]'s).
pub const COV_ROOT: u32 = 4;
/// Section 100.5 / 103.1 (`fusecov` bit 3): traces compiled while `sloadhome` is on are eligible. The pass gives a spilled `SLOAD` its stack slot
/// as its spill home under the allocator's rule ([`ra::sload_home_map`]): no store at the definition, reloads and exit maps read the stack slot
/// (the allocation's `homes`). Without the bit the shipped `sloadhome=3` refuses every trace (section 100.1).
pub const COV_HOMES: u32 = 8;
/// Section 114D (`fusecov` bit 4): side traces inside a lazy region (and link roots with head data) are eligible.
pub const COV_LAZY: u32 = 16;

fn idx(r: Ref) -> usize {
    usize::from(r - REF_BIAS)
}

/// Section 87: the instruction classes the fused pass converts (stage 1).
pub fn converted(ir: &TraceIr, i: usize) -> bool {
    let ins = &ir.ins[i];
    match ins.op {
        TOp::Kint | TOp::Knum | TOp::Kpri | TOp::Kptr => true,
        TOp::Sload => aux_bits(ins.aux) & SLOAD_CARRIED == 0,
        TOp::Add
        | TOp::Sub
        | TOp::Mul
        | TOp::Band
        | TOp::Bor
        | TOp::Bxor
        | TOp::Neg
        | TOp::Bnot => true,
        TOp::Idiv | TOp::Mod | TOp::Shl | TOp::Shr | TOp::F2iExact => true,
        TOp::Fadd | TOp::Fsub | TOp::Fmul | TOp::Fdiv | TOp::Fmin | TOp::Fmax => true,
        TOp::Fneg | TOp::Fabs | TOp::Fsqrt | TOp::Ffloor | TOp::ConvNumInt => true,
        TOp::Eq | TOp::Lt | TOp::Le | TOp::Gt | TOp::Ge | TOp::Ult | TOp::Uge => true,
        // (the guard behind an inline `NEWREF` reads the IR around it: not converted while `NEWREF` is not)
        TOp::Ne => true,
        TOp::Fcmp | TOp::Eqref | TOp::Fload => true,
        TOp::Budget | TOp::Poll | TOp::Sstore | TOp::Tvirt => true,
        // (section 108.1: the dynamic-number loads and stores are the allocator's)
        TOp::Hload if aux_bits(ins.aux) & (HLOAD_WIDEN | HLOAD_KIND) != 0 => false,
        TOp::Hstore if ins.flags & F_DYN != 0 => false,
        // stage 2: the table and upvalue memory ops (no helper calls)
        TOp::Hrefk | TOp::Hload | TOp::Hmiss | TOp::Hshape | TOp::Hstore | TOp::Hrefv => true,
        TOp::Uref | TOp::Uload | TOp::Ustore | TOp::Uvrel | TOp::Uvge => true,
        TOp::Aref | TOp::Aload | TOp::Astore | TOp::Xload => true,
        // (section 111A-L: the 5.5 `ATOUCH`, the float-array guard / clear: `V7` only, no call)
        TOp::Atouch => !rn_core::jit_layout::LUA54,
        // stage 3: helper calls (the call site's saved registers are the pass's live registers at the call)
        TOp::Tlen
        | TOp::Tbar
        | TOp::Tnew
        | TOp::Newref
        | TOp::Tset
        | TOp::Lib
        | TOp::Calln
        | TOp::Snew
        | TOp::Concat
        | TOp::Strto => true,
        _ => false,
    }
}

static STAT: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Section 113D (`be2`): (bodies encoded directly, bodies that fell back to the micro-op list).
static BE2: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Section 113D: [`BE2`].
pub fn be2_stats() -> [u64; 2] {
    BE2.each_ref()
        .map(|a| a.load(std::sync::atomic::Ordering::Relaxed))
}

/// Section 87: `(traces fused, traces refused by the eligibility scan, traces that fell back during the pass, instructions fused, spill slots of
/// the fused traces)`.
pub fn stats() -> [u64; 6] {
    STAT.each_ref()
        .map(|a| a.load(std::sync::atomic::Ordering::Relaxed))
}

fn bump(k: usize, n: u64) {
    STAT[k].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

/// What the body pass hands on: the assembler state with the body's micro-ops in program order ([`FuseBody::into_body`], for
/// [`assemble_dl_in`]), plus the allocation records ([`FuseBody::allocation`]).
pub struct FuseBody {
    body: FusedBody,
    fal: ra::InsBuf,
    snap_locs: ra::SnapLocs,
    fused: Vec<bool>,
    end_locs: Vec<Loc>,
    used: [u32; 2],
    calls: Vec<CallSite>,
    homes: Vec<(u16, u16)>,
    ext: u16,
    vouch: Vec<u8>,
}

/// Section 87 (`RUSTYNAIL_JIT_OPSTAT=1`) / 91: why a trace is not eligible (the first reason), `None` when it is.
fn refusal(
    ir: &TraceIr,
    env: &AsmEnv,
    opts: &TraceOpts,
    ropts: &RaOpts,
    cov: u32,
) -> Option<&'static str> {
    let root = env.side.is_none();
    let native = ir.rec_call.is_some() || ir.rec_ret.is_some();
    let checks: [(&str, bool); 12] = [
        (
            "root",
            root && (cov & COV_ROOT == 0 || ir.loop_at.is_some()),
        ),
        ("loop", ir.loop_at.is_some()),
        (
            "carry",
            !ir.carry.is_empty()
                || !ir.carry_in.is_empty()
                || !ir.carry_store.is_empty()
                || ir.carry_link,
        ),
        ("segs", !ir.segs.is_empty()),
        ("native", native && cov & COV_NATIVE == 0),
        ("prelude", env.prelude),
        ("room", env.side_room && cov & COV_ROOM == 0),
        // (a root's entry bookkeeping is `head`; a side trace with a head is a link root)
        (
            "lazy",
            (env.lazy || (env.head != 0 && !root)) && cov & COV_LAZY == 0,
        ),
        (
            "budget",
            env.budget_reg != Some(ra::BUDGET_GPR) || ropts.reserve_gpr != Some(ra::BUDGET_GPR),
        ),
        ("randra", opts.randra.is_some()),
        (
            "homes",
            ropts.carry_at != 0 || ((ropts.homes || ropts.homes_snap) && cov & COV_HOMES == 0),
        ),
        ("op", !(0..ir.ins.len()).all(|i| converted(ir, i))),
    ];
    checks.iter().find(|c| c.1).map(|c| c.0)
}

fn refusal_text(ir: &TraceIr, why: &str) -> String {
    if why == "op" {
        let i = (0..ir.ins.len()).find(|&i| !converted(ir, i)).unwrap_or(0);
        format!("op {}", ir.ins[i].op.name())
    } else {
        why.to_string()
    }
}

/// Section 87: the fused pass over an eligible trace (`None`: not eligible or not handled; the old pipeline runs).
#[allow(clippy::too_many_arguments)]
pub fn body(
    ir: &TraceIr,
    writeback: &[SnapEntry],
    end: &[Ref],
    end_hints: &[Loc],
    ropts: &RaOpts,
    env: &AsmEnv,
    opts: &TraceOpts,
    lim: u32,
    cov: u32,
    be2: u32,
    fastemit: u32,
) -> Option<FuseBody> {
    if lim == 0 {
        return None;
    }
    if let Some(why) = refusal(ir, env, opts, ropts, cov) {
        if super::super::opstat_on() {
            eprintln!("[fuse] refused: {}", refusal_text(ir, why));
        }
        bump(1, 1);
        return None;
    }
    // Section 113D (`be2`): the direct body encoder; a trace it does not take runs the pass again with the micro-op list
    if be2 != 0 && !opts.emurun && !opts.emuverify {
        match run(
            ir, writeback, end, end_hints, ropts, env, lim, cov, be2, fastemit,
        ) {
            Ok(b) => {
                bump(0, 1);
                bump(3, ir.ins.len() as u64);
                BE2[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Some(b);
            }
            Err(why) => {
                if super::super::opstat_on() {
                    eprintln!("[be2] fallback: {why}");
                }
                BE2[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    match run(ir, writeback, end, end_hints, ropts, env, lim, cov, 0, 0) {
        Ok(b) => {
            bump(0, 1);
            bump(3, ir.ins.len() as u64);
            Some(b)
        }
        Err(why) => {
            if super::super::opstat_on() {
                eprintln!("[fuse] fallback: {why}");
            }
            bump(2, 1);
            None
        }
    }
}

/// The allocator state of the pass (one backward scan, as [`ra`]'s, without loops, homes, calls or randomisation).
struct Fa<'a> {
    ir: &'a TraceIr,
    fused: &'a [bool],
    /// Section 114D (stage A): the per-value state in one packed record per instruction (definition, double, register, spill slot, pins,
    /// weak, hint).
    vs: Vec<super::facts::Vs>,
    gpr: [u32; 16],
    xmm: [u32; 16],
    held_g: u16,
    held_x: u16,
    /// Every register the pass handed out (the allocation's `used` masks).
    used_g: u16,
    used_x: u16,
    avail_g: u16,
    avail_x: u16,
    cur_g: u16,
    cur_x: u16,
    cur_i: usize,
    /// Registers evicted at the current instruction (reloaded behind it: a helper call there need not save them).
    ev_g: u16,
    ev_x: u16,
    /// `ra::RAPOL_CALLSPILL`: values live across an always-taken helper call are evicted there.
    callspill: bool,
    /// The call sites found so far (backwards).
    calls: Vec<CallSite>,
    next_slot: u16,
    snap_first: Vec<u32>,
    snap_last: Vec<u32>,
    /// Section 115D (stage 5): the pins of the open snapshots: per open snapshot `(snapshot, start, end)` of its pinned values in `open_v`
    /// (a value unpinned by an eviction is `NONE` there).
    open: Vec<(u32, u32, u32)>,
    open_v: Vec<u32>,
    /// Section 115D (stage 4): per snapshot, the exit map was written and every entry is one the exit builder accepts (`Allocation::vouch`).
    vouch: Vec<u8>,
    /// `fusecov` bit 0: a pinned value may be evicted (its open exit maps patched to its spill slot).
    patch_pins: bool,
    /// The first extension slot ([`FUSE_EXT`] or [`FUSE_EXT_COV`]).
    ext: u16,
    /// Section 103.1: per instruction, the stack slot an `SLOAD` may use as its spill home (empty: no homes).
    home_of: Vec<Option<u16>>,
    /// Section 103.1: the home slots handed out (spill slot, root-relative stack slot), as `Allocation::homes`.
    homes: Vec<(u16, u16)>,
}

type R<T> = Result<T, &'static str>;

impl Fa<'_> {
    fn holder(&self, x: bool, r: u8) -> u32 {
        if x {
            self.xmm[usize::from(r)]
        } else {
            self.gpr[usize::from(r)]
        }
    }

    fn take_reg(&mut self, v: usize, r: u8) {
        if self.vs[v].x {
            self.used_x |= 1 << r;
            self.xmm[usize::from(r)] = v as u32;
            self.held_x |= 1 << r;
        } else {
            self.used_g |= 1 << r;
            self.gpr[usize::from(r)] = v as u32;
            self.held_g |= 1 << r;
        }
        self.vs[v].reg = r;
    }

    fn free_reg(&mut self, v: usize) {
        let r = self.vs[v].reg;
        if r == NOREG {
            return;
        }
        if self.vs[v].x {
            self.xmm[usize::from(r)] = NONE;
            self.held_x &= !(1 << r);
        } else {
            self.gpr[usize::from(r)] = NONE;
            self.held_g &= !(1 << r);
        }
        self.vs[v].reg = NOREG;
    }

    fn rloc(x: bool, r: u8) -> Loc {
        if x {
            Loc::X(r)
        } else {
            Loc::G(r)
        }
    }

    fn set_cur(&mut self, x: bool, r: u8) {
        if x {
            self.cur_x |= 1 << r;
        } else {
            self.cur_g |= 1 << r;
        }
    }

    fn ensure_slot(&mut self, v: usize) -> R<u16> {
        if self.vs[v].slot != NOSLOT {
            return Ok(self.vs[v].slot);
        }
        if self.next_slot >= self.ext {
            return Err("spill slots");
        }
        self.vs[v].slot = self.next_slot;
        self.next_slot += 1;
        if let Some(a) = self.home_of.get(v).copied().flatten() {
            self.homes.push((self.vs[v].slot, a));
        }
        Ok(self.vs[v].slot)
    }

    fn pick_free(&self, x: bool, excl: u16, hint: u8) -> Option<u8> {
        let m = if x {
            self.avail_x & !self.held_x & !excl & !self.cur_x
        } else {
            self.avail_g & !self.held_g & !excl & !self.cur_g & GPR_POOL_MASK
        };
        if m == 0 {
            return None;
        }
        if hint < 16 && m >> hint & 1 != 0 {
            return Some(hint);
        }
        Some(m.trailing_zeros() as u8)
    }

    /// Evicts the value with the lowest defining ref (weak snapshot-only values first) of the class; its reload follows the current instruction.
    /// When every candidate is pinned by an open snapshot (`fusecov` bit 0), the lowest pinned value is evicted and the open exit maps that name its
    /// register are patched to its spill slot (stored at its definition, so it holds the value at every guard of those snapshots).
    fn try_evict(
        &mut self,
        x: bool,
        excl: u16,
        out: &mut ra::InsBuf,
        snaps: &mut ra::SnapLocs,
    ) -> R<u8> {
        let (avail, cur) = if x {
            (self.avail_x, self.cur_x)
        } else {
            (self.avail_g & GPR_POOL_MASK, self.cur_g)
        };
        let mut cand = avail & !excl & !cur;
        let mut best: Option<(i64, u8)> = None;
        let mut best_pinned: Option<(i64, u8)> = None;
        while cand != 0 {
            let r = cand.trailing_zeros() as u8;
            cand &= cand - 1;
            let h = self.holder(x, r);
            if h == NONE {
                continue;
            }
            let v = h as usize;
            let mut sc = v as i64;
            if self.vs[v].weak {
                sc -= 1_000_000;
            }
            if self.vs[v].pins > 0 {
                bump(5, 1);
                if best_pinned.is_none_or(|(b, _)| sc < b) {
                    best_pinned = Some((sc, r));
                }
                continue;
            }
            if best.is_none_or(|(b, _)| sc < b) {
                best = Some((sc, r));
            }
        }
        let r = match (best, best_pinned) {
            (Some((_, r)), _) => r,
            (None, Some((_, r))) if self.patch_pins => {
                let v = self.holder(x, r) as usize;
                let slot = self.ensure_slot(v)?;
                let reg = Self::rloc(x, r);
                let vr = (v + usize::from(REF_BIAS)) as Ref;
                for k in 0..self.open.len() {
                    let (s, st, en) = self.open[k];
                    let mut hit = false;
                    for pv in &mut self.open_v[st as usize..en as usize] {
                        if *pv as usize == v {
                            *pv = NONE;
                            hit = true;
                        }
                    }
                    // (MUTANT `fusecov_patch_skip`: the open exit maps keep the evicted register)
                    if hit && !mutants::active("fusecov_patch_skip") {
                        for (e, l) in self
                            .ir
                            .snap_entries(s)
                            .iter()
                            .zip(snaps[s as usize].iter_mut())
                        {
                            if e.r == vr && *l == reg {
                                *l = Loc::Spill(slot);
                            }
                        }
                    }
                }
                self.vs[v].pins = 0;
                r
            }
            _ => return Err("no victim"),
        };
        let v = self.holder(x, r) as usize;
        let slot = self.ensure_slot(v)?;
        if !mutants::active("asmfuse_no_reload") {
            out.push_post(
                self.cur_i,
                Reload {
                    reg: Self::rloc(x, r),
                    slot,
                    r: (v + usize::from(REF_BIAS)) as Ref,
                },
            );
        }
        self.free_reg(v);
        if x {
            self.ev_x |= 1 << r;
        } else {
            self.ev_g |= 1 << r;
        }
        Ok(r)
    }

    /// `RAPOL_CALLSPILL`: every unpinned value in a register the helper call destroys is evicted at the call.
    fn spill_across_call(&mut self, out: &mut ra::InsBuf) -> R<()> {
        for x in [false, true] {
            let mut m = if x { self.held_x } else { self.held_g & 0x1FF };
            while m != 0 {
                let r = m.trailing_zeros() as u8;
                m &= m - 1;
                let v = self.holder(x, r) as usize;
                if self.vs[v].pins > 0 {
                    continue;
                }
                let slot = self.ensure_slot(v)?;
                out.push_post(
                    self.cur_i,
                    Reload {
                        reg: Self::rloc(x, r),
                        slot,
                        r: (v + usize::from(REF_BIAS)) as Ref,
                    },
                );
                self.free_reg(v);
                if x {
                    self.ev_x |= 1 << r;
                } else {
                    self.ev_g |= 1 << r;
                }
            }
        }
        Ok(())
    }

    fn alloc_temp(
        &mut self,
        x: bool,
        excl: u16,
        hint: u8,
        must: bool,
        out: &mut ra::InsBuf,
        snaps: &mut ra::SnapLocs,
    ) -> R<Option<u8>> {
        if let Some(r) = self.pick_free(x, excl, hint) {
            return Ok(Some(r));
        }
        if must {
            return self.try_evict(x, excl, out, snaps).map(Some);
        }
        Ok(None)
    }

    fn end_loc(
        &mut self,
        r: Ref,
        hint: Loc,
        ends: &[Loc],
        refs: &[Ref],
        end_ix: &[u32],
        out: &mut ra::InsBuf,
    ) -> R<Loc> {
        if r == NOREF {
            return Err("NOREF at the end");
        }
        if r < REF_BIAS {
            return Ok(Loc::Const(r));
        }
        let v = idx(r);
        // (section 114D, stage W: the first position of each ref in the end uses, from the facts; a linear search without them)
        let first = match end_ix.get(v) {
            Some(&k) => (k as usize) < refs.len(),
            None => false,
        };
        if first {
            return Ok(ends[end_ix[v] as usize]);
        }
        if end_ix.len() <= v {
            if let Some(k) = refs.iter().position(|&q| q == r) {
                return Ok(ends[k]);
            }
        }
        if v >= self.vs.len() || !self.vs[v].def {
            return Err("end use of a non-value");
        }
        let x = self.vs[v].x;
        if self.vs[v].reg != NOREG {
            return Ok(Self::rloc(x, self.vs[v].reg));
        }
        let h = match hint {
            Loc::G(n) if !x => n,
            Loc::X(n) if x => n,
            _ => self.vs[v].hint,
        };
        Ok(
            match self.alloc_temp(x, 0, h, false, out, &mut ra::SnapLocs::default())? {
                Some(reg) => {
                    self.take_reg(v, reg);
                    Self::rloc(x, reg)
                }
                None => Loc::Spill(self.ensure_slot(v)?),
            },
        )
    }

    /// One instruction, as `ra::Ra::process`: (a) the result, (b) the operands, (c) the exit map at the last guard of a snapshot, (e) the unpin at
    /// its first guard.
    #[inline(never)]
    fn process(&mut self, i: usize, out: &mut ra::InsBuf, snap_locs: &mut ra::SnapLocs) -> R<()> {
        let ir = self.ir;
        let ins = ir.ins[i];
        self.cur_i = i;
        self.cur_g = 0;
        self.cur_x = 0;
        self.ev_g = 0;
        self.ev_x = 0;
        let (mut dmask_g, mut dmask_x) = (0u16, 0u16);
        let mut dst_loc = Loc::None;
        if self.vs[i].def {
            let x = self.vs[i].x;
            let r = if self.vs[i].reg != NOREG {
                let r = self.vs[i].reg;
                self.free_reg(i);
                r
            } else {
                self.alloc_temp(x, 0, NOREG, true, out, snap_locs)?
                    .ok_or("pressure")?
            };
            dst_loc = Self::rloc(x, r);
            if x {
                dmask_x = 1 << r;
                self.used_x |= 1 << r;
            } else {
                dmask_g = 1 << r;
                self.used_g |= 1 << r;
            }
            out.ins[i].dst = dst_loc;
            if self.vs[i].slot != NOSLOT && !mutants::active("asmfuse_no_store") {
                out.push_store(i, self.vs[i].slot);
            }
        }
        let live_after = if ra::is_call(ir, &ins) {
            if self.callspill && ra::always_calls(&ins) {
                self.spill_across_call(out)?;
            }
            // (`V9` / `V10` are callee-saved)
            Some((self.held_g & 0x1FF, self.held_x))
        } else {
            None
        };
        let refs = ra::operand_refs(ir, self.fused, i);
        let mut locs = [Loc::None; 3];
        for k in 0..3 {
            let r = refs[k];
            if r == NOREF {
                continue;
            }
            if r < REF_BIAS {
                locs[k] = Loc::Const(r);
                continue;
            }
            if let Some(j) = (0..k).find(|&j| refs[j] == r) {
                locs[k] = locs[j];
                continue;
            }
            let v = idx(r);
            if v >= i || !self.vs[v].def {
                return Err("operand not a value defined before its use");
            }
            let x = self.vs[v].x;
            if self.vs[v].reg != NOREG {
                let reg = self.vs[v].reg;
                self.vs[v].weak = false;
                self.set_cur(x, reg);
                locs[k] = Self::rloc(x, reg);
                continue;
            }
            let mut excl = 0u16;
            let mut hint = self.vs[v].hint;
            match dst_loc {
                // (MUTANT `asmfuse_two_addr`: the second operand may get the destination's register)
                Loc::G(d) if !x && k == 1 && !mutants::active("asmfuse_two_addr") => excl = 1 << d,
                Loc::X(d) if x && k == 1 && !mutants::active("asmfuse_two_addr") => excl = 1 << d,
                Loc::G(d) if !x && k == 2 && ins.op == TOp::Aload => {
                    if self.pick_free(false, 1 << d, hint).is_some() {
                        excl = 1 << d;
                    }
                }
                Loc::G(d) if !x && k == 0 => hint = d,
                Loc::X(d) if x && k == 0 => hint = d,
                _ => {}
            }
            let reg = self
                .alloc_temp(x, excl, hint, true, out, snap_locs)?
                .ok_or("pressure")?;
            self.take_reg(v, reg);
            self.vs[v].weak = false;
            self.set_cur(x, reg);
            locs[k] = Self::rloc(x, reg);
        }
        out.ins[i].ops = locs;
        if let Some((g, x)) = live_after {
            self.calls.push(CallSite {
                at: i,
                live: ra::CallClobber {
                    // (MUTANT `asmfuse_call_live`: the general registers live across the call are not saved)
                    gpr: if mutants::active("asmfuse_call_live") {
                        0
                    } else {
                        g & !self.ev_g
                    },
                    xmm: x & !self.ev_x,
                },
            });
        }
        if ins.flags & F_GUARD != 0 {
            let s = aux_snap(ins.aux);
            let su = s as usize;
            if self.snap_last[su] == i as u32 {
                self.exit_map(s, i, dmask_g, dmask_x, out, snap_locs)?;
            }
            if cfg!(debug_assertions) && self.snap_last[su] != i as u32 {
                // the exit map was fixed at the snapshot's last guard: every register it names still holds its value at this guard (the pins)
                for (e, l) in ir.snap_entries(s).iter().zip(&snap_locs[su]) {
                    if let (Loc::G(r) | Loc::X(r), true) = (*l, TraceIr::is_ins(e.r)) {
                        assert_eq!(
                            self.vs[idx(e.r)].reg,
                            r,
                            "fused exit map of snapshot {s} moved at guard {i}"
                        );
                    }
                }
            }
            if self.snap_first[su] == i as u32 && self.snap_last[su] != i as u32 {
                if let Some(k) = self.open.iter().rposition(|o| o.0 == s) {
                    let (_, st, en) = self.open.swap_remove(k);
                    for k in st as usize..en as usize {
                        let v = self.open_v[k];
                        if v != NONE {
                            self.vs[v as usize].pins -= 1;
                        }
                    }
                    if self.open.is_empty() {
                        self.open_v.clear();
                    }
                }
            }
        }
        Ok(())
    }

    /// The exit map of snapshot `s` at its last guard `i` (section 115D, stage 5: one tight loop over the entries; the map is written in place
    /// into the flat array of every snapshot's map, which starts as `Loc::None`).
    #[inline(always)]
    fn exit_map(
        &mut self,
        s: u32,
        i: usize,
        dmask_g: u16,
        dmask_x: u16,
        out: &mut ra::InsBuf,
        snap_locs: &mut ra::SnapLocs,
    ) -> R<()> {
        let su = s as usize;
        let ir = self.ir;
        // (MUTANT `fa_exitmap_no_pin`: a snapshot with several guards pins nothing: a register of its map may be handed to another value
        // between its guards)
        let multi =
            self.snap_first[su] != self.snap_last[su] && !mutants::active("fa_exitmap_no_pin");
        let ents = ir.snap_entries(s);
        let base = snap_locs.start(su) as usize;
        let st = self.open_v.len() as u32;
        // (stage 4: what `exit::xcheck` refuses: a dynamic-number or sunk-table entry, a constant of another kind, a raw value; the locations the
        // pass writes are valid ones)
        let mut bad = false;
        for (ek, e) in ents.iter().enumerate() {
            let r = e.r;
            bad |= e.flags & (SNAP_NKIND | SNAP_SUNK_ANY) != 0;
            if r < REF_BIAS {
                if r != NOREF {
                    bad |= !super::super::exit::const_exit_ok(ir, r);
                    snap_locs.flat_mut()[base + ek] = Loc::Const(r);
                }
                continue;
            }
            let v = idx(r);
            if v >= i {
                return Err("snapshot ref unusable");
            }
            let vs = self.vs[v];
            if !vs.def {
                return Err("snapshot ref unusable");
            }
            bad |= vs.xbad;
            let loc = if vs.reg != NOREG {
                if multi {
                    self.vs[v].pins += 1;
                    self.open_v.push(v as u32);
                }
                Self::rloc(vs.x, vs.reg)
            } else if vs.slot != NOSLOT {
                Loc::Spill(vs.slot)
            } else {
                let x = vs.x;
                let excl = if x {
                    dmask_x | self.cur_x
                } else {
                    dmask_g | self.cur_g
                };
                match self.alloc_temp(x, excl, vs.hint, false, out, snap_locs)? {
                    Some(r) => {
                        self.take_reg(v, r);
                        self.vs[v].weak = true;
                        if multi {
                            self.vs[v].pins += 1;
                            self.open_v.push(v as u32);
                        }
                        Self::rloc(x, r)
                    }
                    None => Loc::Spill(self.ensure_slot(v)?),
                }
            };
            snap_locs.flat_mut()[base + ek] = loc;
        }
        let en = self.open_v.len() as u32;
        if en != st {
            self.open.push((s, st, en));
        }
        // (MUTANT `xvouch_all`: every written map is vouched for: an entry the exit builder refuses fails at the exit)
        self.vouch[su] = u8::from(!bad || mutants::active("xvouch_all"));
        Ok(())
    }

    /// A double register holding no live value here and not used by the current instruction (the highest, as the old whole-trace scan).
    fn free_x_here(&self) -> Option<u8> {
        (0..16u8)
            .rev()
            .find(|&x| (self.held_x | self.cur_x) >> x & 1 == 0)
    }
}

#[inline(never)]
fn run(
    ir: &TraceIr,
    writeback: &[SnapEntry],
    end: &[Ref],
    end_hints: &[Loc],
    ropts: &RaOpts,
    env: &AsmEnv,
    lim: u32,
    cov: u32,
    be2: u32,
    fastemit: u32,
) -> R<FuseBody> {
    // R1 (`regcarry`): check before `facts::build` and `Cx` setup so carrying links bail out immediately.
    if let Some(sd) = env.side.filter(|s| s.link_cell != 0) {
        if carry_plan_of(ir, env, sd, writeback).is_some() {
            return Err("carrying link");
        }
    }
    let n = ir.ins.len();
    let mut pt = super::super::phase::p0();
    // Section 114D (stage W): the facts of one forward walk, in arrays reused across compiles (the walks it replaced, `ra::fusion`, the home
    // map and the pre-scan, are gone; the fusion flags are compared with the allocator's under `ccheck`)
    let mut w = super::facts::Lease::take();
    w.build(ir, end, ropts, cov & COV_HOMES != 0)?;
    pt = super::super::phase::p1(4, pt);
    let rbp = ropts.xregs & 1 != 0 || ropts.pol & ra::RAPOL_RBP != 0;
    let mut avail_g: u16 = 0x17F | (u16::from(rbp) << 9);
    if let Some(r) = ropts.reserve_gpr {
        avail_g &= !(1u16 << r);
    }
    let mut avail_x: u16 = 0xFFFF;
    avail_g &= !w.clob_g;
    avail_x &= !w.clob_x;
    let vs = std::mem::take(&mut w.vs);
    let snap_first = std::mem::take(&mut w.snap_first);
    let snap_last = std::mem::take(&mut w.snap_last);
    if lim >= 2 {
        // `asmfuse=2` (tests): three general and four double registers, so that evictions, spills, reloads and pinned exit maps are common
        let mut k = 0;
        let mut m = 0u16;
        for r in 0..16 {
            if avail_g >> r & 1 != 0 && k < 3 {
                m |= 1 << r;
                k += 1;
            }
        }
        avail_g = m;
        avail_x &= 0x00F0;
    }
    let ext = if cov & COV_ROOM != 0 {
        FUSE_EXT_COV
    } else {
        FUSE_EXT
    };
    pt = super::super::phase::p1(6, pt);
    let home_of = std::mem::take(&mut w.home);
    let mut open = std::mem::take(&mut w.open);
    open.clear();
    let mut open_v = std::mem::take(&mut w.open_v);
    open_v.clear();
    let al0 = Allocation {
        fused: std::mem::take(&mut w.fused),
        nspill: ext,
        ..Allocation::default()
    };
    pt = super::super::phase::p1(5, pt);
    let mut fa = Fa {
        ir,
        fused: &al0.fused,
        vs,
        gpr: [NONE; 16],
        xmm: [NONE; 16],
        held_g: 0,
        held_x: 0,
        used_g: 0,
        used_x: 0,
        avail_g,
        avail_x,
        cur_g: 0,
        cur_x: 0,
        cur_i: n,
        ev_g: 0,
        ev_x: 0,
        callspill: ropts.pol & ra::RAPOL_CALLSPILL != 0,
        calls: Vec::new(),
        next_slot: 0,
        snap_first,
        snap_last,
        open,
        open_v,
        vouch: vec![0; ir.snaps.len()],
        patch_pins: cov & COV_ROOM != 0,
        ext,
        home_of,
        homes: Vec::new(),
    };
    let no_snaps = super::super::exit::Snaps::default();
    // (stage W: reuse pooled `Cx` scratch across fused compiles; body ops go directly to `enc` when `be2 != 0`)
    let mut cx = Cx::from_pool(&super::FUSE_POOL, ir, &al0, &no_snaps, env, 0);
    cx.fbody = true;
    // (as `assemble_dl_in`: a rolled root with entry bookkeeping whose guards exit to the head's dispatch)
    cx.first_flag = env.head != 0 && (0..n).any(|i| cx.entry_kind(i) == EntryKind::FirstIter);
    let direct = be2 != 0;
    if !direct && cx.p.ops.capacity() < 32 {
        cx.p.ops.reserve(32 - cx.p.ops.capacity());
    }
    cx.fal.reset(n);
    cx.fsnap.reset_for(ir);
    pt = super::super::phase::p1(7, pt);
    // the end of the trace: the writeback values, first (the scan is backwards)
    let mut end_locs: Vec<Loc> = Vec::with_capacity(end.len());
    let end_ix: &[u32] = &w.end_ix;
    for (k, &r) in end.iter().enumerate() {
        let h = end_hints.get(k).copied().unwrap_or(Loc::None);
        let l = fa.end_loc(r, h, &end_locs, &end[..k], end_ix, &mut cx.fal)?;
        end_locs.push(l);
    }
    cx.fhomes.clone_from(&fa.homes);
    let loop_l = cx.label();
    let (has_hshape, has_hstore) = (w.has_hshape, w.has_hstore);
    if has_hshape {
        cx.shape_dropped = shape_dropped(ir, env.shape_min);
    }
    // B2 (`b2tag`): the known node tags are a forward fact of the straight-line code; `HSTORE` reads them: taken in a forward scan of the IR
    // (section 115D: the facts of every `HSTORE` as a range of one flat list, not a vector each)
    let mut kt_flat = std::mem::take(&mut w.kt_flat);
    kt_flat.clear();
    let mut kt_at = std::mem::take(&mut w.kt_at);
    kt_at.clear();
    if env.b2_tag && has_hstore {
        // (section 115D: from the first `HLOAD` / `HSTORE` / `ALOAD` / `ASTORE` to the last `HSTORE` / `ASTORE`)
        for i in w.tag_first..=w.tag_last {
            if matches!(ir.ins[i].op, TOp::Hstore | TOp::Astore) {
                let s = kt_flat.len() as u32;
                kt_flat.extend_from_slice(&cx.ktag);
                kt_at.push((i, s, kt_flat.len() as u32));
            }
            cx.track_tags(i);
        }
        cx.ktag.clear();
    }
    if direct {
        let cap = 32 * n + 256;
        if let Some(e) = cx.enc.as_deref_mut() {
            e.reset_body(cap, 1024);
        } else {
            cx.enc = Some(Box::new(crate::benc::BodyEnc::new(cap)));
        }
    } else {
        cx.enc = None;
    }
    // Section 200BI (`fastemit`): the lean emitters of the simple guard / load ops (the direct encoder only)
    let fe = if cx.fast_env_ok() { fastemit & 0xFF } else { 0 };
    let fe_check = fastemit & super::fastemit::FE_CHECK != 0;
    // (`be2`: per instruction where its code starts, `benc::BodyEnc::cut`)
    let mut cuts: Vec<[u32; 3]> = if direct {
        crate::benc::take_cuts(n)
    } else {
        Vec::new()
    };
    let mut rev: Vec<Op> = std::mem::take(&mut w.rev);
    rev.clear();
    if !direct && rev.capacity() < 8 * n + 16 {
        rev.reserve(8 * n + 16 - rev.capacity());
    }
    // per instruction: (length of `rev` behind its group, offset of its code inside the group behind the R2 room checks)
    let mut at_rev: Vec<(u32, u32)> = std::mem::take(&mut w.at_rev);
    at_rev.clear();
    if !direct {
        at_rev.resize(n, (0, 0));
    }
    // the placeholder guard of a native self-call / return assembles to nothing (`assemble_dl_in` emits the push / the return's guards)
    let placeholder = (ir.rec_call.is_some() || ir.rec_ret.is_some()).then_some(n.wrapping_sub(1));
    // an instruction whose emission waits for the one in front of it (B4-3: the `HLOAD` behind its `HREFK`: the pair is emitted forwards, the
    // `HREFK` decides the fusion with both allocated)
    let mut held: Option<usize> = None;
    pt = super::super::phase::p1(8, pt);
    for i in (0..n).rev() {
        fa.process(i, &mut cx.fal, &mut cx.fsnap)?;
        pt = super::super::phase::p1(9, pt);
        if fa.homes.len() != cx.fhomes.len() {
            // (section 103.1: a home handed out at this instruction; its reloads and its definition's store are emitted behind)
            cx.fhomes.extend_from_slice(&fa.homes[cx.fhomes.len()..]);
        }
        let pair = i > 0
            && ir.ins[i].op == TOp::Hload
            && ir.ins[i - 1].op == TOp::Hrefk
            && ir.ins[i].a == REF_BIAS + (i - 1) as Ref;
        if pair {
            held = Some(i);
            continue;
        }
        if fe & super::fastemit::FE_TNEW != 0 && ir.ins[i].op == TOp::Tnew {
            // (section 209BR: the call site of the helper call of the `TNEW`, which the generic loop below sets for every instruction)
            cx.fcall = fa.calls.last().copied().filter(|c| c.at == i);
        }
        if fe != 0 && cx.fast_run(i, held, placeholder, fe, fe_check, loop_l, &mut cuts) {
            held = None;
            pt = super::super::phase::p1(10, pt);
            continue;
        }
        cx.p.ops.clear();
        let last = held.take().unwrap_or(i);
        for j in i..=last {
            if placeholder == Some(j) {
                if !(ir.ins[j].op == TOp::Eq && ir.ins[j].flags & F_GUARD != 0) {
                    return Err("native trace without its placeholder guard");
                }
                match cx.enc.as_ref() {
                    Some(e) => cuts[j] = e.cut(),
                    None => at_rev[j].1 = cx.p.ops.len() as u32,
                }
                continue;
            }
            cx.ffree_x = (ir.ins[j].op == TOp::Fcmp).then(|| fa.free_x_here());
            cx.fcall = fa.calls.last().copied().filter(|c| c.at == j);
            if matches!(ir.ins[j].op, TOp::Hstore | TOp::Astore) {
                // (the scan is forwards, the pass backwards: the facts of this store are the last ones noted)
                cx.ktag.clear();
                if let Some(&(at, s, e)) = kt_at.last() {
                    if at == j {
                        cx.ktag.extend_from_slice(&kt_flat[s as usize..e as usize]);
                        kt_at.pop();
                    }
                }
            }
            cx.side_room_block(j).map_err(|_| "room checks")?;
            match cx.enc.as_ref() {
                Some(e) => cuts[j] = e.cut(),
                None => at_rev[j].1 = cx.p.ops.len() as u32,
            }
            cx.pre(j);
            cx.ins(j, loop_l).map_err(|_| "emitter")?;
            cx.post(j);
        }
        pt = super::super::phase::p1(10, pt);
        if let Some(e) = cx.enc.as_mut() {
            let base = e.end_group();
            for c in &mut cuts[i..=last] {
                c[0] = base - c[0];
            }
            continue;
        }
        rev.extend(cx.p.ops.drain(..).rev());
        for e in &mut at_rev[i..=last] {
            e.0 = rev.len() as u32;
        }
        pt = super::super::phase::p1(11, pt);
    }
    if held.is_some() {
        return Err("held instruction");
    }
    if !fa.open.is_empty() {
        return Err("snapshot left open");
    }
    bump(4, u64::from(fa.next_slot));
    let at: Vec<u32> = if let Some(e) = cx.enc.as_deref_mut() {
        // (the cut positions of `Op::Blob`: `i + 1` is in front of instruction `i`)
        let at = (1..=n as u32).collect();
        cx.p.ops = Vec::new();
        let blob = e.finish_keep(cuts).ok_or("be2: op")?;
        cx.p.blob = Some(std::sync::Arc::new(blob));
        at
    } else {
        let total = rev.len() as u32;
        let at: Vec<u32> = at_rev.iter().map(|&(e, o)| total - e + o).collect();
        rev.reverse();
        cx.p.ops = std::mem::take(&mut rev);
        at
    };
    // (snapshots no guard uses keep their map of `None`s, as in the old allocation)
    let snap_locs = std::mem::take(&mut cx.fsnap);
    let used = [u32::from(fa.used_g), u32::from(fa.used_x)];
    let mut calls = std::mem::take(&mut fa.calls);
    calls.reverse();
    let homes = std::mem::take(&mut fa.homes);
    let vouch = std::mem::take(&mut fa.vouch);
    {
        // (the state vectors go back to the workspace for the next compile)
        w.vs = std::mem::take(&mut fa.vs);
        w.snap_first = std::mem::take(&mut fa.snap_first);
        w.snap_last = std::mem::take(&mut fa.snap_last);
        w.home = std::mem::take(&mut fa.home_of);
        w.open = std::mem::take(&mut fa.open);
        w.open_v = std::mem::take(&mut fa.open_v);
        w.kt_flat = kt_flat;
        w.kt_at = kt_at;
        w.rev = rev;
        w.at_rev = at_rev;
    }
    drop(fa);
    cx.fhomes.clear();
    let st = cx.take_state();
    let fal = std::mem::take(&mut cx.fal);
    cx.recycle_to(&super::FUSE_POOL);
    super::super::phase::p1(12, pt);
    Ok(FuseBody {
        body: FusedBody {
            st,
            at,
            direct: be2 & 2 != 0,
        },
        fal,
        snap_locs,
        fused: al0.fused,
        end_locs,
        used,
        calls,
        homes,
        ext,
        vouch,
    })
}

impl FuseBody {
    /// The allocation of the pass in the old form, for the stages that read one (`build_exits_ex`, the shape hash, dumps). Call once.
    pub fn allocation(&mut self) -> Allocation {
        let (ins, slots, reloads) = self.fal.finish();
        Allocation {
            ins,
            slots,
            reloads,
            fused: std::mem::take(&mut self.fused),
            snap_locs: std::mem::take(&mut self.snap_locs),
            vouch: std::mem::take(&mut self.vouch),
            end_locs: std::mem::take(&mut self.end_locs),
            nspill: self.ext,
            backedge_after: 0,
            used: std::cell::Cell::new(Some(self.used)),
            calls: std::mem::take(&mut self.calls),
            // (MUTANT `fusecov_home_lost`: the home slots are left out of the allocation: the exits read spill slots never stored)
            homes: if mutants::active("fusecov_home_lost") {
                Vec::new()
            } else {
                std::mem::take(&mut self.homes)
            },
            ..Allocation::default()
        }
    }

    /// The body for [`assemble_dl_in`] (call after [`FuseBody::allocation`]).
    pub(crate) fn into_body(self) -> FusedBody {
        self.body
    }
}
