#!/usr/bin/env python3
"""Formation-lottery census (docs/JIT_TRACE.md section 218CA, docs/COMPILE_CORE.md section 5).

Compares the INSTALLED TRACE SET of manifest directories (`scripts/jit-manifest.py run`) against a base directory, per program, by a
key that does not depend on creation numbers: a root is (kind, head), a side trace is (kind, head, key of its parent), recursively.
`jit-manifest.py compare` keys traces by their creation number `no`, so one extra aborted recording early in a run makes every later
trace "differ"; this census separates the three levels:

  same set     : the multiset of trace keys is equal (code may differ)
  same set*    : equal keys, but the recordings (cost log: kind, outcome, line, pc of every recording that ended) differ
  set differs  : traces added / removed

  scripts/jit-formation-census.py BASE DIR [DIR ...] [--top N] [--list] [--prog-table OUT.tsv]

Per DIR: programs per level, the share of programs whose set differs, traces added / removed, the change of the summed final IR and
exits, and the N programs with the largest symmetric difference.
"""
import argparse, collections, csv, glob, os


def load_manifest(path):
    rows = []
    with open(path) as f:
        for line in f:
            if line.startswith("#") or not line.strip():
                continue
            rows.append(dict(x.split("=", 1) for x in line.split() if "=" in x))
    keys = {}
    out = collections.Counter()
    ir = ex = 0
    for r in rows:
        if r.get("parent") is not None and r["parent"] in keys:
            k = (r["kind"], r["head"], keys[r["parent"]])
        elif r.get("parent") is not None:
            k = (r["kind"], r["head"], ("?",))
        else:
            k = (r["kind"], r["head"])
        keys[r["no"]] = k
        out[k] += 1
        ir += int(r.get("ir", 0))
        ex += int(r.get("exits", 0))
    return out, ir, ex, len(rows)


def load_recs(path):
    c = collections.Counter()
    if not os.path.exists(path):
        return None
    with open(path) as f:
        for line in f:
            if line.startswith("#") or line.startswith("no,"):
                continue
            p = line.rstrip("\n").split(",")
            if len(p) < 6:
                continue
            c[(p[2], p[3], p[4], p[5])] += 1
    return c


def stems(d):
    return {os.path.basename(f)[:-9]: f for f in glob.glob(os.path.join(d, "*.manifest"))}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("base")
    ap.add_argument("dirs", nargs="+")
    ap.add_argument("--top", type=int, default=8)
    ap.add_argument("--list", action="store_true", help="list every program whose set differs")
    ap.add_argument("--prog-table", help="write a TSV: dir, program, level, base traces, added, removed, d_ir, d_exits")
    a = ap.parse_args()
    base = stems(a.base)
    tab = []
    for d in a.dirs:
        other = stems(d)
        lv = collections.Counter()
        added = removed = 0
        dir_ = dex = 0
        diffs = []
        for st in sorted(base):
            if st not in other:
                lv["missing"] += 1
                continue
            ka, ira, exa, na = load_manifest(base[st])
            kb, irb, exb, nb = load_manifest(other[st])
            if ka == kb:
                ra = load_recs(base[st][:-9] + ".cost.csv")
                rb = load_recs(other[st][:-9] + ".cost.csv")
                lvl = "same set" if (ra is None or rb is None or ra == rb) else "same set*"
                lv[lvl] += 1
                tab.append((d, st, lvl, na, 0, 0, irb - ira, exb - exa))
                continue
            add = sum((kb - ka).values())
            rem = sum((ka - kb).values())
            lv["set differs"] += 1
            added += add
            removed += rem
            dir_ += irb - ira
            dex += exb - exa
            diffs.append((add + rem, st, na, nb, add, rem, irb - ira, exb - exa))
            tab.append((d, st, "set differs", na, add, rem, irb - ira, exb - exa))
        n = sum(lv.values())
        print(f"== {d}: {n} programs: " + ", ".join(f"{lv[k]} {k}" for k in ("same set", "same set*", "set differs", "missing")))
        if diffs:
            print(f"   set differs in {lv['set differs']} ({100.0 * lv['set differs'] / max(n, 1):.1f} %): traces +{added} -{removed}, "
                  f"final IR {dir_:+d}, exits {dex:+d}")
            for sd, st, na, nb, add, rem, di, de in sorted(diffs, reverse=True)[: (len(diffs) if a.list else a.top)]:
                print(f"   {st}: {na} -> {nb} traces (+{add} -{rem}), IR {di:+d}, exits {de:+d}")
    if a.prog_table:
        with open(a.prog_table, "w") as f:
            w = csv.writer(f, delimiter="\t")
            w.writerow(["dir", "program", "level", "base_traces", "added", "removed", "d_ir", "d_exits"])
            w.writerows(tab)


if __name__ == "__main__":
    main()
