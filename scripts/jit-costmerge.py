#!/usr/bin/env python3
"""Per-trace minimum over repeated cost-log runs (docs/JIT_TRACE.md section 194BC).

  scripts/jit-costmerge.py OUT_DIR RUN_DIR [RUN_DIR ...]

Each RUN_DIR holds the `*.cost.csv` of one pass of `scripts/jit-manifest.py run --costlog` (same binary, `setarch -R`, `RUSTYNAIL_SEED=0`: the
trace set is deterministic, so row i is the same recording in every pass; a program whose row counts, `no` or `status` columns differ between
passes is skipped with a message). A cycles log is disturbed upwards only (preemption, frequency, a busy sibling thread): the minimum over the
passes of every cost column of every row is the best estimate of the undisturbed cost. The sizes are copied from the first pass. Not for
`compilerep` logs. The `# process` trailer keeps the smallest `tsc` / `cpu_ns`. An instruction log (`unit=instr`) is nearly deterministic: the
minimum is harmless there.
"""
import glob, os, sys

COST = {"rec", "front", "res_env", "ra", "exits_ph", "asm", "x86", "hash", "install", "pipeline", "tier1", "flt_rec", "flt_pipe", "rep_tot", "man_tot"}


def read(path):
    lines = open(path).read().splitlines()
    head = [l for l in lines if l.startswith("# costlog")]
    cols = next(l for l in lines if not l.startswith("#")).split(",")
    rows = [l.split(",") for l in lines if not l.startswith("#")][1:]
    tail = [l for l in lines if l.startswith("#") and not l.startswith("# costlog")]
    return head, cols, [r for r in rows if len(r) == len(cols)], tail


def main():
    if len(sys.argv) < 3:
        print(__doc__)
        sys.exit(2)
    out, runs = sys.argv[1], sys.argv[2:]
    os.makedirs(out, exist_ok=True)
    for f in sorted(glob.glob(os.path.join(runs[0], "*.cost.csv"))):
        name = os.path.basename(f)
        head, cols, rows, tail = read(f)
        ok = True
        for d in runs[1:]:
            p = os.path.join(d, name)
            if not os.path.exists(p):
                ok = False
                print(f"skip {name}: missing in {d}")
                break
            _, c2, r2, t2 = read(p)
            if c2 != cols or len(r2) != len(rows) or any(a[cols.index("no")] != b[cols.index("no")] or a[cols.index("status")] != b[cols.index("status")] for a, b in zip(rows, r2)):
                ok = False
                print(f"skip {name}: the passes disagree on the rows")
                break
            for a, b in zip(rows, r2):
                for i, c in enumerate(cols):
                    if c in COST:
                        a[i] = str(min(int(a[i]), int(b[i])))
            for k, t in enumerate(tail):
                if t.startswith("# process") and k < len(t2):
                    d1 = dict(kv.split("=") for kv in t.split()[2:])
                    d2 = dict(kv.split("=") for kv in t2[k].split()[2:])
                    tail[k] = "# process " + " ".join(f"{x}={min(int(d1[x]), int(d2[x]))}" for x in d1)
        if not ok:
            continue
        with open(os.path.join(out, name), "w") as o:
            o.write("\n".join(head + [",".join(cols)] + [",".join(r) for r in rows] + tail) + "\n")


if __name__ == "__main__":
    main()
