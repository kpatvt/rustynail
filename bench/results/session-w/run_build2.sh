#!/bin/bash
cd /home/user/Projects/rustynail
J=bench/results/session-w
export PATH="$HOME/.cargo/bin:$PATH"; export CARGO_BUILD_JOBS=8
V=$HOME/.cache/rnnb
for spec in "g55" "g54 --lua54"; do
 set -- $spec; o=$1; shift
 systemd-run --user --scope -q -p MemoryMax=14G -p MemorySwapMax=0 timeout 2400 scripts/release-build.sh "$@" --out $V/dist-w-$o > $V/logs/rel-w-$o.log 2>&1 </dev/null || { echo "BUILD FAIL $o" >> $J/status.txt; exit 1; }
 cp $V/dist-w-$o/rnlua $V/bin-w/$o/rnlua
done
echo builds-ok >> $J/status.txt
