#!/usr/bin/env bash
# Section 137K: text bytes of the trace compiler in a binary (sum of function symbol sizes after LTO, by the module path of the symbol; code that
# was inlined counts where it was inlined). One line per binary: total .text, rn_jit, rn_jit::tr, and the larger tr modules.
#   scripts/cmicro/textsize.sh BIN [BIN...]
set -uo pipefail
for b in "$@"; do
    nm -C -S --defined-only "$b" | python3 -c '
import sys, re, collections
tot = collections.Counter()
for l in sys.stdin:
    f = l.split(None, 3)
    if len(f) < 4 or f[2] not in "tTwW":
        continue
    sz = int(f[1], 16)
    n = f[3]
    tot["all"] += sz
    m = re.search(r"rn_jit::(\w+)(?:::(\w+))?", n)
    if not m or not n.lstrip("<").startswith(("rn_jit", "<rn_jit", "core::ptr::drop_in_place<rn_jit")) and "rn_jit::" not in n.split("(")[0]:
        continue
    tot["rn_jit"] += sz
    if m.group(1) == "tr":
        tot["tr"] += sz
        tot["tr::" + (m.group(2) or "?")] += sz
    else:
        tot[m.group(1)] += sz
keys = ["all", "rn_jit", "tr", "tr::record", "tr::mod", "tr::asm", "tr::exit", "tr::cache", "tr::opt_loop", "tr::opt_mem", "tr::ra", "tr::ra2", "tr::sink", "tr::fuse", "tr::snap", "tr::v2", "x86", "lower", "rt"]
print(" ".join("%s=%d" % (k, tot[k]) for k in keys))
' | sed "s|^|$(basename "$(dirname "$b")") |"
done
