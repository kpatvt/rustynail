#!/usr/bin/env python3
"""Section 154F census: for every program, how many side recordings started from an exit, and how they enter (register-carrying stub path,
carry link, or through the Lua stack), with the reason a stack-only entry was not carried (`[trace] side-entry census:` of RUSTYNAIL_JIT_VERBOSE=1).
usage: side-census.py RNLUA [-t SECONDS] [-k KNOBS] PROGRAM.lua...   (run it under the memory cap and a CPU set, docs/GATES.md)"""
import subprocess, sys, re, os, collections
args = sys.argv[1:]
rnlua = args.pop(0)
timeout, knobs = 60, ''
while args and args[0] in ('-t', '-k'):
    f = args.pop(0)
    v = args.pop(0)
    if f == '-t': timeout = int(v)
    else: knobs = v
tot = collections.Counter()
rows = []
for prog in args:
    env = dict(os.environ, RUSTYNAIL_JIT_VERBOSE='1', RUSTYNAIL_SEED='0')
    if knobs: env['RUSTYNAIL_JIT_TRACE_LIMITS'] = knobs
    try:
        p = subprocess.run([os.path.abspath(rnlua), os.path.abspath(prog)], env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout, cwd=os.path.dirname(os.path.abspath(prog)))
        err = p.stderr
    except subprocess.TimeoutExpired:
        rows.append((prog, 'TIMEOUT')); continue
    m = re.search(r'side-entry census: carry-stub (\d+) carry-link (\d+) stack-only (\d+) \| rejected by:(.*)', err)
    if not m:
        rows.append((prog, 'no side recordings')); continue
    cs, cl, so = int(m[1]), int(m[2]), int(m[3])
    rej = dict((a, int(b)) for a, b in re.findall(r'(\S+)=(\d+)', m[4]))
    tot['carry-stub'] += cs; tot['carry-link'] += cl; tot['stack-only'] += so
    for a, b in rej.items(): tot['rej:' + a] += b
    rows.append((prog, 'carry-stub %d carry-link %d stack-only %d  %s' % (cs, cl, so, ' '.join('%s=%d' % kv for kv in rej.items()))))
for r in rows: print('%-45s %s' % r)
print('TOTAL', dict(tot))
