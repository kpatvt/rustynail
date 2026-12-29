#!/usr/bin/env python3
"""Section 198BG: machine-code identity of two DIFFERENT binaries (the manifest hashes `nhash` / `chash` / `shape` shift with the heap layout
once the allocation pattern of the compiler changes: a `[r15 - disp32]` cell displacement or a `movabs` immediate differs although the
code is the same).  Runs every program under both binaries with RUSTYNAIL_JIT_DUMP (the raw code of every installed trace, `code-N.bin`),
disassembles the code (objdump) and compares the text with the address-dependent operands masked: `[r15+-disp]`, `movabs` immediates,
rel32 call / jump targets that leave the code.

  scripts/jit-codecmp.py BIN_A BIN_B [--cpus 8,9] [--only set/prog,..] [--out DIR] [--sets S,..] [--env-a K=V] [--env-b K=V]
  (section 200BI: the same binary twice with `--env-b RUSTYNAIL_JIT_TRACE_LIMITS=fastemit=7` compares a knob on against off)
"""
import argparse, glob, os, re, shutil, subprocess, sys, tempfile, threading, queue

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
DEFAULT_SETS = "corpus,corpus2/dev,corpus2/heldout,awfy,programs,jit-trace,lib,apps,real"
R15 = re.compile(r"r15[-+]0x[0-9a-f]+")
PTR = re.compile(r"0x(55|56|7f)[0-9a-f]{6,}")  # (a heap or binary address, also truncated to 32 bits)
HEX = re.compile(r"0x[0-9a-f]{5,}")


def norm(text):
    out = []
    for line in text.splitlines():
        if "\t" not in line:
            continue
        if line.count("\t") < 2:
            continue  # (the continuation line of a long instruction)
        ins = line.split("\t", 2)[-1]
        ins = PTR.sub("PTR32", ins)
        ins = R15.sub("r15+D", ins)
        if "movabs" in ins:
            ins = HEX.sub("IMM", ins)
        ins = re.sub(r"(call|jmp)\s+[0-9a-f]+\s*<.*", r"\1 T", ins)
        out.append(line.split("\t")[0].strip() + " " + ins.strip())
    return out


def dump(binp, cwd, prog, out, cpu, timeout, extra=None):
    os.makedirs(out, exist_ok=True)
    env = dict(os.environ, RUSTYNAIL_SEED="0", RUSTYNAIL_JIT_DUMP=out)
    env.update(extra or {})
    cmd = ["systemd-run", "--user", "--scope", "-q", "-p", "MemoryMax=4G", "-p", "MemorySwapMax=0", "timeout", str(timeout),
           "taskset", "-c", str(cpu), "setarch", "-R", binp, prog]
    subprocess.run(cmd, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def dis(path):
    return norm(subprocess.run(["objdump", "-D", "-b", "binary", "-mi386:x86-64", "-M", "intel", path], capture_output=True, text=True).stdout)


def one(a, b, s, p, work, cpu, timeout, ea=None, eb=None):
    da, db = os.path.join(work, "a"), os.path.join(work, "b")
    d = os.path.join(ROOT, "bench", s)
    dump(a, d, p + ".lua", da, cpu, timeout, ea)
    dump(b, d, p + ".lua", db, cpu, timeout, eb)
    fa = sorted(os.path.basename(x) for x in glob.glob(da + "/code-*.bin"))
    fb = sorted(os.path.basename(x) for x in glob.glob(db + "/code-*.bin"))
    if fa != fb:
        res = f"trace set differs ({len(fa)} vs {len(fb)})"
    else:
        bad = []
        for f in fa:
            x, y = open(os.path.join(da, f), "rb").read(), open(os.path.join(db, f), "rb").read()
            if x == y:
                continue
            if len(x) != len(y) or dis(os.path.join(da, f)) != dis(os.path.join(db, f)):
                bad.append(f)
        res = None if not bad else "code differs: " + ",".join(bad[:5])
        n = len(fa)
    shutil.rmtree(work, ignore_errors=True)
    return res, (len(fa) if fa == fb else 0)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("a")
    ap.add_argument("b")
    ap.add_argument("--cpus", default="8,9,10")
    ap.add_argument("--only", default="")
    ap.add_argument("--sets", default=DEFAULT_SETS)
    ap.add_argument("--timeout", type=int, default=300)
    ap.add_argument("--env-a", action="append", default=[], help="KEY=VAL for the runs of A (repeatable)")
    ap.add_argument("--env-b", action="append", default=[], help="KEY=VAL for the runs of B (repeatable)")
    a = ap.parse_args()
    ea = dict(x.split("=", 1) for x in a.env_a)
    eb = dict(x.split("=", 1) for x in a.env_b)
    only = set(x for x in a.only.split(",") if x)
    progs = []
    for s in a.sets.split(","):
        for p in sorted(os.path.basename(x)[:-4] for x in glob.glob(os.path.join(ROOT, "bench", s, "*.lua"))):
            if only and f"{s}/{p}" not in only and p not in only:
                continue
            progs.append((s, p))
    q = queue.Queue()
    for x in progs:
        q.put(x)
    lock = threading.Lock()
    fails, total = [], [0]
    base = tempfile.mkdtemp(prefix="codecmp-", dir=os.environ.get("TMPDIR", "/tmp"))

    def worker(cpu):
        while True:
            try:
                s, p = q.get_nowait()
            except queue.Empty:
                return
            res, n = one(os.path.realpath(a.a), os.path.realpath(a.b), s, p, os.path.join(base, f"{s.replace('/', '_')}__{p}"), cpu, a.timeout, ea, eb)
            with lock:
                total[0] += n
                if res:
                    fails.append((s, p, res))
                    print(f"DIFF {s}/{p}: {res}", flush=True)

    ts = [threading.Thread(target=worker, args=(c,)) for c in a.cpus.split(",")]
    [t.start() for t in ts]
    [t.join() for t in ts]
    shutil.rmtree(base, ignore_errors=True)
    print(f"{len(progs)} programs, {total[0]} traces compared, {len(fails)} differ")
    sys.exit(1 if fails else 0)


main()
