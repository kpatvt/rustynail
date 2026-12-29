#!/bin/bash
cd /home/user/Projects/rustynail
J=bench/results/session-w
CPUS=4 RUNS=9 SPIN_MS=300 SETS=corpus,corpus2/dev,corpus2/heldout,awfy,programs,jit-trace,lib,apps,real OUT=$PWD/$J/lj.json \
 COLS='puc=/home/user/Projects/rustynail/ref/55/build-seed0/lua;lj=/usr/bin/luajit;ljoff=/usr/bin/luajit -joff' \
 systemd-run --user --scope -q -p MemoryMax=12G -p MemorySwapMax=0 timeout 10000 python3 scripts/bench_session.py > $J/lj.log 2>&1 </dev/null
echo lj-done >> $J/status.txt
