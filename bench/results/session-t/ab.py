#!/usr/bin/env python3
"""Interleaved A/B: ab.py OUT CPU RUNS PROGLIST 'A=bin[,ENV=V...]' 'B=bin[,ENV=V...]'. Min of RUNS per side (perf stat cycles:u,instructions:u)."""
import json, os, subprocess, sys, tempfile
out, cpu, runs, plist = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
ROOT = "/home/user/Projects/rustynail"
TMP = os.path.expanduser("~/.cache/sb/tmp"); os.makedirs(TMP, exist_ok=True)
def spec(s):
    lab, rest = s.split("=", 1); parts = rest.split(",")
    return lab, parts[0], parts[1:]
sides = [spec(a) for a in sys.argv[5:7]]
def run(binp, env, prog):
    e = dict(os.environ, RUSTYNAIL_SEED="0", RUSTYNAIL_PAD="x" * 25)
    for kv in env:
        k, v = kv.split("=", 1); e[k] = v
    with tempfile.NamedTemporaryFile("r", dir=TMP) as f:
        p = subprocess.run(["perf", "stat", "-x,", "-o", f.name, "-e", "cycles:u,instructions:u", "--", "taskset", "-c", cpu, binp, prog],
                           stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=e, timeout=180)
        r = {}
        for l in f.read().splitlines():
            x = l.split(",")
            if len(x) > 2 and x[0].isdigit(): r[x[2].split(":")[0]] = int(x[0])
        return (r.get("cycles"), r.get("instructions")) if p.returncode == 0 else (None, None)
res = {}
for name in [l.strip() for l in open(plist) if l.strip()]:
    prog = os.path.join(ROOT, "bench", name + ".lua")
    d = {lab: {"cyc": [], "ins": []} for lab, _, _ in sides}
    for _ in range(runs):
        for lab, b, env in sides:
            c, i = run(b, env, prog)
            if c: d[lab]["cyc"].append(c); d[lab]["ins"].append(i)
    res[name] = d
    a, b = (min(d[l]["cyc"]) if d[l]["cyc"] else None for l, _, _ in sides)
    print(f"{name} {sides[0][0]}={a} {sides[1][0]}={b} {'%+.2f%%' % (100*(b/a-1)) if a and b else 'FAIL'}", flush=True)
    json.dump(res, open(out, "w"))
