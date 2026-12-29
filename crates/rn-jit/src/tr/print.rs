//! Textual dump of a trace (the `RUSTYNAIL_JIT_VERBOSE` / golden-test format of the recorder tests, 9.1).
//!
//! One instruction per line: `NNNN  FLAGS OP     TYPE  operands  [aux]`. Instruction refs print as `%N` (the index),
//! constants as `#value`, raw operands (a slot number, a budget charge, a table field) as plain numbers. Flags column:
//! `>` guard, `+` PHI, `^` loop invariant. Snapshots follow the instructions.

use super::ir::*;
use std::fmt::Write;

/// A constant ref as text.
pub fn kstr(k: KVal) -> String {
    match k {
        KVal::Int(i) => format!("#{i}"),
        KVal::Num(b) => {
            let f = f64::from_bits(b);
            if f.is_nan() {
                format!("#nan:{b:016x}")
            } else {
                format!("#{f:?}")
            }
        }
        KVal::Pri(t) => format!("#{}", t.name()),
        KVal::Ptr(a, kind) => format!("#{kind:?}:{a:#x}"),
    }
}

fn rstr(ir: &TraceIr, r: Ref) -> String {
    if r == NOREF {
        "-".to_string()
    } else if r < REF_BIAS {
        match ir.k.get(usize::from(r) - 1) {
            Some(&k) => kstr(k),
            None => format!("#?{r}"),
        }
    } else {
        format!("%{}", r - REF_BIAS)
    }
}

/// Dumps `ir` (see the module documentation).
pub fn dump(ir: &TraceIr) -> String {
    let mut s = String::new();
    for (n, i) in ir.ins.iter().enumerate() {
        let flags = format!(
            "{}{}{}",
            if i.flags & F_GUARD != 0 { '>' } else { ' ' },
            if i.flags & F_PHI != 0 { '+' } else { ' ' },
            if i.flags & F_LOOPINV != 0 { '^' } else { ' ' }
        );
        let (ra, rb) = i.op.ref_operands();
        let a = if ra { rstr(ir, i.a) } else { i.a.to_string() };
        let b = if rb { rstr(ir, i.b) } else { i.b.to_string() };
        let _ = write!(s, "{n:04} {flags} {:<6} {:<5}", i.op.name(), i.t.name());
        match i.op {
            TOp::Loop => {}
            TOp::Poll => {}
            TOp::Tvirt => {
                let _ = write!(s, " {}", i.aux);
            }
            TOp::Xload => {
                let _ = write!(s, " rp{}", i.a);
            }
            TOp::Sstore => {
                let _ = write!(s, " slot{} <- {a}", i.aux);
            }
            TOp::Budget => {
                let _ = write!(s, " {a}");
            }
            TOp::Sload => {
                let _ = write!(s, " slot{a}");
            }
            _ => {
                if i.a != NOREF || ra {
                    let _ = write!(s, " {a}");
                }
                if i.b != NOREF || rb {
                    let _ = write!(s, " {b}");
                }
            }
        }
        if i.flags & F_GUARD != 0 {
            let _ = write!(s, "  S{}", aux_snap(i.aux));
            if i.op == TOp::Hrefv {
                let b = aux_bits(i.aux);
                if b & HREF_DYN != 0 {
                    s.push_str(" dyn");
                } else {
                    let _ = write!(
                        s,
                        " lsize={}{}",
                        b & 0xFF,
                        if b & HREF_INT != 0 {
                            " int"
                        } else if b & HREF_OBJ != 0 {
                            " obj"
                        } else {
                            ""
                        }
                    );
                }
                if b & HREF_ABS != 0 {
                    s.push_str(" abs");
                }
            } else if i.op == TOp::Hrefk {
                // F1: the bits are the recorded index of the node in the node vector
                let _ = write!(
                    s,
                    " node={}{}",
                    hrefk_idx(aux_bits(i.aux)),
                    if aux_bits(i.aux) & HREFK_COVERED != 0 {
                        " covered"
                    } else {
                        ""
                    }
                );
            } else if i.op == TOp::Hshape {
                let _ = write!(s, " lsize={}", aux_bits(i.aux));
            } else if i.op == TOp::Hmiss {
                let (ix, d) = hmiss_unpack(aux_bits(i.aux));
                let _ = write!(s, " node={ix} next={d}");
            } else if aux_bits(i.aux) != 0 {
                let _ = write!(s, " bits={:#x}", aux_bits(i.aux));
            }
        } else if i.op == TOp::Hrefv {
            // DYNMASK: the non-guard (nil-miss) form
            let b = aux_bits(i.aux);
            let _ = write!(s, "  dyn{}", if b & HREF_NIL != 0 { " nil" } else { "" });
        } else if let Some(v) = i.third() {
            let _ = write!(s, " {}", rstr(ir, v));
        } else if i.aux != 0 {
            let _ = write!(s, "  aux={}", i.aux);
        }
        while s.ends_with(' ') {
            s.pop();
        }
        s.push('\n');
    }
    // P7: after the loop pass ran on this thread (the pipeline driver, the P7 tests) the dump of a peeled trace says
    // so: `^` marks pre-roll instructions the body reuses (hoisted), `+` loop-carried refs. Plain IR (the P0 / P2
    // goldens, recorder dumps) never gets the line: the note is empty on threads that did not run the pass.
    let note = super::opt_loop::last_note();
    if let (Some((pre, phis, body)), false) = (super::opt_loop::shape(ir), note.is_empty()) {
        let _ = writeln!(
            s,
            "; loop: {pre} pre-roll, {phis} phis, {body} body; {note}"
        );
    }
    for (n, sn) in ir.snaps.iter().enumerate() {
        let _ = write!(s, "S{n} pc={} frame={}", sn.pc, sn.frame);
        if sn.seg != 0 {
            let _ = write!(s, " seg={}", sn.seg);
        }
        if sn.refund != 0 {
            let _ = write!(s, " refund={}", sn.refund);
        }
        s.push_str(" [");
        for (j, e) in ir.snap_entries(n as u32).iter().enumerate() {
            if j > 0 {
                s.push(' ');
            }
            if e.flags & SNAP_SUNK != 0 {
                let _ = write!(s, "{}=SUNK{}", e.slot, rstr(ir, e.r));
            } else if e.flags & SNAP_SALIAS != 0 {
                let _ = write!(s, "{}=ALIAS{}", e.slot, rstr(ir, e.r));
            } else if e.flags & SNAP_SFKEY != 0 {
                let _ = write!(s, ".{}", rstr(ir, e.r));
            } else if e.flags & SNAP_SMT != 0 {
                let _ = write!(s, ".MT={}", rstr(ir, e.r));
            } else if e.flags & SNAP_SFVAL != 0 {
                let _ = write!(s, "={}", rstr(ir, e.r));
            } else {
                let _ = write!(s, "{}={}", e.slot, rstr(ir, e.r));
            }
        }
        s.push_str("]\n");
    }
    s
}

/// The `trace-<n>.txt` file of `RUSTYNAIL_JIT_DUMP=dir` (P6): a header with the trace number and its code block, then
/// the pipeline's text (recorded path, IR before/after each pass, snapshots, register allocation, micro-ops).
pub fn trace_file(no: u32, block: usize, entry: usize, text: &str) -> String {
    format!("trace {no}\nblock {block:#x} entry {entry:#x}\n{text}\n")
}

/// The summary printed when a state closes under `RUSTYNAIL_JIT_VERBOSE=1` (9.10): recordings, aborts by reason,
/// entries, flushes. `entered` is the sum of the heads' successful-entry counters.
#[cfg(feature = "trace")]
pub fn stats_report(s: &super::cache::TrStats, entered: u64, warnings: &[String]) -> String {
    let mut o = String::new();
    for w in warnings {
        let _ = writeln!(o, "[trace] warning: {w}");
    }
    // BUNDLE-1 (6): function-entry heads that only probe for a native self-call (`FnShort`) and starts the recorder refused are
    // not recordings of a loop or call path: counted apart, so that `recorded` says how many real recordings ran
    let fn_short = s.aborted.get("FnShort").copied().unwrap_or(0);
    let start_refused = s.aborted.get("StartRefused").copied().unwrap_or(0);
    let probes = fn_short + start_refused;
    let _ = writeln!(
        o,
        "[trace] recorded {} installed {} entered {} flushes {} rerecord {} blacklisted {} refused {} deferred {} ineffective {} probes {} (fn-short {} start-refused {})",
        s.started.saturating_sub(probes),
        s.installed,
        entered,
        s.flushes,
        s.rerec,
        s.blacklisted,
        s.refused,
        s.deferred,
        s.ineffective,
        probes,
        fn_short,
        start_refused
    );
    let _ = writeln!(
        o,
        "[trace] hot exits: type-guard {} other {}; tracemove {}",
        s.exit_type_hot, s.exit_other_hot, s.moves
    );
    for (reason, n) in &s.aborted {
        let _ = writeln!(o, "[trace] aborted {reason}: {n}");
    }
    let _ = writeln!(o, "{}", super::phase::report());
    let _ = writeln!(o, "{}", super::sink::report());
    #[cfg(feature = "jit-knobs")]
    if super::sink::diag::on() {
        let _ = write!(o, "{}", super::sink::diag::report());
    }
    let _ = writeln!(
        o,
        "[trace] presize: groups {}",
        super::presize::GROUPS.load(std::sync::atomic::Ordering::Relaxed)
    );
    if s.unroll_installed + s.unroll_demoted + s.idfold_traces + s.idfold_ustore > 0 {
        let _ = writeln!(
            o,
            "[trace] unroll: installed {} demoted {} flushed {}; idfold: traces {} ustore {} banned {}",
            s.unroll_installed,
            s.unroll_demoted,
            s.unroll_flushed,
            s.idfold_traces,
            s.idfold_ustore,
            s.idfold_banned
        );
    }
    if s.midfold_traces + s.midfold_refused > 0 {
        let _ = writeln!(
            o,
            "[trace] midfold: traces {} refused {} banned {}",
            s.midfold_traces, s.midfold_refused, s.midfold_banned
        );
    }
    if s.lazy_side_region > 0 || s.lazy_foreign > 0 {
        let _ = writeln!(
            o,
            "[trace] lazy side regions: {} started, {} refused",
            s.lazy_side_region, s.lazy_foreign
        );
    }
    if s.lazydec_off > 0 {
        let _ = writeln!(o, "[trace] lazydec: decided eager {}", s.lazydec_off);
    }
    if s.lazyloop_on > 0 {
        let _ = writeln!(o, "[trace] lazyloop: lazy-aware {}", s.lazyloop_on);
    }
    if s.dlink_attached + s.dlink_unlinked > 0 {
        let _ = writeln!(
            o,
            "[trace] dlink: attached {} unlinked {}",
            s.dlink_attached, s.dlink_unlinked
        );
    }
    let dj = super::cache::dj_counts();
    if dj.iter().sum::<u64>() > 0 {
        let _ = writeln!(
            o,
            "[trace] dj: link sites patched {} written back by a head {} by a flush {}",
            dj[0], dj[1], dj[2]
        );
    }
    if s.ret_late + s.ret_start_sides > 0 {
        let _ = writeln!(
            o,
            "[trace] t4: late returns {} start sides {}",
            s.ret_late, s.ret_start_sides
        );
    }
    if s.inner_heads + s.inner_woken + s.inner_links + s.inner_rets > 0 {
        let _ = writeln!(
            o,
            "[trace] innerlink: links {} rets {} linked heads {} exits woken {}",
            s.inner_links, s.inner_rets, s.inner_heads, s.inner_woken
        );
    }
    if s.eflazy_slots > 0 {
        let _ = writeln!(
            o,
            "[trace] eflazy: entry-check slots moved to their first use {}",
            s.eflazy_slots
        );
    }
    if s.efkept > 0 {
        let _ = writeln!(o, "[trace] efkeep: entry-failure flushes kept {}", s.efkept);
    }
    if s.stitch_use.iter().any(|&c| c > 0) {
        let u = &s.stitch_use;
        let _ = writeln!(
            o,
            "[trace] stitch: cont roots {} side stitches {} gmatch ends {} pops {} tprep links {} outer links {} tailf0 {} tailnat0 {}",
            u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7]
        );
    }
    if s.ci_repaired > 0 {
        let _ = writeln!(
            o,
            "[trace] cispare: entry failures repaired {}",
            s.ci_repaired
        );
    }
    if s.ci_root_repaired > 0 {
        let _ = writeln!(
            o,
            "[trace] cispare: root entries repaired in place {}",
            s.ci_root_repaired
        );
    }
    if s.rec_ci_added > 0 {
        let _ = writeln!(
            o,
            "[trace] recci: native entries repaired in place {}",
            s.rec_ci_added
        );
    }
    if s.dom_flushes > 0 {
        let _ = writeln!(o, "[trace] domtop: roots re-recorded {}", s.dom_flushes);
    }
    if s.snap_overflows > 0 || s.snap_refused > 0 || s.snap_shrunk > 0 || s.side_deferred > 0 {
        let _ = writeln!(
            o,
            "[trace] 160R: snapshot overflows {} refused {} shrunk {} deferred {}",
            s.snap_overflows, s.snap_refused, s.snap_shrunk, s.side_deferred
        );
    }
    if s.doomed_cont > 0 || s.doomed_side > 0 || s.doomed_fn > 0 {
        let _ = writeln!(
            o,
            "[trace] 169AC: continuation starts refused {} halved side budgets {} FnShort samples predicted {}",
            s.doomed_cont, s.doomed_side, s.doomed_fn
        );
    }
    if s.side_replaced > 0 {
        let _ = writeln!(
            o,
            "[trace] sidereplace: poor side traces replaced {}",
            s.side_replaced
        );
    }
    if s.chain_flushes > 0 || s.chain_checks > 0 {
        let _ = writeln!(
            o,
            "[trace] chainre: callee chains re-ordered {} (checks {})",
            s.chain_flushes, s.chain_checks
        );
    }
    if s.chain_deep > 0 {
        let _ = writeln!(
            o,
            "[trace] chaindepth: callee-guard exits that got no further link {}",
            s.chain_deep
        );
    }
    if s.fam_dispatch > 0 || s.fam_started > 0 || s.fam_on > 0 {
        let _ = writeln!(
            o,
            "[trace] pfam: families on {} dispatch misses {} member recordings {} refused (full) {}",
            s.fam_on, s.fam_dispatch, s.fam_started, s.fam_full
        );
    }
    if s.ncallee_heads > 0 {
        let _ = writeln!(
            o,
            "[trace] ncallee: heads re-recorded without entry callee guards {}",
            s.ncallee_heads
        );
    }
    if s.c_entered > 0 {
        let _ = writeln!(
            o,
            "[trace] centry: registered {} light {} entries {}",
            s.c_entered, s.c_light, s.c_enters
        );
    }
    if s.fn_promoted > 0 {
        let _ = writeln!(
            o,
            "[trace] fnpromo: function heads promoted {}",
            s.fn_promoted
        );
    }
    {
        use std::sync::atomic::Ordering::Relaxed;
        let (ids, fills, dem, miss) = (
            super::shape::IDS_MADE.load(Relaxed),
            super::shape::FILLS.load(Relaxed),
            super::shape::DEMOTED.load(Relaxed),
            super::shape::MISSES.load(Relaxed),
        );
        if ids + fills + dem > 0 {
            let _ = writeln!(
                o,
                "[trace] shape: layout ids made {ids} filled by the handler {fills} families demoted {dem} shape-guard exits {miss}"
            );
        }
    }
    if s.inner_retried > 0 {
        let _ = writeln!(o, "[trace] innerretry: rounds started {}", s.inner_retried);
    }
    {
        use std::sync::atomic::Ordering::Relaxed;
        let (h, k) = (
            super::asm::BH_HOISTED.load(Relaxed),
            super::asm::BH_KEPT.load(Relaxed),
        );
        let (sd, hb) = (
            super::sink::DEAD_GROUPS.load(Relaxed),
            super::opt_loop::HDRBAR_TRACES.load(Relaxed),
        );
        if sd > 0 {
            let _ = writeln!(
                o,
                "[trace] sinkdead: sunk tables left unbuilt at dead slots {sd}"
            );
        }
        if hb > 0 {
            let _ = writeln!(o, "[trace] hdrbar: traces optimised across barriers {hb}");
        }
        let td = super::opt_loop::TBAR_DEDUPED.load(Relaxed);
        if td > 0 {
            let _ = writeln!(o, "[trace] tbardedupe: repeated barriers dropped {td}");
        }
        let hd = super::opt_loop::HDRBAR_DECLINED.load(Relaxed);
        if hd > 0 {
            // (section 131B.2: the declines decided before the peel was built, `hdrbar` bit 4)
            let hp = super::opt_loop::HDRBAR_PREDICTED.load(Relaxed);
            let hr = super::opt_loop::HDRBAR_REMEMBERED.load(Relaxed);
            let _ = writeln!(
                o,
                "[trace] hdrbar: peels across barriers declined {hd} (not built {hp} remembered {hr})"
            );
        }
        let sp = super::opt_loop::SINKPHI_TABLES.load(Relaxed);
        if sp > 0 {
            let _ = writeln!(o, "[trace] sinkphi: loop-carried tables sunk {sp}");
        }
        let ms = super::exit::MAT_STAMPED.load(Relaxed);
        if ms > 0 {
            let _ = writeln!(o, "[trace] mattpl: sunk tables rebuilt from templates {ms}");
        }
        let ti = super::asm::TNEW_INLINE.load(Relaxed);
        if ti > 0 {
            let _ = writeln!(o, "[trace] tnewfast: inline allocations assembled {ti}");
        }
        let (fl, fc) = (
            super::ir::FARR_LOADS.load(Relaxed),
            super::ir::FARR_CHKS.load(Relaxed),
        );
        if fl > 0 {
            let _ = writeln!(o, "[trace] farr: float-array loads {fl} guards {fc}");
        }
        let (sf, pn) = (
            super::ir::STREQ_FUSED.load(Relaxed),
            super::ir::PRUNE_NILS.load(Relaxed),
        );
        if sf > 0 || pn > 0 {
            let _ = writeln!(
                o,
                "[trace] lib111: streq fused {sf} dead collectable temporaries as nil {pn}"
            );
        }
        let ld: Vec<u64> = super::ir::LIVE_DROPS
            .iter()
            .map(|c| c.load(Relaxed))
            .collect();
        if ld.iter().any(|&n| n > 0) {
            let _ = writeln!(
                o,
                "[trace] snaplive: entries left out: numbers root {} frames {}, collectables as nil root {} frames {}, step snapshots cut {}",
                ld[0], ld[1], ld[2], ld[3], ld[4]
            );
        }
        let pa: Vec<u64> = super::opt_loop::PEEL_AB
            .iter()
            .map(|c| c.load(Relaxed))
            .collect();
        if pa.iter().any(|&n| n > 0) {
            let _ = writeln!(
                o,
                "[trace] peel retries: pre-rolls shared {} stopped early {} verified {} contradicted {} retried ok {}",
                pa[0], pa[1], pa[2], pa[3], pa[4]
            );
        }
        let bt = super::asm::BH_TBAR.load(Relaxed);
        if bt > 0 {
            let _ = writeln!(o, "[trace] bhtbar: loops with barrier calls admitted {bt}");
        }
        let cm = super::asm::CLOOP_MV.load(Relaxed);
        if cm > 0 {
            let _ = writeln!(
                o,
                "[trace] cloopmv: counted tails with back-edge moves {cm}"
            );
        }
        let (nl, no, ns, nd) = (
            super::record::NUMW_LOADS.with(|c| c.get()),
            super::record::NUMW_OPS.with(|c| c.get()),
            super::record::NUMW_STORES.with(|c| c.get()),
            super::record::NUMW_DEAD.with(|c| c.get()),
        );
        let (gp, gs, gr) = (
            super::exit::POLLGC_RESUMES.with(|c| c.get()),
            super::exit::SHAPE_RESUMES.with(|c| c.get()),
            super::exit::UVK_ROOTS.with(|c| c.get()),
        );
        if gp + gs + gr > 0 {
            let _ = writeln!(
                o,
                "[trace] gcfix: poll resumes {gp} shape resumes {gs} closure roots {gr}"
            );
        }
        // (section 131B.1, `retf` bits 13 / 14)
        let r131: Vec<u64> = super::record::RETF131_N.with(|c| c.iter().map(|x| x.get()).collect());
        if r131.iter().any(|&x| x > 0) {
            let _ = writeln!(
                o,
                "[trace] retf131: caller loop stops {} long continuations refused {}",
                r131[0], r131[1]
            );
        }
        let rx: Vec<u64> = super::record::RECX_N.with(|c| c.iter().map(|x| x.get()).collect());
        let (fr, ts) = (
            super::asm::RECX_FOREIGN.load(Relaxed),
            super::asm::TOPSTUB_N.load(Relaxed),
        );
        if rx.iter().any(|&x| x > 0) || fr + ts > 0 {
            let _ = writeln!(
                o,
                "[trace] recx: long returns {} tail stitches {} tail inlines {} nil fills {} entry tops {} foreign returns {} top stubs {}",
                rx[0], rx[1], rx[2], rx[3], rx[4], fr, ts
            );
        }
        let nsites = super::cache::NUMW_SITES.with(|c| c.get());
        if nl + no + ns + nd + nsites > 0 {
            let _ = writeln!(
                o,
                "[trace] numwiden: widened loads {nl} ops {no} stores {ns} dead slots dropped {nd} sites {nsites}"
            );
        }
        let dn = super::record::DYNPOL_NESTED.load(Relaxed);
        if dn > 0 {
            let _ = writeln!(o, "[trace] dynpol: nested-loop sites refused {dn}");
        }
        let g = super::record::GMTID_USED.load(Relaxed);
        if g > 0 {
            let _ = writeln!(o, "[trace] gmtid: identity-first getmetatable {g}");
        }
        if h + k > 0 {
            let _ = writeln!(o, "[trace] budhoist: loops hoisted {h} kept by bhmin {k}");
        }
    }
    {}
    {
        let (b, k) = (
            super::HEADADAPT_BUILT.load(std::sync::atomic::Ordering::Relaxed),
            super::HEADADAPT_SKIPPED.load(std::sync::atomic::Ordering::Relaxed),
        );
        if b + k > 0 || s.adapt_exps > 0 {
            let _ = writeln!(
                o,
                "[trace] headadapt: loops with variants {b} skipped {k}; experiments {} decided {} (alternative {}) given up {} too dear {}; cuts {} re-entered {}",
                s.adapt_exps, s.adapt_done, s.adapt_won, s.adapt_dry, s.adapt_dear, s.adapt_cuts, s.adapt_reent
            );
        }
    }
    if s.reroots > 0 || s.reroot_drops > 0 || s.reroot_held > 0 {
        let _ = writeln!(
            o,
            "[trace] reroot: roots {} drops {} given up {} kept {} reverted {} held {}",
            s.reroots,
            s.reroot_drops,
            s.reroot_gaveup,
            s.reroot_kept,
            s.reroot_reverts,
            s.reroot_held
        );
    }
    if rn_core::jit_hooks::tick_locks() > 0 {
        let _ = writeln!(
            o,
            "[trace] tickjit: jittered resets {}",
            rn_core::jit_hooks::tick_locks()
        );
    }
    if s.loopdebt > 0 {
        let _ = writeln!(
            o,
            "[trace] loopdebt: prototypes compiled by their loop debt {}",
            s.loopdebt
        );
    }
    if s.abpred_side > 0 || s.abpred_fn > 0 {
        let _ = writeln!(
            o,
            "[trace] abpred: side retries skipped {} leaf samples counted twice {}",
            s.abpred_side, s.abpred_fn
        );
    }
    if s.tlpred_side > 0 {
        let _ = writeln!(
            o,
            "[trace] tlpred: side recordings predicted TooLong {}",
            s.tlpred_side
        );
    }
    if s.sretry_starts > 0 {
        let _ = writeln!(o, "[trace] sretry: starts {}", s.sretry_starts);
    }
    if s.retried > 0 || s.ident_kept > 0 {
        let _ = writeln!(
            o,
            "[trace] second: heads given a second chance {} identical re-records installed {}",
            s.retried, s.ident_kept
        );
    }
    if s.la_blocked > 0 {
        let _ = writeln!(
            o,
            "[trace] loopany guard: fired {} family flushes {} pruned sides {} (self {})",
            s.la_blocked, s.la_family, s.la_pruned, s.la_self
        );
    }
    if s.black_handled > 0 {
        let _ = writeln!(
            o,
            "[trace] exit handler: blacklisted exits reported {}",
            s.black_handled
        );
    }
    if s.side_started > 0 {
        let _ = writeln!(
            o,
            "[trace] side traces: recorded {} installed {} failed {} preludes {} framed {}",
            s.side_started, s.side_installed, s.side_failed, s.side_preludes, s.side_framed
        );
        {
            // (section 154F: the census of side-trace entries; a rejection reason is counted once per side recording that started)
            let mut line = String::new();
            for (i, name) in super::cache::CENSUS_NAMES.iter().enumerate() {
                let n = super::cache::CENSUS[i].load(std::sync::atomic::Ordering::Relaxed);
                if n > 0 && (1..15).contains(&i) {
                    line += &format!(" {name}={n}");
                }
            }
            let g = |i: usize| super::cache::CENSUS[i].load(std::sync::atomic::Ordering::Relaxed);
            let _ = writeln!(
                o,
                "[trace] side-entry census: carry-stub {} carry-link {} stack-only {} | rejected by:{}",
                g(0),
                g(15),
                g(16),
                line
            );
        }
        for (reason, n) in &s.side_aborted {
            let _ = writeln!(o, "[trace] side aborted {reason}: {n}");
        }
        if s.resink_sides > 0 {
            let _ = writeln!(o, "[trace] resink: side traces {}", s.resink_sides);
        }
        if s.side_backoff > 0 {
            let _ = writeln!(o, "[trace] sideback: reports waited {}", s.side_backoff);
        }
        let (served, recycled, used) = rn_core::carena::stats();
        if served > 0 {
            let _ = writeln!(
                o,
                "[trace] carena: blocks {served} chunks used {used} recycled {recycled}"
            );
        }
        if s.heat_granted > 0 {
            let _ = writeln!(o, "[trace] heatside: granted {}", s.heat_granted);
        }
    }
    if s.restarts > 0 {
        let _ = writeln!(o, "[trace] restarts: {}", s.restarts);
    }
    if s.nest_installed > 0 || s.frame_links > 0 || s.stitches > 0 || s.side_frame_links > 0 {
        let _ = writeln!(
            o,
            "[trace] links: nest roots {} frame links {} stitches {} sidelinks {}",
            s.nest_installed, s.frame_links, s.stitches, s.side_frame_links
        );
    }
    if s.hk_fused > 0 {
        let _ = writeln!(
            o,
            "[trace] fused HREFK+HLOAD tag checks: {} (two exits: {})",
            s.hk_fused, s.hk_split
        );
    }
    if s.deep_sites > 0 || s.deep_recs > 0 {
        let _ = writeln!(
            o,
            "[trace] deep sites: {} deep recordings: {} probes dropped: {}",
            s.deep_sites, s.deep_recs, s.deep_probes
        );
    }
    {
        let (tb, ub) = (
            super::asm::BARRIER_CALLS[0].load(std::sync::atomic::Ordering::Relaxed),
            super::asm::BARRIER_CALLS[1].load(std::sync::atomic::Ordering::Relaxed),
        );
        if tb > 0 || ub > 0 {
            let _ = writeln!(o, "[trace] barrier helper calls: table {tb} upvalue {ub}");
        }
    }
    if s.rearm_arms > 0 || s.rearm_enters > 0 || s.rearm_misses > 0 {
        let _ = writeln!(
            o,
            "[trace] rearm: armed {} entered {} missed {} restored {} unclean {}/{}",
            s.rearm_arms,
            s.rearm_enters,
            s.rearm_misses,
            s.rearm_restored,
            s.rearm_unclean[0],
            s.rearm_unclean[1]
        );
    }
    if s.nest_rule > 0 || s.nest_rule_kept > 0 {
        let _ = writeln!(
            o,
            "[trace] nest rule: {} nests handed to J4, {} withheld (inlined calls)",
            s.nest_rule, s.nest_rule_kept
        );
    }
    o
}
