#!/bin/bash
cd /home/user/Projects/rustynail
J=bench/results/session-2026-12-05b
export PATH="$HOME/.cargo/bin:$PATH"; export CARGO_BUILD_JOBS=4
V=$HOME/.cache/rnnb; mkdir -p $V/logs $V/bin-9/{p55,g55,p54,g54}
for spec in "p55 --no-pgo" "p54 --no-pgo --lua54" "g55" "g54 --lua54"; do
 set -- $spec; o=$1; shift
 nice -n 10 taskset -c 2-7 scripts/release-build.sh "$@" --out $V/dist-9-$o > $V/logs/rel-9-$o.log 2>&1 </dev/null || { echo "BUILD FAIL $o" >> $J/status.txt; exit 1; }
 cp $V/dist-9-$o/rnlua $V/bin-9/$o/rnlua
done
echo builds-ok >> $J/status.txt
