#!/usr/bin/env python3
"""Cost model of the trace compiler from the per-trace cost logs (docs/JIT_TRACE.md section 192BA).

  scripts/jit-costfit.py DIR_OR_CSV [DIR_OR_CSV ...] [--allow-repeats] [--allow-old] [--only=a,b,..]

Input: the CSVs written with RUSTYNAIL_JIT_COSTLOG (`scripts/jit-manifest.py run --costlog` writes one `<set>__<prog>.cost.csv` per
program); a directory means every `*.cost.csv` in it. The unit of the cost columns is in the `# costlog unit=` header (cycles, or instr with
RUSTYNAIL_JIT_PHASECTR=1). Prints, per program, the totals (traces by status, recorder and pipeline cost, share of the pipeline phases), then
over all given programs the fits  pipeline ~ intercept + a*ir_final + b*snapents + c*exits  (least squares over the INSTALLED traces; the
intercept is the fixed per-trace overhead, a the per-IR-instruction slope) and  rec ~ intercept + a*rec_steps, the cold/warm ratio of the
back end (needs `compilerep=K`), and the minor page faults per compile.

Section 194BC: rows recorded with `compilerep=K` (reps > 0) contain K re-runs of the back end INSIDE the pipeline timer (the 192BA data was
contaminated that way: the repeats were 93% of the "other" bucket and polluted every fit). Newer logs write `pipeline` without them
(`rep_tot` column); this script REFUSES to fit rows with reps > 0 (`--allow-repeats` overrides, with a loud warning, for the cold/warm study
only) and never counts the repeats in the totals. The cold/warm ratio is an UPPER BOUND on the cost of cold caches: the repeat replays an
identical branch history, so the branch predictors memorise it (the 2.7x of 192BA is mostly predictor memory, not cache misses).

Section 195BD: the manifest's hashing (fnv/nfnv/shape hash/line) used to run inside the timed windows (it made `install` look like 20-25% of the
pipeline when it is 2-4%). Now it runs after the windows and its cost is in the `man_tot` column (subtracted from `pipeline` and `install`). A log
whose `# flags manifest=1` trailer is present without that column, or with no flags trailer at all, is REFUSED (`--allow-old` for the old data).

The fits report standard errors; installed traces are fitted separately for root and side traces; then the cost per IR instruction is binned
by trace size (a rising cost/IR with size = a superlinear phase) and the share of the total cost per size bin is printed.

"Fraction of cost in traces that never ran" is NOT derived: the trace table keeps no per-trace entry counter that survives the run (the
head counters are cumulative over generations and the side entries are only exit counts of the parent), see section 192BA.
"""
import csv, glob, os, sys
import numpy as np

PH = ["front", "res_env", "ra", "exits_ph", "asm", "x86", "hash", "install"]


def load(path):
    unit, rows, tail = "cycles", [], []
    with open(path) as f:
        lines = [l for l in f.read().splitlines()]
    hdr = None
    for l in lines:
        if l.startswith("# costlog"):
            unit = l.split("unit=")[1].strip()
        elif l.startswith("#"):
            tail.append(l)
        elif hdr is None:
            hdr = l.split(",")
        else:
            v = l.split(",")
            if len(v) != len(hdr):
                continue
            r = dict(zip(hdr, v))
            for k in hdr:
                if k not in ("kind", "status"):
                    try:
                        r[k] = int(r[k])
                    except ValueError:
                        pass
            rows.append(r)
    return unit, rows, tail


def fit(X, y):
    A = np.column_stack([np.ones(len(y))] + X)
    coef, *_ = np.linalg.lstsq(A, y, rcond=None)
    pred = A @ coef
    ss = ((y - y.mean()) ** 2).sum()
    rss = ((y - pred) ** 2).sum()
    r2 = 1 - rss / ss if ss > 0 else float("nan")
    fit.se = np.full(len(coef), float("nan"))
    dof = len(y) - len(coef)
    if dof > 0:
        try:
            cov = np.linalg.inv(A.T @ A) * (rss / dof)
            fit.se = np.sqrt(np.diag(cov))
        except np.linalg.LinAlgError:
            pass
    return coef, r2


def fmt_fit(names, c, se, r2, n):
    t = [f"{c[0]:.0f}(+-{se[0]:.0f})"] + [f"{c[i + 1]:.1f}(+-{se[i + 1]:.1f})*{names[i]}" for i in range(len(names))]
    return " + ".join(t) + f"   (R2 {r2:.3f}, n {n})"


def bins_report(inst, label):
    edges = [0, 25, 50, 100, 200, 400, 800, 10**9]
    tot = sum(r["pipeline"] for r in inst)
    print(f"  cost per IR instruction by trace size ({label}; ir_final bins; cost/IR = sum(cost) / sum(ir)):")
    print(f"  {'bin':>9} {'n':>5} {'ir_mean':>7} {'pipe/ir':>8} {'front/ir':>8} {'ra/ir':>8} {'asm/ir':>8} {'inst/ir':>8} {'%traces':>7} {'%cost':>6}")
    for lo, hi in zip(edges, edges[1:]):
        sel = [r for r in inst if lo <= r["ir_final"] < hi]
        if not sel:
            continue
        ir = sum(r["ir_final"] for r in sel)
        f = lambda k: sum(r[k] for r in sel) / ir if ir else 0
        hi_s = "+" if hi >= 10**9 else f"-{hi - 1}"
        print(f"  {str(lo) + hi_s:>9} {len(sel):5} {ir / len(sel):7.0f} {f('pipeline'):8.1f} {f('front'):8.1f} {f('ra'):8.1f} {f('asm'):8.1f} {f('install'):8.1f} {100 * len(sel) / len(inst):7.1f} {100 * sum(r['pipeline'] for r in sel) / tot:6.1f}")


def loglog(inst, key):
    xs = [r["ir_final"] for r in inst if r["ir_final"] > 0 and r[key] > 0]
    ys = [r[key] for r in inst if r["ir_final"] > 0 and r[key] > 0]
    if len(xs) < 5:
        return float("nan")
    return np.polyfit(np.log(xs), np.log(ys), 1)[0]


def main():
    flags = [a for a in sys.argv[1:] if a.startswith("--")]
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    only = None
    for a in flags:
        if a.startswith("--only="):
            only = set(a[7:].split(","))
    allow = "--allow-repeats" in flags
    allow_old = "--allow-old" in flags
    if not args:
        print(__doc__)
        sys.exit(2)
    files = []
    for a in args:
        files += sorted(glob.glob(os.path.join(a, "*.cost.csv"))) if os.path.isdir(a) else [a]
    nm = lambda f: os.path.basename(f).replace(".cost.csv", "")
    if only:
        files = [f for f in files if nm(f) in only or nm(f).split("__")[-1] in only]
    allrows, unit = [], "cycles"
    nrep = 0
    shares = []
    print(f"{'program':34} {'inst':>5} {'fail':>4} {'abrt':>5} {'rec':>10} {'pipeline':>10} {'rec%':>5}  phases (% of pipeline): " + " ".join(PH) + " other")
    for f in files:
        unit, rows, tail = load(f)
        name = nm(f)
        flags = dict(kv.split("=") for l in tail if l.startswith("# flags") for kv in l.split()[2:])
        if not flags and not allow_old:
            print(f"REFUSING {name}: no `# flags manifest=.. compilerep=..` trailer (an old log, or a run that did not end normally): its manifest state is unknown; "
                  "pass --allow-old only for the superseded 192BA/194BC data (section 195BD).", file=sys.stderr)
            sys.exit(1)
        if flags.get("manifest") == "1" and not (rows and "man_tot" in rows[0]):
            print(f"REFUSING {name}: recorded with the manifest on and no man_tot column: the manifest's hashing ran inside the timed install/pipeline windows "
                  "(about 43-72K instructions per trace; section 195BD). Re-collect with the costlog only.", file=sys.stderr)
            sys.exit(1)
        nrep += sum(1 for r in rows if r.get("reps", 0) > 0)
        if rows and "rep_tot" not in rows[0] and any(r.get("reps", 0) > 0 for r in rows):
            print(f"WARNING {name}: an OLD log (no rep_tot column) with compilerep repeats: its pipeline/other columns include the repeats", file=sys.stderr)
        inst = [r for r in rows if r["status"] == "inst"]
        fail = [r for r in rows if r["status"].startswith("fail")]
        ab = [r for r in rows if r["status"].startswith("abort") or r["status"] == "dropped"]
        rec = sum(r["rec"] for r in rows)
        pipe = sum(r["pipeline"] for r in inst + fail)
        ph = {p: sum(r[p] for r in inst + fail) for p in PH}
        tot = rec + pipe
        oth = pipe - sum(ph.values())
        print(f"{name:34} {len(inst):5} {len(fail):4} {len(ab):5} {rec:10} {pipe:10} {100 * rec / tot if tot else 0:5.1f}  " + " ".join(f"{100 * ph[p] / pipe if pipe else 0:4.1f}" for p in PH) + f" {100 * oth / pipe if pipe else 0:5.1f}")
        proc = [t for t in tail if t.startswith("# process")]
        if proc and unit == "cycles":
            d = dict(kv.split("=") for kv in proc[0].split()[2:])
            shares.append((name, rec, pipe, int(d["tsc"]), int(d["cpu_ns"])))
        for r in rows:
            r["_prog"] = name
            r["other"] = r["pipeline"] - sum(r[p] for p in PH)  # section 195BD: the pipeline outside the timed phases
        allrows += rows
    if shares:
        print("\ncompile share of the run (TSC ticks: recorder + pipeline of installed/failed traces, over the run's ticks since start):")
        for n, rec, pipe, tsc, ns in shares:
            print(f"  {n:34} total {100 * (rec + pipe) / tsc:5.1f}%  (rec {100 * rec / tsc:4.1f}%, pipeline {100 * pipe / tsc:4.1f}%; run {tsc / 1e6:9.1f} Mtick, cpu {ns / 1e6:8.1f} ms)")
    if nrep and not allow:
        print(f"\nREFUSING to fit: {nrep} rows have reps > 0 (compilerep repeats run inside the pipeline timer of old logs and contaminate every fit and "
              "the 'other' bucket; section 194BC). Re-collect without compilerep, or pass --allow-repeats for the cold/warm study only.", file=sys.stderr)
        sys.exit(1)
    if nrep:
        print(f"\n!!! WARNING: {nrep} rows have repeats; the fits below are CONTAMINATED unless the logs carry rep_tot (section 194BC) !!!")
    inst = [r for r in allrows if r["status"] == "inst"]
    if not inst:
        return
    print(f"\n== all programs ({len(files)} files, {len(inst)} installed traces, unit {unit})")
    pipe = sum(r["pipeline"] for r in inst)
    print("share of the pipeline: " + ", ".join(f"{p} {100 * sum(r[p] for r in inst) / pipe:.1f}%" for p in PH) + f", other (in the pipeline, outside the timed phases) {100 * (pipe - sum(r[p] for r in inst for p in PH)) / pipe:.1f}%")
    print(f"recorder total {sum(r['rec'] for r in allrows)}  pipeline total {pipe}  (per installed trace: rec {sum(r['rec'] for r in inst) / len(inst):.0f}, pipeline {pipe / len(inst):.0f})")
    groups = (("all", inst), ("root", [r for r in inst if not r["kind"].startswith("side")]), ("side", [r for r in inst if r["kind"].startswith("side")]))
    for gname, g in groups:
        if len(g) < 8:
            continue
        print(f"\n-- {gname} traces ({len(g)} installed; mean ir {np.mean([r['ir_final'] for r in g]):.0f}, snapents {np.mean([r['snapents'] for r in g]):.0f}, exits {np.mean([r['exits'] for r in g]):.1f}, pipeline {np.mean([r['pipeline'] for r in g]):.0f})")
        y = np.array([r["pipeline"] for r in g], dtype=float)
        ir = np.array([r["ir_final"] for r in g], dtype=float)
        se = np.array([r["snapents"] for r in g], dtype=float)
        ex = np.array([r["exits"] for r in g], dtype=float)
        for label, X in (("ir", [ir]), ("ir+snapents", [ir, se]), ("ir+snapents+exits", [ir, se, ex])):
            c, r2 = fit(X, y)
            print("  pipeline ~ " + fmt_fit(label.split("+"), c, fit.se, r2, len(g)))
        for p in PH + ["other", "pipeline"]:
            yp = np.array([r[p] for r in g], dtype=float)
            c, r2 = fit([ir, se, ex], yp)
            print(f"  {p:9} ~ {c[0]:9.0f}(+-{fit.se[0]:.0f}) + {c[1]:7.1f}(+-{fit.se[1]:.1f})*ir + {c[2]:7.1f}(+-{fit.se[2]:.1f})*snapents + {c[3]:7.1f}(+-{fit.se[3]:.1f})*exits  (R2 {r2:.2f}, mean {yp.mean():.0f})")
        print("  log-log slope of cost vs ir_final (1.0 = linear): " + ", ".join(f"{p} {loglog(g, p):.2f}" for p in ("front", "ra", "asm", "x86", "install", "other", "pipeline")))
        bins_report(g, gname)
    rr = [r for r in allrows if r["rec_steps"] > 0 and (r["status"] == "inst" or r["status"].startswith("abort") or r["status"].startswith("fail"))]
    for kname, kg in (("all", rr), ("root", [r for r in rr if r["kind"] != "side"]), ("side", [r for r in rr if r["kind"] == "side"])):
        if len(kg) < 8:
            continue
        c, r2 = fit([np.array([r["rec_steps"] for r in kg], dtype=float)], np.array([r["rec"] for r in kg], dtype=float))
        print(f"recorder ({kname}, {len(kg)} recordings) ~ {c[0]:.0f}(+-{fit.se[0]:.0f}) + {c[1]:.0f}(+-{fit.se[1]:.0f})*steps   (R2 {r2:.3f})")
    print(f"minor faults: per installed pipeline mean {np.mean([r['flt_pipe'] for r in inst]):.2f}, total {sum(r['flt_pipe'] for r in inst)}; per recording window mean {np.mean([r['flt_rec'] for r in allrows]):.2f}")
    w = [r for r in inst if r["reps"] > 0]
    if w:
        cold = np.array([r["ra"] + r["asm"] + r["x86"] for r in w], dtype=float)
        w1 = np.array([r["w1_ra"] + r["w1_asm"] + r["w1_x86"] for r in w], dtype=float)
        wk = np.array([r["wk_ra"] + r["wk_asm"] + r["wk_x86"] for r in w], dtype=float)
        print(f"cold vs warm back end (ra+asm+x86) over {len(w)} traces (UPPER BOUND on the cold-cache cost: the repeat replays an identical branch history): cold {cold.sum():.0f}, first repeat {w1.sum():.0f} (ratio {cold.sum() / w1.sum():.2f}), last repeat {wk.sum():.0f} (ratio {cold.sum() / wk.sum():.2f})")


if __name__ == "__main__":
    main()
