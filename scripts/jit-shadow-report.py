#!/usr/bin/env python3
"""Report of the shadow back end (docs/JIT_TRACE.md section 219CB) from cost logs written with
RUSTYNAIL_JIT_SHADOW=1 RUSTYNAIL_JIT_COSTLOG=<csv> RUSTYNAIL_JIT_PHASECTR=1 (instructions:u; jit-knobs build).

  scripts/jit-shadow-report.py CSV [CSV ...]

Per program: traces, coverage (traces the shadow handled), the shipped back end's instructions per IR (ra + exits + asm + x86), the shadow's
(its own pass, and with the shipped `exits` phase added: the exit descriptors are not part of the candidate), the ratio, the code-size ratio.
Then the breakdown by trace shape (plain / loop / native call tail / native return tail), by trace size, and the fits per trace.
Traces are the INSTALLED ones (status `inst`); the shadow's cost is not in the `pipeline` column (it is in `rep_tot`).
"""
import csv, os, sys
import numpy as np

def load(f):
    rows = []
    for r in csv.DictReader(l for l in open(f) if not l.startswith("#")):
        if r["status"] == "inst":
            r["prog"] = os.path.basename(f).split("_", 1)[-1].rsplit(".", 1)[0]
            rows.append(r)
    return rows

def be(r):
    return int(r["ra"]) + int(r["exits_ph"]) + int(r["asm"]) + int(r["x86"])

def sh(r):
    return int(r["sh_cost"]) + int(r["exits_ph"])

def ratio(rs):
    return sum(map(sh, rs)) / max(1, sum(map(be, rs)))

def main():
    rows = [r for f in sys.argv[1:] for r in load(f)]
    progs = sorted(set(r["prog"] for r in rows))
    print("program      traces  covered   IR   cur/IR (ra exits asm x86)   shadow/IR (+exits)  ratio  excl-exits  code(sh/cur)")
    for p in progs + ["ALL"]:
        rs = [r for r in rows if p == "ALL" or r["prog"] == p]
        cv = [r for r in rs if r["sh_ok"] == "1"]
        ir = sum(int(r["ir_final"]) for r in cv)
        if not cv:
            continue
        k = lambda c: sum(int(r[c]) for r in cv) // ir
        ex = sum(int(r["exits_ph"]) for r in cv)
        print("%-12s %5d %5d (%5.1f%%) %6d  %5d (%d %d %d %d)  %5d (%d)  %.3f  %.3f  %.2f" % (
            p, len(rs), len(cv), 100 * len(cv) / len(rs), ir, sum(map(be, cv)) // ir, k("ra"), k("exits_ph"), k("asm"), k("x86"),
            k("sh_cost"), sum(map(sh, cv)) // ir, ratio(cv), sum(int(r["sh_cost"]) for r in cv) / (sum(map(be, cv)) - ex),
            sum(int(r["sh_bytes"]) for r in cv) / sum(int(r["code"]) for r in cv)))
    cv = [r for r in rows if r["sh_ok"] == "1"]
    print("\nby shape (ratio with exits, code ratio):")
    for tag in ("plain", "loop", "rc", "rr"):
        rs = [r for r in cv if r["sh_why"].startswith("ok-" + tag + "-")]
        if rs:
            print("  %-6s n=%4d IR=%6d ratio %.3f code %.2f" % (tag, len(rs), sum(int(r["ir_final"]) for r in rs), ratio(rs),
                  sum(int(r["sh_bytes"]) for r in rs) / sum(int(r["code"]) for r in rs)))
    print("\nby trace size (IR):")
    for lo, hi in [(0, 25), (25, 100), (100, 400), (400, 5000)]:
        rs = [r for r in cv if lo <= int(r["ir_final"]) < hi]
        if rs:
            ir = sum(int(r["ir_final"]) for r in rs)
            print("  %4d-%4d n=%4d cur/IR %5d shadow(+exits)/IR %4d ratio %.3f" % (lo, hi, len(rs), sum(map(be, rs)) // ir, sum(map(sh, rs)) // ir, ratio(rs)))
    X = np.array([[1, int(r["ir_final"]), int(r["snaps"]), int(r["snapents"])] for r in cv], float)
    print("\nfits per trace (const, per IR, per snapshot, per snapshot entry):")
    for n, Y in [("shipped back end", [be(r) for r in cv]), ("shadow", [int(r["sh_cost"]) for r in cv])]:
        c, *_ = np.linalg.lstsq(X, np.array(Y, float), rcond=None)
        print("  %-17s %8.0f %6.0f %6.0f %5.0f" % ((n,) + tuple(c)))
    refused = [r for r in rows if r["sh_ok"] == "2"]
    print("\nrefused: %d of %d" % (len(refused), len(rows)))

main()
