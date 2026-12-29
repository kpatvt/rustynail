#!/usr/bin/env python3
"""Instruction split by region for a perf-record sample file and a RUSTYNAIL_JIT_DUMP directory (docs/JIT_TRACE.md 154F).
usage: jit-region-split.py perf.data dumpdir instr_per_iteration (from perf stat; the sample counts only give the shares:
perf throttles, so the event count of the file is lower than the real one)"""
import subprocess, sys, glob, os, collections
data, d, per = sys.argv[1], sys.argv[2], float(sys.argv[3])
rng = []
for a in glob.glob(os.path.join(d, 'code-*.addr')):
    n = os.path.basename(a)[5:-5]
    lo = int(open(a).read().split()[0], 16)
    rng.append((lo, lo + os.path.getsize(a[:-5] + '.bin'), n))
out = subprocess.run(['perf', 'script', '-i', data, '-F', 'ip'], capture_output=True, text=True).stdout.split()
c = collections.Counter()
for t in out:
    ip = int(t, 16)
    for lo, hi, n in rng:
        if lo <= ip < hi:
            c['trace ' + n] += 1
            break
    else:
        c['other (interpreter, tier 1, runtime, exit handlers)'] += 1
tot = sum(c.values())
for k, v in sorted(c.items()):
    print('%-55s %8.1f instr/iter  %5.1f%%' % (k, v * per / tot, 100.0 * v / tot))
print('total %.1f instr/iter' % (per))
