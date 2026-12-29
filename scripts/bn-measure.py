#!/usr/bin/env python3
"""205BN: interleaved pad-swept cycle/front-end measurement of several rnlua binaries (docs/RELEASE.md section 205BN).

  scripts/bn-measure.py --bins a=/path/rnlua,b=/path/rnlua --progs set/prog,... [--pads 26,40,81] [--runs 15] [--cpu 4]
                        [--counters] [--out file.json]

Per run, program, pad, binary (interleaved in that order so drift hits all binaries alike): one
`perf stat -e cycles:u,instructions:u[,front-end events]` of `taskset -c CPU setarch -R env RUSTYNAIL_SEED=0
RUSTYNAIL_PAD=<pad chars> BIN prog.lua` (stdin /dev/null, memory capped by the caller). The minimum over runs is kept per event.
Report: per program the median over pads of cycles(bin)/cycles(first bin), plus instruction ratio and (with --counters)
the front-end counter ratios. The first binary is the baseline.
"""
import argparse, json, math, os, statistics, subprocess, sys, tempfile

EV = ["cycles:u", "instructions:u"]
FE = ["de_no_dispatch_per_slot.no_ops_from_frontend:u", "de_src_op_disp.x86_decoder:u", "de_src_op_disp.op_cache:u",
      "L1-icache-load-misses:u"]
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def once(cmd, cpu, events):
    with tempfile.NamedTemporaryFile("r", suffix=".perf") as f:
        full = ["perf", "stat", "-x,", "-o", f.name, "-e", ",".join(events), "--", "taskset", "-c", str(cpu), "setarch", "-R"] + cmd
        p = subprocess.run(full, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if p.returncode != 0:
            return None
        res = {}
        for line in f.read().splitlines():
            fl = line.split(",")
            if len(fl) > 2 and fl[0].isdigit():
                res[fl[2]] = int(fl[0])
        return res


def geo(xs):
    return math.exp(sum(math.log(x) for x in xs) / len(xs))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bins", required=True)
    ap.add_argument("--progs", required=True)
    ap.add_argument("--pads", default="26,40,81")
    ap.add_argument("--runs", type=int, default=15)
    ap.add_argument("--cpu", type=int, default=4)
    ap.add_argument("--counters", action="store_true")
    ap.add_argument("--out", default="")
    a = ap.parse_args()
    bins = [x.split("=", 1) for x in a.bins.split(",")]
    progs = a.progs.split(",")
    pads = [int(x) for x in a.pads.split(",")]
    events = EV + (FE if a.counters else [])
    best = {}  # (prog, pad, bin) -> {event: min}
    for r in range(a.runs):
        for p in progs:
            for pad in pads:
                for n, b in bins:
                    cmd = ["env", "RUSTYNAIL_SEED=0", "RUSTYNAIL_PAD=" + "x" * pad, b, os.path.join(ROOT, "bench", p + ".lua")]
                    res = once(cmd, a.cpu, events)
                    if res is None:
                        continue
                    d = best.setdefault((p, pad, n), {})
                    for k, v in res.items():
                        d[k] = min(d.get(k, v), v)
    if a.out:
        json.dump({"|".join(map(str, k)): v for k, v in best.items()}, open(a.out, "w"))
    base = bins[0][0]
    for n, _ in bins[1:]:
        print(f"== {n} vs {base}: median over pads of per-pad ratios (cycles, instructions" + (", FE: no_ops_fe, decoder, opcache, l1i" if a.counters else "") + ")")
        meds = []
        for p in progs:
            row = {}
            for ev in events:
                rs = []
                for pad in pads:
                    x, y = best.get((p, pad, n), {}).get(ev), best.get((p, pad, base), {}).get(ev)
                    if x and y:
                        rs.append(x / y)
                row[ev] = statistics.median(rs) if rs else float("nan")
            meds.append(row["cycles:u"])
            print(f"{p:40s} " + " ".join(f"{row[e]:.3f}" for e in events))
        ok = [m for m in meds if m == m]
        print(f"MEDIAN cycles ratio {statistics.median(ok):.4f}  geomean {geo(ok):.4f}  worst {max(ok):.3f}  n={len(ok)}")


main()
