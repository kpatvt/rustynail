#!/usr/bin/env python3
"""Markdown tables of the compile-cost logs (docs/JIT_TRACE.md section 195BD).

  scripts/jit-costtables.py DIR [--refs=cd,raytrace,...]

DIR holds `*.cost.csv` (one pass, or the output of scripts/jit-costmerge.py). Prints, for the reference programs and for all programs: traces,
recorder and pipeline totals, the share of each pipeline phase (front, ra, asm, x86, exits = exits_ph + res_env, install, other = pipeline minus
the timed phases, hash folded into other), and for cycles logs the compile share of the run. Refuses logs that were recorded with the manifest on
and have no `man_tot` column, and logs without a `# flags` trailer (see jit-costfit.py).
"""
import glob, os, sys

REFS = "cd,raytrace,richards,deltablue,havlak,game_loop,towers,fmt_s".split(",")


def load(path):
    unit, hdr, rows, tail = "cycles", None, [], []
    for l in open(path).read().splitlines():
        if l.startswith("# costlog"):
            unit = l.split("unit=")[1].strip()
        elif l.startswith("#"):
            tail.append(l)
        elif hdr is None:
            hdr = l.split(",")
        else:
            v = l.split(",")
            if len(v) == len(hdr):
                r = dict(zip(hdr, v))
                for k in hdr:
                    if k not in ("kind", "status"):
                        r[k] = int(r[k])
                rows.append(r)
    flags = dict(kv.split("=") for l in tail if l.startswith("# flags") for kv in l.split()[2:])
    if not flags or (flags.get("manifest") == "1" and "man_tot" not in hdr) or flags.get("compilerep") != "0":
        sys.exit(f"REFUSING {path}: flags {flags} (need manifest=0 or a man_tot column, compilerep=0)")
    proc = [dict(kv.split("=") for kv in l.split()[2:]) for l in tail if l.startswith("# process")]
    return unit, rows, (proc[0] if proc else None)


def summarize(rows):
    done = [r for r in rows if r["status"] == "inst" or r["status"].startswith("fail")]
    S = lambda k: sum(r[k] for r in done)
    pipe = S("pipeline")
    sh = {"front": S("front"), "ra": S("ra"), "asm": S("asm"), "x86": S("x86"), "exits": S("exits_ph") + S("res_env"), "install": S("install")}
    sh["other"] = pipe - sum(sh.values())
    return len([r for r in rows if r["status"] == "inst"]), sum(r["rec"] for r in rows), pipe, sh


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    refs = REFS
    for a in sys.argv[1:]:
        if a.startswith("--refs="):
            refs = a[7:].split(",")
    d = args[0]
    per = {}
    unit = "cycles"
    for f in sorted(glob.glob(os.path.join(d, "*.cost.csv"))):
        unit, rows, proc = load(f)
        per[os.path.basename(f)[:-9]] = (rows, proc)
    hdr = "| program | traces | recorder | pipeline | rec % | front % | ra % | asm % | x86 % | exits % | install % | other % |" + (" compile % of run |" if unit == "cycles" else "")
    print(f"unit: {unit}\n")
    print(hdr)
    print("|" + "---|" * (hdr.count("|") - 1))

    def line(name, rows, proc):
        n, rec, pipe, sh = summarize(rows)
        p = lambda v: f"{100 * v / pipe:.1f}" if pipe else "-"
        s = f"| {name} | {n} | {rec} | {pipe} | {100 * rec / (rec + pipe) if rec + pipe else 0:.1f} | " + " | ".join(p(sh[k]) for k in ("front", "ra", "asm", "x86", "exits", "install", "other")) + " |"
        if unit == "cycles":
            s += f" {100 * (rec + pipe) / int(proc['tsc']):.1f} |" if proc else " - |"
        print(s)

    for r in refs:
        for k, (rows, proc) in per.items():
            if k.split("__")[-1] == r:
                line(r, rows, proc)
    allrows = [x for rows, _ in per.values() for x in rows]
    line(f"all {len(per)}", allrows, None)
    if unit == "cycles":
        cs = sorted(100 * (sum(r["rec"] for r in rows) + sum(r["pipeline"] for r in rows if r["status"] == "inst" or r["status"].startswith("fail"))) / int(proc["tsc"]) for rows, proc in per.values() if proc and int(proc["tsc"]) > 0)
        print(f"\ncompile share of the run over {len(cs)} programs: median {cs[len(cs) // 2]:.1f}%, p90 {cs[int(len(cs) * 0.9)]:.1f}%, max {cs[-1]:.1f}%")


if __name__ == "__main__":
    main()
