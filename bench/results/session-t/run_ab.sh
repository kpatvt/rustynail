#!/bin/bash
cd /home/user/Projects/rustynail/bench/results/session-t
unset RUSTYNAIL_JIT_TRACE_LIMITS
V=$HOME/.cache/rnnb
python3 ab.py rerun_plain.json 8 15 flag_plain.txt "prev=$V/b5a/p55/rnlua" "new=$V/bin-t/p55/rnlua" > rerun_plain.log 2>&1 </dev/null
python3 ab.py rerun_pgo.json 8 15 flag_pgo.txt "prev=$V/b5a/g55/rnlua" "new=$V/bin-t/g55/rnlua" > rerun_pgo.log 2>&1 </dev/null
echo rerun-done >> status.txt
python3 ab.py headfit.json 8 11 all.txt "hf0=$V/bin-t/p55/rnlua" "hf3=$V/bin-t/p55/rnlua,RUSTYNAIL_JIT_TRACE_LIMITS=headfit=3" > headfit.log 2>&1 </dev/null
echo headfit-done >> status.txt
