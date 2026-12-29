#!/usr/bin/env python3
"""A/B of one trace-limits knob over programs: instructions and cycles (user mode), minimum of N runs, pinned to one CPU (`perf stat`).
usage: knob-ab.py RNLUA 'knob=0' 'knob=1' [-n RUNS] [-c CPU] [-t SEC] PROGRAM.lua [ARG...] [-- PROGRAM.lua ARG ...]
Programs are given as `prog[:arg]` (the colon form passes one argument). Run under the memory cap (docs/GATES.md); only while no build runs."""
import subprocess, sys, os, re

a = sys.argv[1:]
rnlua = os.path.abspath(a.pop(0))
cfgs = [a.pop(0), a.pop(0)]
runs, cpu, tmo = 7, '4', 120
while a and a[0] in ('-n', '-c', '-t'):
    f = a.pop(0)
    v = a.pop(0)
    if f == '-n': runs = int(v)
    elif f == '-c': cpu = v
    else: tmo = int(v)


def one(prog, arg, cfg):
    env = dict(os.environ, RUSTYNAIL_SEED='0', RUSTYNAIL_JIT_TRACE_LIMITS=cfg)
    cmd = ['taskset', '-c', cpu, 'perf', 'stat', '-x,', '-e', 'instructions:u,cycles:u', rnlua, os.path.abspath(prog)] + ([arg] if arg else [])
    p = subprocess.run(cmd, env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=tmo, cwd=os.path.dirname(os.path.abspath(prog)))
    ins = cyc = None
    for ln in p.stderr.splitlines():
        f = ln.split(',')
        if len(f) > 2 and f[2].startswith('instructions'): ins = int(f[0])
        if len(f) > 2 and f[2].startswith('cycles'): cyc = int(f[0])
    return ins, cyc


print('%-40s %14s %14s %8s | %14s %14s %8s' % ('program', 'ins ' + cfgs[0], 'ins ' + cfgs[1], 'd%', 'cyc ' + cfgs[0], 'cyc ' + cfgs[1], 'd%'))
for spec in a:
    prog, _, arg = spec.partition(':')
    best = {}
    for r in range(runs):
        for cfg in cfgs:   # interleaved
            try:
                ins, cyc = one(prog, arg, cfg)
            except subprocess.TimeoutExpired:
                continue
            if ins is None: continue
            b = best.setdefault(cfg, [ins, cyc])
            b[0] = min(b[0], ins); b[1] = min(b[1], cyc)
    if len(best) < 2:
        print('%-40s FAILED' % spec); continue
    (i0, c0), (i1, c1) = best[cfgs[0]], best[cfgs[1]]
    print('%-40s %14d %14d %+7.2f%% | %14d %14d %+7.2f%%' % (spec, i0, i1, 100.0 * (i1 - i0) / i0, c0, c1, 100.0 * (c1 - c0) / c0), flush=True)
