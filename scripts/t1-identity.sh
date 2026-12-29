#!/bin/bash
# Section 193BB: identity check of the tier-1 encoder. Runs every program of the bench sets with RUSTYNAIL_SEED=0 and
# RUSTYNAIL_JIT_T1HASH (one line per compiled prototype: source:line:ninstr kind size hash, immediates of movabs masked)
# and writes one sorted log per program.
#   scripts/t1-identity.sh RNLUA OUTDIR [CPUS=2-15] [JOBS=3]      then:   scripts/t1-identity.sh --diff DIR_A DIR_B
set -u
if [ "${1:-}" = "--diff" ]; then
  # a prototype compiled in only one of the runs is a different compile SET (some programs are timing dependent): reported as SET,
  # not as a failure; the same prototype with another size/hash is a DIFF
  n=0; bad=0; set_=0
  for f in "$2"/*.log; do
    b=$(basename "$f"); n=$((n+1))
    if ! cmp -s "$f" "$3/$b"; then
      d=$(python3 - "$f" "$3/$b" <<'PY'
import sys
a=[l.split(" ",1) for l in open(sys.argv[1]).read().splitlines()]
b=[l.split(" ",1) for l in open(sys.argv[2]).read().splitlines()]
da={}; db={}
for k,v in a: da.setdefault(k.rsplit(" ",0)[0]+"|"+v.split(" ")[0],set()).add(v)
for k,v in b: db.setdefault(k.rsplit(" ",0)[0]+"|"+v.split(" ")[0],set()).add(v)
print("DIFF" if any(da[k]!=db[k] for k in da.keys()&db.keys()) else "SET")
PY
)
      if [ "$d" = DIFF ]; then bad=$((bad+1)); echo "DIFF $b"; else set_=$((set_+1)); echo "SET  $b"; fi
    fi
  done
  echo "set-only differences: $set_"
  echo "programs compared: $n, differing: $bad"; [ "$bad" = 0 ]; exit
fi
here="$(cd "$(dirname "$0")/.." && pwd)"
bin=$(readlink -f "$1"); out=$2; cpus=${3:-2-15}; jobs=${4:-3}
SETS=${SETS:-corpus corpus2/dev corpus2/heldout awfy programs jit-trace lib apps real}
mkdir -p "$out"; cd "$here"
export bin out cpus
for s in $SETS; do for f in bench/$s/*.lua; do echo "$s ${f%.lua}"; done; done |
  xargs -P "$jobs" -L1 bash -c '
    s=$0; p=$1; name=$(echo "$p" | sed "s|bench/||; s|/|__|g")
    raw=$out/$name.raw; rm -f "$raw"
    RUSTYNAIL_SEED=0 RUSTYNAIL_JIT_T1HASH="$raw" systemd-run --user --scope -q -p MemoryMax=8G -p MemorySwapMax=0 \
      timeout 120 taskset -c "$cpus" "$bin" "$p.lua" </dev/null >/dev/null 2>&1
    [ -f "$raw" ] && sort "$raw" > "$out/$name.log" || : > "$out/$name.log"
    rm -f "$raw"'
echo "logs: $(ls "$out"/*.log | wc -l)"
