#!/bin/bash
cd /home/user/Projects/rustynail
J=bench/results/session-2026-12-07c
export PATH="$HOME/.cargo/bin:$PATH"; export CARGO_BUILD_JOBS=4
V=$HOME/.cache/rnnb; mkdir -p $V/logs $V/bin-h/{p55,g55,p54,g54}
for spec in "p55 --no-pgo" "g55"; do
 set -- $spec; o=$1; shift
 nice -n 10 taskset -c 2-7 scripts/release-build.sh "$@" --out $V/dist-h-$o > $V/logs/rel-h-$o.log 2>&1 </dev/null || { echo "BUILD FAIL $o" >> $J/status.txt; exit 1; }
 cp $V/dist-h-$o/rnlua $V/bin-h/$o/rnlua
done
echo builds-ok >> $J/status.txt
