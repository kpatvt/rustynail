#!/usr/bin/env python3
"""Trace manifests of the bench programs (docs/JIT_TRACE.md section 192BA) and their comparison.

The binary must be built with the `jit-knobs` feature (`cargo build --release -p rn-cli --features jit-knobs`): the manifest
(`RUSTYNAIL_JIT_MANIFEST`) and the cost log (`RUSTYNAIL_JIT_COSTLOG`) do not exist in the shipped build.

  scripts/jit-manifest.py run  --bin BIN --out DIR [--sets S,..] [--only set/prog,..] [--cpus 10,11,13] [--timeout 300]
                               [--pad N] [--hog] [--no-setarch] [--costlog] [--no-manifest] [--limits k=v,..] [--phasectr]
                               [--env K=V ..] [--linkdir DIR]
  scripts/jit-manifest.py compare DIR_A DIR_B [-v]

`run` runs every program (default: the nine sets of scripts/bench_session.py, `bench/<set>/*.lua`) with RUSTYNAIL_SEED=0, stdin from
/dev/null, under a memory cap and a timeout, pinned to one cpu of --cpus per worker, with address-space randomisation OFF (`setarch -R`):
the machine code of a trace embeds absolute addresses of its counters and cells, so its hash (`chash`) is exact only without ASLR; the
`shape` hash (IR + register allocation, free of addresses) is stable either way. One manifest `<set>__<prog>.manifest` per program
(plus `.cost.csv`, `.status`). `--pad N` sets RUSTYNAIL_PAD to N characters (environment size / stack offset perturbation); `--hog` starts
a busy loop on every cpu in use (a competing process on the same cpu: timing perturbation).

`compare` (code identity by the normalised hash `nhash`: `movabs` address immediates masked; `--exact`: the raw hash `chash` too) reports per program: identical / trace set differs (other traces, other number of traces) / code differs (same traces, other
sizes, shapes or machine-code hashes) / missing; exit status 1 if anything differs.
"""
import argparse, glob, os, subprocess, sys, threading, queue, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_SETS = "corpus,corpus2/dev,corpus2/heldout,awfy,programs,jit-trace,lib,apps,real"


def programs(sets, only):
    out = []
    for s in sets:
        for p in sorted(os.path.basename(x)[:-4] for x in glob.glob(os.path.join(ROOT, "bench", s, "*.lua"))):
            if only and f"{s}/{p}" not in only and p not in only:
                continue
            out.append((s, p))
    return out


def stem(s, p):
    return s.replace("/", "_") + "__" + p


def run_one(a, cpu, s, p):
    st = stem(s, p)
    man = os.path.join(a.out, st + ".manifest")
    cost = os.path.join(a.out, st + ".cost.csv")
    for f in (man, cost):
        if os.path.exists(f):
            os.remove(f)
    env = {"RUSTYNAIL_SEED": "0"}
    if not a.no_manifest:
        env["RUSTYNAIL_JIT_MANIFEST"] = man
    if a.costlog:
        env["RUSTYNAIL_JIT_COSTLOG"] = cost
    if a.phasectr:
        env["RUSTYNAIL_JIT_PHASECTR"] = "1"
    if a.limits:
        env["RUSTYNAIL_JIT_TRACE_LIMITS"] = a.limits
    if a.pad:
        env["RUSTYNAIL_PAD"] = "q" * a.pad
    for kv in a.env or []:
        k, v = kv.split("=", 1)
        env[k] = v.replace("{stem}", st)
    cmd = ["systemd-run", "--user", "--scope", "-q", "-p", f"MemoryMax={a.mem}", "-p", "MemorySwapMax=0",
           "timeout", str(a.timeout), "taskset", "-c", str(cpu), "env"] + [f"{k}={v}" for k, v in env.items()]
    if not a.no_setarch:
        cmd += ["setarch", "-R"]
    cmd += [a.bin, os.path.join(a.linkdir or os.path.join(ROOT, "bench"), s, p + ".lua")]
    t0 = time.time()
    r = subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, cwd=ROOT)
    with open(os.path.join(a.out, st + ".status"), "w") as f:
        f.write(f"rc={r.returncode} sec={time.time() - t0:.3f}\n{r.stderr.decode(errors='replace')[-300:]}\n")
    return r.returncode


def cmd_run(a):
    os.makedirs(a.out, exist_ok=True)
    only = set(x for x in (a.only or "").split(",") if x)
    progs = programs([x for x in a.sets.split(",") if x], only)
    cpus = [int(x) for x in a.cpus.split(",")]
    hogs = []
    if a.hog:
        for c in cpus:
            hogs.append(subprocess.Popen(["taskset", "-c", str(c), "python3", "-c", "while True: pass"], stdin=subprocess.DEVNULL))
    q = queue.Queue()
    for x in progs:
        q.put(x)
    bad = []
    lock = threading.Lock()

    def work(cpu):
        while True:
            try:
                s, p = q.get_nowait()
            except queue.Empty:
                return
            rc = run_one(a, cpu, s, p)
            with lock:
                if rc != 0:
                    bad.append((s, p, rc))
                print(f"[{len(progs) - q.qsize()}/{len(progs)} cpu{cpu}] {s}/{p} rc={rc}", flush=True)

    ths = [threading.Thread(target=work, args=(c,)) for c in cpus]
    [t.start() for t in ths]
    [t.join() for t in ths]
    for h in hogs:
        h.terminate()
    print(f"{len(progs)} programs, {len(bad)} with nonzero exit: {bad}")


def load(path):
    traces, tail = [], []
    with open(path) as f:
        for line in f:
            line = line.rstrip("\n")
            if line.startswith("#"):
                tail.append(line)
                continue
            kv = dict(x.split("=", 1) for x in line.split(" ") if "=" in x)
            traces.append(kv)
    return traces, tail


IDENT = ("no", "kind", "head", "parent")
BODY = ("ir", "snaps", "snapents", "exits", "stubs", "code", "nhash")
EXACT = BODY + ("shape", "chash")


EXACT_MODE = False


def classify(ta, tb):
    ia = [tuple(t.get(k) for k in IDENT) for t in ta[0]]
    ib = [tuple(t.get(k) for k in IDENT) for t in tb[0]]
    if ia != ib:
        n = next((i for i, (x, y) in enumerate(zip(ia, ib)) if x != y), min(len(ia), len(ib)))
        return "trace set differs", f"{len(ia)} vs {len(ib)} traces, first difference at #{n + 1}: {ia[n] if n < len(ia) else None} vs {ib[n] if n < len(ib) else None}"
    for i, (x, y) in enumerate(zip(ta[0], tb[0])):
        d = [k for k in (EXACT if EXACT_MODE else BODY) if x.get(k) != y.get(k)]
        if d:
            return "code differs", f"trace #{i + 1} (no {x.get('no')}): {', '.join(f'{k} {x.get(k)} vs {y.get(k)}' for k in d)}"
    ca = [l for l in ta[1] if l.startswith("# end")]
    cb = [l for l in tb[1] if l.startswith("# end")]
    if ca != cb:
        return "identical", f"(trailer differs: {ca} vs {cb})"
    return "identical", ""


def cmd_compare(a):
    global EXACT_MODE
    EXACT_MODE = a.exact
    fa = {os.path.basename(f)[:-9]: f for f in glob.glob(os.path.join(a.dir_a, "*.manifest"))}
    fb = {os.path.basename(f)[:-9]: f for f in glob.glob(os.path.join(a.dir_b, "*.manifest"))}
    res = {"identical": [], "trace set differs": [], "code differs": [], "missing": []}
    for k in sorted(set(fa) | set(fb)):
        if k not in fa or k not in fb:
            res["missing"].append((k, "only in " + ("B" if k in fb else "A")))
            continue
        c, why = classify(load(fa[k]), load(fb[k]))
        res[c].append((k, why))
    total = sum(len(v) for v in res.values())
    nt = sum(len(load(fa[k])[0]) for k in fa)
    print(f"{total} programs ({nt} traces in A): " + ", ".join(f"{len(v)} {k}" for k, v in res.items()))
    for c in ("trace set differs", "code differs", "missing"):
        for k, why in res[c]:
            print(f"  {c}: {k}: {why}")
    if a.v:
        for k, why in res["identical"]:
            if why:
                print(f"  identical: {k} {why}")
    sys.exit(0 if not (res["trace set differs"] or res["code differs"] or res["missing"]) else 1)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--bin", required=True)
    r.add_argument("--out", required=True)
    r.add_argument("--sets", default=DEFAULT_SETS)
    r.add_argument("--only")
    r.add_argument("--cpus", default="10,11,13,14,15")
    r.add_argument("--timeout", type=int, default=300)
    r.add_argument("--mem", default="8G")
    r.add_argument("--pad", type=int, default=0)
    r.add_argument("--hog", action="store_true")
    r.add_argument("--no-setarch", action="store_true")
    r.add_argument("--costlog", action="store_true")
    r.add_argument("--no-manifest", action="store_true", help="cost log only (section 195BD: the data of the cost model is collected without the manifest)")
    r.add_argument("--phasectr", action="store_true")
    r.add_argument("--limits")
    r.add_argument("--env", action="append", help="extra environment variable K=V for every run (repeatable; {stem} in V becomes the file stem of the program, e.g. RUSTYNAIL_JIT_FORMLOG=/dir/{stem}.form; section 218CA)")
    r.add_argument("--linkdir", help="run the programs through this path (a symlink to bench/ at another path length: the script-path perturbation of section 218CA)")
    r.set_defaults(f=cmd_run)
    c = sub.add_parser("compare")
    c.add_argument("dir_a")
    c.add_argument("dir_b")
    c.add_argument("-v", action="store_true")
    c.add_argument("--exact", action="store_true", help="also compare the raw machine-code hash chash (valid only for runs with the same heap layout)")
    c.set_defaults(f=cmd_compare)
    a = ap.parse_args()
    a.f(a)


if __name__ == "__main__":
    main()
