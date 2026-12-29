//! Snapshots of the recorder (docs/JIT_TRACE.md 5.4, TR3, TR3a, TR5, TR22b): the slot map the recorder keeps while it
//! records one iteration, the construction of snapshot maps from it, and the count-model fix-up (`refund`, `land`) that
//! runs when the iteration is closed and its total instruction count `n` is known.
//!
//! The model (P3a: the root frame; P3b: inlined frames, slots are root-relative so a callee's registers are just
//! slots above its caller's):
//!
//! * [`SlotMap`] tracks, per root-relative slot, the *current* ref (the SSA value the interpreter's slot holds at this
//!   point of the recorded path), the unmodified `SLOAD` ref of the slot (what the stack holds from the start of the
//!   iteration), the type at its first read (the entry type, TR24c) and whether an instruction of the path wrote it.
//! * A snapshot is taken lazily at the first guard that is actually emitted for an instruction `P` (guards that fold
//!   away or hit the CSE chain do not create one) and describes the state *before* `P` (TR3a): every slot written on
//!   the path so far, temporaries included, dead or not (TR3: no pruning). A slot is omitted only when the stack
//!   already holds its value (never written, or its current ref is its own unmodified `SLOAD`).
//! * `refund` and `land` depend on the total count `n` of the segment, so they are patched at close ([`fixup`]):
//!   `refund = n_charged - fetches(pc) - land(pc)` with `n_charged = n` for every guard after the segment's budget
//!   charge and `0` for the two guards before it (the `POLL` and `BUDGET` at the loop top use the *uncharged*
//!   snapshot 0, which lands on `pcl[H]`).

use super::ir::*;
use super::mutants;
use super::sink::{LiveMemo, SnapLive};
use crate::lower::{LabelKind, Lowered};
use rn_core::instruction::Instruction;
use rn_core::ver::active::OpCode;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;

/// Per-slot state of the recorder (root frame).
#[derive(Debug, Default)]
pub struct SlotMap {
    /// The slot's current ref; [`NOREF`] = never touched on the path (the stack holds the value).
    pub cur: Vec<Ref>,
    /// The unmodified `SLOAD` of the slot ([`NOREF`] = not loaded).
    pub sload: Vec<Ref>,
    /// The type at the first read of the slot (the type its `SLOAD` checks).
    pub entry_ty: Vec<Option<Ty>>,
    /// Was the slot written by an instruction of the path? (Set through [`SlotMap::def`] / [`SlotMap::set_written`], which keep `wmask` in step.)
    pub written: Vec<bool>,
    /// T2 (docs/JIT_TRACE.md section 39.3): `written` as a bit set (bit `s % 64` of word `s / 64`), so that [`SlotMap::entries`] visits the written
    /// slots only (it ran over every slot of the frame for every snapshot: 2.7 % of `apps/raytrace`'s instructions).
    pub wmask: Vec<u64>,
    /// Path step of the last instruction that read the slot (`-1`: never); only the `snap_prune_dead` mutant uses it.
    pub last_read: Vec<i32>,
    /// Section 111B-R (`cspeed` lever `RSTEP`): while `jr_on`, the state of a slot before each change since [`SlotMap::journal_start`]
    /// (`slot, cur, sload, entry_ty, written, last_read`, oldest first) and the number of slots then. Every change of the map goes through
    /// [`SlotMap::loaded`], [`SlotMap::def`], [`SlotMap::set_written`], [`SlotMap::read_at`], [`SlotMap::undef`] or [`SlotMap::grow`].
    jr: Vec<(u16, Ref, Ref, Option<Ty>, bool, i32)>,
    jr_on: bool,
    jr_len: usize,
}

// T2 (docs/JIT_TRACE.md section 39.3): `clone_from` reuses the vectors (the derived one is `*self = source.clone()`: six allocations and six frees
// for the recorder's per-step copy of the map, `Rec::st_sm`).
impl Clone for SlotMap {
    fn clone(&self) -> SlotMap {
        SlotMap {
            cur: self.cur.clone(),
            sload: self.sload.clone(),
            entry_ty: self.entry_ty.clone(),
            written: self.written.clone(),
            wmask: self.wmask.clone(),
            last_read: self.last_read.clone(),
            jr: Vec::new(),
            jr_on: false,
            jr_len: 0,
        }
    }

    fn clone_from(&mut self, src: &SlotMap) {
        self.cur.clone_from(&src.cur);
        self.sload.clone_from(&src.sload);
        self.entry_ty.clone_from(&src.entry_ty);
        self.written.clone_from(&src.written);
        self.wmask.clone_from(&src.wmask);
        self.last_read.clone_from(&src.last_read);
        self.jr.clear();
        self.jr_on = false;
    }
}

impl SlotMap {
    /// A map for a frame of `n` slots.
    pub fn new(n: usize) -> SlotMap {
        SlotMap {
            cur: vec![NOREF; n],
            sload: vec![NOREF; n],
            entry_ty: vec![None; n],
            written: vec![false; n],
            wmask: vec![0; n.div_ceil(64)],
            last_read: vec![-1; n],
            jr: Vec::new(),
            jr_on: false,
            jr_len: 0,
        }
    }

    /// Section 111B-R: starts (restarts) the journal: [`SlotMap::at_start`] rebuilds the map as it is now.
    pub fn journal_start(&mut self) {
        self.jr.clear();
        self.jr_on = true;
        self.jr_len = self.cur.len();
    }

    /// Section 111B-R: is a journal running (started on this very map: a map built since has none)?
    pub fn journal_on(&self) -> bool {
        self.jr_on
    }

    /// Section 111B-R: the map as it was at [`SlotMap::journal_start`] (the changes undone newest first, the slots grown since cut off).
    /// Mutant `recd_journal_no_undo`: the map as it is now.
    pub fn at_start(&self) -> SlotMap {
        let mut m = self.clone();
        if mutants::active("recd_journal_no_undo") {
            return m;
        }
        for &(s, cur, sload, ety, w, lr) in self.jr.iter().rev() {
            let s = usize::from(s);
            m.cur[s] = cur;
            m.sload[s] = sload;
            m.entry_ty[s] = ety;
            m.set_written(s, w);
            m.last_read[s] = lr;
        }
        let n = self.jr_len;
        m.cur.truncate(n);
        m.sload.truncate(n);
        m.entry_ty.truncate(n);
        m.written.truncate(n);
        m.wmask.truncate(n.div_ceil(64));
        m.last_read.truncate(n);
        m
    }

    /// Section 113C: the number of changes journaled so far (`None`: no journal runs).
    pub fn journal_len(&self) -> Option<usize> {
        self.jr_on.then_some(self.jr.len())
    }

    /// Section 113C: exchanges the state of the slots changed since the journal had `from` entries with the journal's, newest change first
    /// (`back`: the map becomes the one of that moment, the journal holds the states of now) or oldest first (the way back). The slots
    /// grown since stay (not written then: no snapshot entry). Nothing may change the map between the two calls.
    pub fn journal_swap(&mut self, from: usize, back: bool) {
        let n = self.jr.len();
        for j in from..n {
            let k = if back { n - 1 - (j - from) } else { j };
            let (s, cur, sload, ety, w, lr) = self.jr[k];
            let s = usize::from(s);
            self.jr[k] = (
                s as u16,
                self.cur[s],
                self.sload[s],
                self.entry_ty[s],
                self.written[s],
                self.last_read[s],
            );
            self.cur[s] = cur;
            self.sload[s] = sload;
            self.entry_ty[s] = ety;
            self.set_written_raw(s, w);
            self.last_read[s] = lr;
        }
    }

    /// Section 111B-R: the same slots with the same state (the journal aside)?
    pub fn same_state(&self, o: &SlotMap) -> bool {
        self.cur == o.cur
            && self.sload == o.sload
            && self.entry_ty == o.entry_ty
            && self.written == o.written
            && self.wmask == o.wmask
            && self.last_read == o.last_read
    }

    #[inline(always)]
    fn note(&mut self, slot: usize) {
        if self.jr_on {
            self.jr.push((
                slot as u16,
                self.cur[slot],
                self.sload[slot],
                self.entry_ty[slot],
                self.written[slot],
                self.last_read[slot],
            ));
        }
    }

    /// The instruction of path step `step` read `slot`.
    #[inline]
    pub fn read_at(&mut self, slot: usize, step: i32) {
        self.note(slot);
        self.last_read[slot] = step;
    }

    /// Forgets `slot` (never touched, not written).
    pub fn undef(&mut self, slot: usize) {
        self.note(slot);
        self.cur[slot] = NOREF;
        self.set_written_raw(slot, false);
    }

    /// Section 111B-R (`cspeed` lever `RPOOL`): makes `self` the map of a frame of `n` slots, as [`SlotMap::new`] builds it, in the vectors it has.
    pub fn reinit(&mut self, n: usize) {
        self.cur.clear();
        self.cur.resize(n, NOREF);
        self.sload.clear();
        self.sload.resize(n, NOREF);
        self.entry_ty.clear();
        self.entry_ty.resize(n, None);
        self.written.clear();
        self.written.resize(n, false);
        self.wmask.clear();
        self.wmask.resize(n.div_ceil(64), 0);
        self.last_read.clear();
        self.last_read.resize(n, -1);
        self.jr.clear();
        self.jr_on = false;
    }

    /// Number of slots.
    pub fn len(&self) -> usize {
        self.cur.len()
    }

    /// Grows the map to `n` slots (a callee frame above the current extent); never shrinks.
    pub fn grow(&mut self, n: usize) {
        if n > self.cur.len() {
            self.cur.resize(n, NOREF);
            self.sload.resize(n, NOREF);
            self.entry_ty.resize(n, None);
            self.written.resize(n, false);
            self.wmask.resize(n.div_ceil(64), 0);
            self.last_read.resize(n, -1);
        }
    }

    /// Is the map empty (a frame without slots)?
    pub fn is_empty(&self) -> bool {
        self.cur.is_empty()
    }

    /// The slot was loaded from the stack by `r` (an `SLOAD` of type `ty`): its value is the stack's.
    pub fn loaded(&mut self, slot: usize, r: Ref, ty: Ty) {
        self.note(slot);
        self.cur[slot] = r;
        self.sload[slot] = r;
        self.entry_ty[slot] = Some(ty);
    }

    /// An instruction of the path defined `slot` as `r`.
    pub fn def(&mut self, slot: usize, r: Ref) {
        self.note(slot);
        self.cur[slot] = r;
        self.set_written_raw(slot, true);
    }

    /// Sets the `written` flag of `slot` (and its bit in `wmask`).
    pub fn set_written(&mut self, slot: usize, w: bool) {
        self.note(slot);
        self.set_written_raw(slot, w);
    }

    fn set_written_raw(&mut self, slot: usize, w: bool) {
        self.written[slot] = w;
        let (i, b) = (slot / 64, 1u64 << (slot % 64));
        if w {
            self.wmask[i] |= b;
        } else {
            self.wmask[i] &= !b;
        }
    }

    /// The slots a snapshot must restore: written on the path and not holding their stack value already. In slot order.
    /// (T2: the set bits of `wmask` in ascending order are exactly the slots with `written`, so the result is the one of the scan over all slots.)
    pub fn entries(&self) -> Vec<SnapEntry> {
        // (sized once: the written slots bound the result; growing it one entry at a time was the larger cost of this function)
        let n: u32 = self.wmask.iter().map(|w| w.count_ones()).sum();
        let mut out = Vec::with_capacity(n as usize + 8);
        self.entries_into(&mut out);
        out
    }

    /// [`SlotMap::entries`] appended to `out` (section 43.2, T2b: [`take`] writes straight into the snapshot map of the trace instead of through a
    /// vector of its own that is allocated, filled, copied and freed again for every snapshot).
    pub fn entries_into(&self, out: &mut Vec<SnapEntry>) {
        // (section 128V, S1: room for every written slot reserved once and the entries written into it without a capacity test per entry;
        // the per-entry `push` was most of the cost of a snapshot)
        let n: usize = self.wmask.iter().map(|w| w.count_ones() as usize).sum();
        out.reserve(n);
        let spare = &mut out.spare_capacity_mut()[..n];
        let (cur, sload) = (&self.cur[..], &self.sload[..]);
        let mut k = 0usize;
        for (i, &w) in self.wmask.iter().enumerate() {
            let mut w = w;
            while w != 0 {
                let s = i * 64 + w.trailing_zeros() as usize;
                w &= w - 1;
                let c = cur[s];
                if c != NOREF && c != sload[s] {
                    spare[k].write(SnapEntry {
                        slot: s as u16,
                        r: c,
                        flags: 0,
                    });
                    k += 1;
                }
            }
        }
        let len = out.len() + k;
        // SAFETY: the first `k` slots of the spare capacity were written above (`k <= n`, the reserved room).
        unsafe { out.set_len(len) };
    }

    /// The first slot (lowest number) whose type at the end of the iteration differs from the type its first read
    /// checked (`Unstable`, TR24c): `(slot, entry type, final type)`.
    pub fn unstable(&self, ir: &TraceIr) -> Option<(u16, Ty, Ty)> {
        (0..self.cur.len()).find_map(|s| {
            let t0 = self.entry_ty[s]?;
            let t1 = ir.ty_of(self.cur[s]);
            (t0 != t1).then_some((s as u16, t0, t1))
        })
    }
}

/// Recorder-side facts about one snapshot, needed for the count-model fix-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapMeta {
    /// Index into the recorded path of the instruction the snapshot belongs to (TR3a); `0` for snapshot 0.
    pub step: u32,
    /// The pc of that instruction.
    pub pc: u32,
    /// Snapshot 0: taken before the segment's budget charge (`n_charged = 0`, `fetches = 0`).
    pub uncharged: bool,
    /// Index of the `Lowered` of the frame `pc` belongs to (`0`: the root proto), see [`fixup`].
    pub low: u32,
}

/// TR5.4 `land`: the landing label kind of `pc` and the instructions its label has prepaid (`0` for a pre-count head
/// label, `rem(pc)` for a mid-block label). Mutant `land_pre_mid_swap` exchanges the two kinds.
pub fn land_info(low: &Lowered, pc: u32) -> (Land, u32) {
    let kind = low.label_kind(pc);
    let swap = mutants::active("land_pre_mid_swap");
    match (kind, swap) {
        (LabelKind::Head, false) | (LabelKind::Mid, true) => (Land::Pre, 0),
        (LabelKind::Mid, false) | (LabelKind::Head, true) => (Land::Mid, low.rem(pc)),
        (LabelKind::Dead, _) => panic!("no tier-1 label at pc {pc}"),
    }
}

/// P-X: mutant `land_type_check_skip` (the landing labels of typed mid-block pcs omit the tag checks, `lower`).
pub fn land_check_skipped() -> bool {
    mutants::active("land_type_check_skip")
}

/// S73: mutant `landfix_live_rewrite` (with `landfix`, a typed landing label rewrites the tag of every known register, live ones included).
pub fn land_live_rewrite() -> bool {
    mutants::active("landfix_live_rewrite")
}

/// The instructions tier 1 counts for the interpreter step at `pc` (TR5.1 `fetches`, docs/JIT_TRACE.md 9.5): the
/// instruction itself (`Lowered::fetches`: none for a `Dead` follower) plus the instructions the interpreter executes
/// *without fetching* them: `TFORPREP` runs the `TFORCALL` and that the `TFORLOOP` (+2), `TFORCALL` runs the
/// `TFORLOOP` (+1) (`do_tforcall!` / `do_tforloop!` in vm_unsafe.rs; tier 1 counts all of them, gap G2 of
/// `tr_identity_pre.rs`). The prototype records no generic `for`, so the chain is 0 there; P3b / the full build rely on it.
pub fn step_cost(low: &Lowered, code: &[u32], pc: u32) -> u32 {
    let own = low.fetches(&[pc]);
    let chained = match Instruction(code[pc as usize]).opcode() {
        Some(OpCode::Tforprep) => 2,
        Some(OpCode::Tforcall) => 1,
        _ => 0,
    };
    own + chained
}

/// Patches `refund` and `land` of every snapshot once the segment total `n` is known (TR5.4, TR5.5):
/// `refund = n_charged - fetches(pc) - land(pc)`; `cost[i]` is [`step_cost`] of step `i` of the recorded path
/// (across frames: callee instructions and the `RETURN` are ordinary steps) and `land` is read from the `Lowered` of
/// the frame the snapshot's pc belongs to (`lows[meta.low]`).
pub fn fixup(ir: &mut TraceIr, meta: &[SnapMeta], lows: &[Rc<Lowered>], cost: &[u32], n: u32) {
    debug_assert_eq!(ir.snaps.len(), meta.len());
    thread_local! {
        static PRE: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    PRE.with(|cell| {
        let mut pre = cell.borrow_mut();
        // section 76.9 (`FIXSUM`): the fetched count before step `i` from prefix sums
        pre.clear();
        let need = cost.len() + 1;
        let cap = pre.capacity();
        if cap < need {
            pre.reserve(need - cap);
        }
        let mut acc = 0u32;
        pre.push(0);
        for &c in cost {
            acc = acc.wrapping_add(c);
            pre.push(acc);
        }
        if mutants::active("fixsum_shift") && pre.len() > 2 {
            pre.remove(1);
            pre.push(acc);
        }
        for (s, m) in ir.snaps.iter_mut().zip(meta) {
            let (land, amt) = land_info(&lows[m.low as usize], m.pc);
            let (charged, fetched) = if m.uncharged {
                (0, 0)
            } else {
                (n, pre[m.step as usize])
            };
            let mut refund = charged as i32 - fetched as i32 - amt as i32;
            if mutants::active("refund_off_by_one") && !m.uncharged {
                refund += 1;
            }
            s.refund = refund;
            s.land = land;
        }
    });
}

/// Mutant `snap_prune_dead`: drops from every snapshot the slots that no later instruction of the path reads (a
/// "liveness" optimisation TR3 forbids: `debug.getlocal` reads temporaries). Rebuilds the snapshot maps.
pub fn prune_dead(ir: &mut TraceIr, meta: &[SnapMeta], last_read: &[i32]) {
    let old = std::mem::take(&mut ir.snapmap);
    for (s, m) in ir.snaps.iter_mut().zip(meta) {
        let (start, len) = s.map;
        let at = ir.snapmap.len() as u32;
        for e in &old[start as usize..start as usize + usize::from(len)] {
            if e.flags & SNAP_FUNC != 0 || last_read[usize::from(e.slot)] >= m.step as i32 {
                ir.snapmap.push(*e);
            }
        }
        s.map = (at, (ir.snapmap.len() as u32 - at) as u16);
    }
}

/// F4 (`snapprune`): the pruning data of the root prototype `p` (`None`: nothing may be pruned for it). The mutants
/// `prune_live_temp`, `prune_local` and `prune_loop_carried` / `prune_after_call` build a deliberately wrong analysis.
/// Is one of the mutants that build a wrong pruning analysis active (the result is then never cached)?
pub fn prune_faulty() -> bool {
    mutants::active("prune_loop_carried")
        || mutants::active("prune_after_call")
        || mutants::active("prune_live_temp")
        || mutants::active("prune_local")
        || mutants::active("opencall_defs_low")
}

pub fn prune_info(
    p: &rn_core::func::Proto,
    locals: bool,
    opencall: bool,
) -> Option<std::sync::Arc<PruneInfo>> {
    let f = crate::live::Faults {
        open_call_defs: opencall,
        open_defs_low: mutants::active("opencall_defs_low"),
        no_backedges: mutants::active("prune_loop_carried"),
        open_empty: mutants::active("prune_after_call"),
        ignore_live: mutants::active("prune_live_temp"),
        ignore_locals: locals
            || mutants::active("prune_local")
            || mutants::active("prune_loop_carried"),
    };
    crate::live::prunable_with(p, f).map(|dead| std::sync::Arc::new(PruneInfo { dead }))
}

/// May the entry `e` (a value of type `ty`) be left out of snapshot `s`? [`PruneInfo::drops`], with mutant
/// `prune_collectable` (a table or string temporary is dropped too).
pub fn may_drop(p: &PruneInfo, s: &Snap, e: &SnapEntry, ty: Ty, d: Option<&SnapLive>) -> bool {
    // Section 184AS (`snaplive`): the slot is dead in the frame it belongs to (a number, `nil` or a boolean: the entry goes)
    if let Some(d) = d {
        if e.flags == 0
            && s.top == 0
            && matches!(ty, Ty::Int | Ty::Num | Ty::Nil | Ty::False | Ty::True)
            && (d.dead(e.slot) || s.nframes != 0 && mutants::active("snaplive_all_dead"))
        {
            if !p.drops(s, e, ty) {
                LIVE_DROPS[usize::from(s.nframes != 0)].fetch_add(1, Relaxed);
            }
            return true;
        }
    }
    if mutants::active("prune_collectable") && matches!(ty, Ty::Tab | Ty::ShrStr | Ty::LngStr) {
        return s.nframes == 0
            && s.frame == 0
            && s.top == 0
            && e.flags == 0
            && p.dead
                .get(s.pc as usize)
                .is_some_and(|d| crate::live::has(d, u32::from(e.slot)));
    }
    p.drops(s, e, ty)
}

thread_local! {
    /// Section 111A-L (`prunenil`): the switch of [`nil_instead`] for the recording this thread closed last (set by the recorder before it
    /// prunes; the passes of that recording run on the same thread right after).
    static PRUNE_NIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// Section 184AS (`snaplive`): the mask of [`live_oracle`] for the recording this thread closed last (set with [`set_prune_nil`]).
    static PRUNE_LIVE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Section 184AS (`snaplive`): sets the mask of [`live_oracle`] for this thread.
pub fn set_prune_live(m: u32) {
    PRUNE_LIVE.with(|c| c.set(m));
}

/// Section 184AS (`snaplive`): the mask of [`live_oracle`] (bit 0: snapshots of the root frame, bit 1: snapshots with inlined frames).
pub fn prune_live() -> u32 {
    PRUNE_LIVE.with(std::cell::Cell::get)
}

/// Section 184AS (`snaplive`): the dead slots of snapshot `s` (its inlined frames `links`, the root prototype `root`) by the liveness of every frame at its
/// resume pc ([`SnapLive`]: the slots above the innermost frame are dead too); `None`: not analysed (the knob's bit for the snapshot's kind is off, an open
/// top, a frame the analysis cannot follow): the entries then stay under [`PruneInfo::drops`] only.
pub fn live_oracle(
    root: ProtoKey,
    s: &Snap,
    links: &[FrameLink],
    memo: &mut LiveMemo,
) -> Option<SnapLive> {
    let m = prune_live();
    if m & if s.nframes == 0 { 1 } else { 2 } == 0 || mutants::active("snaplive_never") {
        return None;
    }
    SnapLive::for_root(root, s, links, memo, 0)
}

/// Section 111A-L (`prunenil`): sets the switch of [`nil_instead`] for this thread.
pub fn set_prune_nil(on: bool) {
    PRUNE_NIL.with(|c| c.set(on));
}

/// Section 111A-L (`prunenil`): is the switch of [`nil_instead`] on?
pub fn prune_nil() -> bool {
    PRUNE_NIL.with(std::cell::Cell::get)
}

/// Section 111A-L (`prunenil`): is `e` a dead temporary holding a collectable value (the entry [`PruneInfo::drops`] would leave out if it
/// held a number)? The exit then restores nil: nothing reads the slot (the same liveness proof), and unlike a dropped entry the stack
/// keeps no stale pointer for the collector. (MUTANT `prunenil_never`: no entry qualifies.)
pub fn nil_instead(p: &PruneInfo, s: &Snap, e: &SnapEntry, ty: Ty, d: Option<&SnapLive>) -> bool {
    prune_nil()
        && !mutants::active("prunenil_never")
        && matches!(
            ty,
            Ty::Tab | Ty::ShrStr | Ty::LngStr | Ty::Lcf | Ty::Ccl | Ty::Udata | Ty::Thread
        )
        && e.flags == 0
        && s.top == 0
        && {
            let old = s.nframes == 0
                && s.frame == 0
                && p.dead
                    .get(s.pc as usize)
                    .is_some_and(|d| crate::live::has(d, u32::from(e.slot)));
            let new = d.is_some_and(|d| {
                d.dead(e.slot) || s.nframes != 0 && mutants::active("snaplive_nil_all")
            });
            if new && !old {
                LIVE_DROPS[2 + usize::from(s.nframes != 0)].fetch_add(1, Relaxed);
            }
            old || new
        }
}

/// [`may_drop`] over a whole map: section 108.1's kind entry ([`SNAP_NKIND`]) goes with the entry it follows. `nil`: the nil constant of
/// the IR the entries belong to: a dead collectable temporary is renamed to it ([`nil_instead`]).
pub fn prune_entries(
    p: &PruneInfo,
    s: &Snap,
    ents: &mut Vec<SnapEntry>,
    ty: impl Fn(Ref) -> Ty,
    nil: Option<Ref>,
    d: Option<&SnapLive>,
) {
    let mut keep_prev = true;
    ents.retain_mut(|e| {
        if e.flags & SNAP_NKIND != 0 {
            return keep_prev;
        }
        let t = ty(e.r);
        keep_prev = !may_drop(p, s, e, t, d);
        if keep_prev {
            if let Some(n) = nil {
                if nil_instead(p, s, e, t, d) {
                    e.r = n;
                    super::ir::PRUNE_NILS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        keep_prev
    });
}

/// F4: leaves the dead numeric temporaries out of the maps of the snapshots of `ir` (see [`TraceIr::prune`]). The slots
/// an exit does not restore keep whatever the stack holds, which the liveness proof says nothing reads.
pub fn prune_snaps(ir: &mut TraceIr) {
    let root = ir.head.0;
    prune_snaps_ex(ir, false, root)
}

/// [`prune_snaps`]; `inplace` (section 111B-R, `cspeed` lever `RPOOL`): the kept entries are moved down inside `ir.snapmap` (the windows are
/// in map order, back to back or with gaps, never overlapping: an entry never moves up) instead of being copied into a second map.
pub fn prune_snaps_ex(ir: &mut TraceIr, inplace: bool, root: ProtoKey) {
    let Some(p) = ir.prune.clone() else {
        return;
    };
    // section 111A-L (`prunenil`): the nil constant the dead collectable temporaries are renamed to (both paths; section 111-I)
    let nil = prune_nil().then(|| ir.konst(KVal::Pri(Ty::Nil)));
    // section 184AS (`snaplive`): the frame liveness of the snapshots (the links of snapshot `k` start at `fr_off`)
    let live_on = prune_live() != 0 && ir.segs.is_empty();
    let mut memo = LiveMemo::default();
    let mut fr_off = 0usize;
    if inplace && !mutants::active("prune_collectable") && snaps_ordered(ir) {
        let mut w = 0usize;
        for k in 0..ir.snaps.len() {
            let s = ir.snaps[k];
            let (start, len) = s.map;
            let (start, len) = (start as usize, usize::from(len));
            let at = w;
            let oracle = if live_on && len != 0 {
                let links = &ir.frames[fr_off.min(ir.frames.len())..];
                let links = &links[..usize::from(s.nframes).min(links.len())];
                live_oracle(root, &s, links, &mut memo)
            } else {
                None
            };
            fr_off += usize::from(s.nframes);
            if oracle.is_none()
                && (s.nframes != 0
                    || s.frame != 0
                    || s.top != 0
                    || p.dead.get(s.pc as usize).is_none_or(crate::live::is_empty)
                    || mutants::active("pruneq_copy_all"))
            {
                if at != start {
                    ir.snapmap.copy_within(start..start + len, at);
                }
                w += len;
            } else {
                for j in start..start + len {
                    let mut e = ir.snapmap[j];
                    let t = ir.ty_of(e.r);
                    if !may_drop(&p, &s, &e, t, oracle.as_ref()) {
                        if let Some(n) = nil.filter(|_| nil_instead(&p, &s, &e, t, oracle.as_ref()))
                        {
                            super::ir::PRUNE_NILS
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            e.r = n;
                        }
                        ir.snapmap[w] = e;
                        w += 1;
                    }
                }
            }
            ir.snaps[k].map = (at as u32, (w - at) as u16);
        }
        ir.snapmap.truncate(w);
        return;
    }
    let mut new_map: Vec<SnapEntry> = Vec::with_capacity(ir.snapmap.len());
    let mut wins: Vec<(u32, u16)> = Vec::with_capacity(ir.snaps.len());
    // section 76.9 (`PRUNEQ`): a snapshot that nothing of it may drop (inlined frames, an open top, a frame, or no dead set at its pc) is copied
    // whole, without the per-entry test and type lookup
    let quick = !mutants::active("prune_collectable");
    for s in &ir.snaps {
        let (start, len) = s.map;
        let at = new_map.len() as u32;
        let ents = &ir.snapmap[start as usize..start as usize + usize::from(len)];
        let oracle = if live_on && len != 0 {
            let links = &ir.frames[fr_off.min(ir.frames.len())..];
            let links = &links[..usize::from(s.nframes).min(links.len())];
            live_oracle(root, s, links, &mut memo)
        } else {
            None
        };
        fr_off += usize::from(s.nframes);
        if quick
            && oracle.is_none()
            && (s.nframes != 0
                || s.frame != 0
                || s.top != 0
                || p.dead.get(s.pc as usize).is_none_or(crate::live::is_empty)
                || mutants::active("pruneq_copy_all"))
        {
            new_map.extend_from_slice(ents);
            wins.push((at, len));
            continue;
        }
        for e in ents {
            let t = ir.ty_of(e.r);
            if !may_drop(&p, s, e, t, oracle.as_ref()) {
                match nil {
                    Some(n) if nil_instead(&p, s, e, t, oracle.as_ref()) => {
                        super::ir::PRUNE_NILS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        new_map.push(SnapEntry { r: n, ..*e });
                    }
                    _ => new_map.push(*e),
                }
            }
        }
        wins.push((at, (new_map.len() as u32 - at) as u16));
    }
    ir.snapmap = new_map;
    for (s, w) in ir.snaps.iter_mut().zip(wins) {
        s.map = w;
    }
}

/// Section 111B-R: are the map windows of the snapshots of `ir` in map order without overlap (what the recorder builds: every snapshot appends
/// its window)? The in-place prunes need it.
pub fn snaps_ordered(ir: &TraceIr) -> bool {
    let mut end = 0u32;
    ir.snaps.iter().all(|s| {
        let ok = s.map.0 >= end;
        end = s.map.0 + u32::from(s.map.1);
        ok
    }) && end as usize <= ir.snapmap.len()
}

/// An inlined frame as the recorder knows it when it takes a snapshot (5.5): what [`FrameLink`] stores plus the ref of
/// the closure in the function slot (the `FUNC` entry of the map).
#[derive(Clone, Copy, Debug)]
pub struct FrameRec {
    /// The callee's prototype.
    pub proto: ProtoKey,
    /// Root-relative slot of the callee's function slot.
    pub func_slot: u16,
    /// The caller's `CALL` pc (the caller resumes at `call_pc + 1`).
    pub call_pc: u32,
    /// Results the call wants (`C - 1`).
    pub nresults: i16,
    /// The closure value in the function slot.
    pub closure: Ref,
    /// F4: the frame was entered by a `TAILCALL`.
    pub tail: bool,
    /// P-E: see [`FrameLink::nextra`].
    pub nextra: i32,
    /// N3: see [`FrameLink::mm`].
    pub mm: bool,
}

/// Appends a snapshot of the current state (before the instruction at `pc`, in the frame at depth `frames.len()`)
/// and returns its index. `frames` are the inlined frames `1..=d`, outermost first: the snapshot gets `frame =
/// nframes = d`, a `SNAP_FUNC` entry for every function slot (always present, even when the stack still holds the
/// closure: the restore needs the frame's `func`), and its `FrameLink`s are **appended** to `ir.frames` (see
/// [`frame_links`]). Mutant `snap_drop_last` omits the last map entry of the slot map (before the `FUNC` entries
/// are merged). `top` is [`Snap::top`] (`0`: none).
pub fn take(
    ir: &mut TraceIr,
    sm: &SlotMap,
    pc: u32,
    land: Land,
    frames: &[FrameRec],
    top: u16,
) -> u32 {
    let pt = super::phase::p0();
    let r = take0(ir, sm, pc, land, frames, top);
    super::phase::p1(49, pt);
    r
}

fn take0(
    ir: &mut TraceIr,
    sm: &SlotMap,
    pc: u32,
    land: Land,
    frames: &[FrameRec],
    top: u16,
) -> u32 {
    // (section 43.2, T2b: the map is built in place at the end of `ir.snapmap`, which is what `TraceIr::snapshot` appends it to)
    assert!(ir.snaps.len() < MAX_SNAPS, "TooLong");
    let start = ir.snapmap.len();
    sm.entries_into(&mut ir.snapmap);
    if mutants::active("snap_drop_last") && ir.snapmap.len() > start {
        ir.snapmap.pop();
    }
    for f in frames {
        let e = SnapEntry {
            slot: f.func_slot,
            r: f.closure,
            flags: SNAP_FUNC,
        };
        match ir.snapmap[start..].binary_search_by_key(&f.func_slot, |x| x.slot) {
            Ok(i) => ir.snapmap[start + i] = e,
            Err(i) => ir.snapmap.insert(start + i, e),
        }
    }
    ir.frames.extend(frames.iter().map(|f| FrameLink {
        proto: f.proto,
        func_slot: f.func_slot,
        call_pc: f.call_pc,
        nresults: f.nresults,
        tail: f.tail,
        nextra: f.nextra,
        mm: f.mm,
    }));
    ir.snapshot_built(
        Snap {
            pc,
            frame: frames.len() as u8,
            map: (0, 0),
            nframes: frames.len() as u8,
            refund: 0,
            land,
            count: 0,
            top,
            seg: 0,
        },
        start,
    )
}

/// The inlined frames of snapshot `s`, outermost first (link `k` is the frame at depth `k + 1`). Convention: the
/// snapshots store their links back to back in snapshot order, so the links of `s` start after those of all earlier
/// snapshots (`Snap` has no offset field).
pub fn frame_links(ir: &TraceIr, s: u32) -> &[FrameLink] {
    let off: usize = ir.snaps[..s as usize]
        .iter()
        .map(|x| usize::from(x.nframes))
        .sum();
    &ir.frames[off..off + usize::from(ir.snaps[s as usize].nframes)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lower::{lower, LowerCfg};

    /// `for k, v in next, t do end` followed by a return: `TFORPREP` costs itself + `TFORCALL` + `TFORLOOP`, a stepped
    /// `TFORCALL` itself + `TFORLOOP`, everything else 1 (and 0 for a `Dead` pc).
    #[test]
    fn generic_for_chains_are_counted() {
        let code: Vec<u32> = [
            Instruction::abx(OpCode::Tforprep, 0, 1).0, // 0: -> pc 2
            Instruction::abck(OpCode::Loadnil, 5, 0, 0, 0).0, // 1: body
            Instruction::abck(OpCode::Tforcall, 0, 0, 1, 0).0, // 2
            Instruction::abx(OpCode::Tforloop, 0, 3).0, // 3: -> pc 1
            Instruction::abck(OpCode::Return0, 0, 1, 0, 0).0, // 4
        ]
        .to_vec();
        let low = lower(
            &code,
            LowerCfg {
                code_addr: 0,
                interrupt_addr: 0,
                calls: None,
                consts: &[],
                t15_warmup: None,
            },
        )
        .expect("lowers");
        assert_eq!(step_cost(&low, &code, 0), 3);
        assert_eq!(step_cost(&low, &code, 1), 1);
        assert_eq!(step_cost(&low, &code, 2), 2);
    }

    #[test]
    fn entries_are_sparse_and_ordered() {
        let mut sm = SlotMap::new(4);
        let mut ir = TraceIr::default();
        let k = ir.kint(1);
        sm.loaded(1, REF_BIAS, Ty::Int);
        sm.def(1, REF_BIAS); // redefined to its own SLOAD: the stack already holds it
        sm.def(3, k);
        sm.def(0, k);
        let e = sm.entries();
        assert_eq!(e.iter().map(|e| e.slot).collect::<Vec<_>>(), vec![0, 3]);
        sm.def(1, k);
        assert_eq!(sm.entries().len(), 3);
    }

    #[test]
    fn unstable_reports_the_type_change() {
        let mut sm = SlotMap::new(2);
        let mut ir = TraceIr::default();
        let kf = ir.knum(1.0);
        sm.loaded(0, REF_BIAS, Ty::Int);
        ir.ins.push(Ins {
            op: TOp::Sload,
            t: Ty::Int,
            flags: 0,
            a: 0,
            b: 0,
            prev: NOREF,
            aux: 0,
        });
        assert_eq!(sm.unstable(&ir), None);
        sm.def(0, kf);
        assert_eq!(sm.unstable(&ir), Some((0, Ty::Int, Ty::Num)));
    }

    /// T2 (docs/JIT_TRACE.md section 39.3): `entries` over the `wmask` bit set equals the scan over every slot it replaced, through definitions,
    /// redefinitions to the slot's own `SLOAD`, cleared flags, growth across word boundaries and `clone_from` into maps of other sizes.
    #[test]
    fn entries_by_mask_equal_the_full_scan() {
        let scan = |sm: &SlotMap| -> Vec<SnapEntry> {
            (0..sm.cur.len())
                .filter(|&s| sm.written[s] && sm.cur[s] != NOREF && sm.cur[s] != sm.sload[s])
                .map(|s| SnapEntry {
                    slot: s as u16,
                    r: sm.cur[s],
                    flags: 0,
                })
                .collect()
        };
        let mut sm = SlotMap::new(3);
        let mut other = SlotMap::new(200);
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for step in 0..4000u32 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let n = sm.len();
            let slot = (x % (n as u64 + 3)) as usize;
            match (x >> 20) % 7 {
                0 => sm.grow(n + 1 + (x >> 30) as usize % 70),
                1 if slot < n => sm.loaded(slot, REF_BIAS + slot as Ref, Ty::Int),
                2 if slot < n => sm.def(slot, REF_BIAS + slot as Ref), // its own SLOAD's ref
                3 if slot < n => sm.set_written(slot, false),
                _ if slot < n => sm.def(slot, 1 + (x >> 40) as Ref % 50),
                _ => {}
            }
            assert_eq!(sm.entries(), scan(&sm), "step {step}");
            if step % 97 == 0 {
                other.clone_from(&sm);
                assert_eq!(other.entries(), scan(&sm));
                assert_eq!(other.wmask, sm.wmask);
                assert_eq!(other.cur, sm.cur);
            }
        }
        assert!(sm.len() > 128, "the map grew across several mask words");
    }

    /// Section 43.2 (T2b): [`take`] builds the map in place at the end of `ir.snapmap`; the result is the one of the earlier composition
    /// (`entries()`, the function-slot entries merged in slot order, [`TraceIr::snapshot`]), with frames, a replaced and an inserted function slot,
    /// and a map that starts after earlier snapshots.
    #[test]
    fn take_builds_the_map_in_place() {
        let mut sm = SlotMap::new(12);
        let mut ir = TraceIr::default();
        for s in [1usize, 4, 5, 9] {
            let k = ir.knum(s as f64);
            sm.def(s, k);
        }
        let frames = [
            FrameRec {
                proto: ProtoKey(7),
                func_slot: 4, // replaces the written slot 4
                call_pc: 3,
                nresults: 1,
                closure: ir.knum(100.0),
                tail: false,
                nextra: 0,
                mm: false,
            },
            FrameRec {
                proto: ProtoKey(8),
                func_slot: 7, // inserted between 5 and 9
                call_pc: 6,
                nresults: -1,
                closure: ir.knum(101.0),
                tail: true,
                nextra: 2,
                mm: false,
            },
        ];
        for (n, fr) in [(0usize, &frames[..0]), (1, &frames[..]), (2, &frames[..1])] {
            let before = ir.snapmap.len();
            let mut want = sm.entries();
            for f in fr {
                let e = SnapEntry {
                    slot: f.func_slot,
                    r: f.closure,
                    flags: SNAP_FUNC,
                };
                match want.binary_search_by_key(&f.func_slot, |x| x.slot) {
                    Ok(i) => want[i] = e,
                    Err(i) => want.insert(i, e),
                }
            }
            let s = take(&mut ir, &sm, 11 + n as u32, Land::Pre, fr, 3);
            assert_eq!(ir.snap_entries(s), &want[..], "case {n}");
            assert_eq!(ir.snaps[s as usize].map.0 as usize, before);
            assert_eq!(ir.snapmap.len(), before + want.len());
            assert_eq!(usize::from(ir.snaps[s as usize].nframes), fr.len());
        }
    }
}
