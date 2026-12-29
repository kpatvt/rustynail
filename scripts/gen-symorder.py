#!/usr/bin/env python3
"""205BN: writes a linker symbol-ordering file (lld --symbol-ordering-file) from scripts/symorder-patterns.txt.

  scripts/gen-symorder.py <binary-with-symbols> [patterns-file] > symorder.txt

The binary is an unstripped build of the same sources (the instrumented PGO binary has the same v0 mangled names as the final
one: crate hashes come from the package metadata, not from the flags). Output: the mangled names, one per line, in pattern
order, each name once. Deterministic for a given binary."""
import os, re, subprocess, sys

binary = sys.argv[1]
pats = sys.argv[2] if len(sys.argv) > 2 else os.path.join(os.path.dirname(os.path.abspath(__file__)), "symorder-patterns.txt")
nm = subprocess.run(["nm", "--defined-only", "-n", binary], capture_output=True, text=True, check=True).stdout.splitlines()
syms = [l.split(None, 2) for l in nm]
syms = [(int(a, 16), n) for a, t, n in syms if t in "tT"]
dem = subprocess.run(["c++filt"], input="\n".join(n for _, n in syms) + "\n", capture_output=True, text=True, check=True).stdout.splitlines()
assert len(dem) == len(syms)
# c++filt prints crate hashes and const-generic types ("rn_core[2532..]::run_mode::<false: bool>"): normalise to the nm -C form
dem = [re.sub(r"<(\w+): \w+>", r"<\1>", re.sub(r"\[[0-9a-f]{16}\]", "", d)) for d in dem]
seen = set()
for line in open(pats):
    line = line.strip()
    if not line or line.startswith("#"):
        continue
    rx = re.compile(line)
    for (a, n), d in zip(syms, dem):
        if n not in seen and rx.search(d):
            seen.add(n)
            print(n)
