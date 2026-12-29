#!/usr/bin/env python3
"""Section 155H: dynamic census of poor side traces.

For every program: run it with RUSTYNAIL_JIT_VERBOSE=1 (the `[sidecensus]` lines: per side trace, entries = the exit counter of the parent's exit it hangs
on, exits = the counters of the side trace's own exits) and RUSTYNAIL_JIT_PERFMAP=2 under `perf record -e instructions:u` (the per-trace share of the
program's instructions, symbols TRACE-<n>). A side trace is POOR at level L when at least L % of its entries leave through one of its own exits
(entries >= MINENT, a prelude is not rated: its parent's counter stops when it is attached).
usage: side-poor.py RNLUA [-t SECONDS] [-o OUT.json] [-k KNOBS] PROGRAM.lua...   (run under the memory cap and a CPU set, docs/GATES.md)"""
import subprocess, sys, re, os, json, tempfile

MINENT = 1000
args = sys.argv[1:]
rnlua = os.path.abspath(args.pop(0))
timeout, out, knobs = 40, None, ''
while args and args[0] in ('-t', '-o', '-k'):
    f = args.pop(0)
    v = args.pop(0)
    if f == '-t': timeout = int(v)
    elif f == '-o': out = v
    else: knobs = v

LINE = re.compile(r'\[sidecensus\] (\w+) trace (\d+) parent (-?\d+) exit (\d+) prelude (\w+) entries (-?\d+) exits ([\d,]*)')


def run(prog):
    prog = os.path.abspath(prog)
    env = dict(os.environ, RUSTYNAIL_JIT_VERBOSE='1', RUSTYNAIL_JIT_PERFMAP='2', RUSTYNAIL_SEED='0')
    if knobs: env['RUSTYNAIL_JIT_TRACE_LIMITS'] = knobs
    with tempfile.TemporaryDirectory() as td:
        data = os.path.join(td, 'p.data')
        cmd = ['perf', 'record', '-q', '-e', 'instructions:u', '-F', '1000', '-o', data, rnlua, prog]
        try:
            p = subprocess.run(cmd, env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout, cwd=os.path.dirname(prog))
        except subprocess.TimeoutExpired:
            return {'prog': prog, 'status': 'TIMEOUT'}
        traces = []
        for m in LINE.finditer(p.stderr):
            traces.append({'no': int(m[2]), 'parent': int(m[3]), 'exit': int(m[4]), 'prelude': m[5] == 'true', 'entries': int(m[6]),
                           'exits': [int(x) for x in m[7].split(',') if x]})
        share = {}
        if os.path.exists(data):
            r = subprocess.run(['perf', 'report', '-i', data, '--sort', 'sym', '--stdio'], capture_output=True, text=True)
            for m in re.finditer(r'^\s+([\d.]+)%\s+\[\.\]\s+TRACE-(\d+)', r.stdout, re.M):
                share[int(m[2])] = float(m[1])
        return {'prog': prog, 'status': 'ok' if p.returncode == 0 else 'rc%d' % p.returncode, 'traces': traces, 'share': share}


def rate(t):
    # (capped: a side trace can be reached by more than its parent's exit, e.g. a link from a loop end; exits beyond the entries counted there are not rated)
    return min(1.0, sum(t['exits']) / t['entries']) if t['entries'] > 0 else 0.0


results = [run(p) for p in args]
if out:
    json.dump(results, open(out, 'w'))
SIG = 0.5  # a poor trace is "significant" when it holds at least this share (percent) of the program's instructions
LV = (50, 80, 95)
print('%-40s %5s %5s | %-19s | %-19s | %-19s | worst poor traces tN(rate,share%%)' % ('program', 'sides', 'rated', '>50%: n sig sh+kids', '>80%: n sig sh+kids', '>95%: n sig sh+kids'))
tot = {L: [0, 0] for L in LV}
for r in results:
    name = os.path.relpath(r['prog'], os.getcwd())
    if r['status'] != 'ok':
        print('%-40s %s' % (name, r['status'])); continue
    rated = [t for t in r['traces'] if not t['prelude'] and t['entries'] >= MINENT]
    cols, worst = [], []
    for L in LV:
        poor = [t for t in rated if rate(t) >= L / 100]
        sig = [t for t in poor if r['share'].get(t['no'], 0.0) >= SIG]
        sh = sum(r['share'].get(t['no'], 0.0) for t in poor)
        pn = {t['no'] for t in poor}
        # the traces around them: the side traces hanging off a poor one (the chain that follows)
        kids = sum(r['share'].get(t['no'], 0.0) for t in r['traces'] if t['parent'] in pn and t['no'] not in pn)
        cols.append('%3d %3d %5.1f+%4.1f' % (len(poor), len(sig), sh, kids))
        if poor: tot[L][0] += 1
        if sig: tot[L][1] += 1
        if L == 50: worst = sorted(poor, key=lambda t: -r['share'].get(t['no'], 0.0))[:3]
    print('%-40s %5d %5d | %s | %s | %s | %s' % (name, len(r['traces']), len(rated), cols[0], cols[1], cols[2],
          ' '.join('t%d(%.0f%%,%.1f)' % (t['no'], 100 * rate(t), r['share'].get(t['no'], 0.0)) for t in worst)))
n = sum(1 for r in results if r['status'] == 'ok')
print('programs run %d of %d' % (n, len(results)))
for L in LV:
    print('poor side traces (>=%d%% of >=%d entries leave through an own exit): programs with one: %d, with one holding >= %.1f%% of the instructions: %d' % (L, MINENT, tot[L][0], SIG, tot[L][1]))
