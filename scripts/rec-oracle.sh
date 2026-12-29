#!/usr/bin/env bash
# Section 114C: the recorder oracle. Runs each program with two binaries (or one binary and two limits strings; give paths of equal length
# and limits strings of equal length: trace formation depends on both) with RUSTYNAIL_JIT_RECDUMP and ASLR off, and compares the recorded IR
# of every recording (addresses normalised) and the outputs. One line per program.
#   scripts/rec-oracle.sh BIN_A LIMITS_A BIN_B LIMITS_B prog.lua [prog.lua ...]
# Env: ORACLE_KEEP=dir (keep the dumps), ORACLE_TIMEOUT (default 300), ORACLE_SHOW (diff lines shown, default 10).
set -uo pipefail
bins=("$1" "$3")
lims=("$2" "$4")
shift 4
tmp=$(mktemp -d)
keep=${ORACLE_KEEP:-}
bad=0
for p in "$@"; do
    d=$(dirname "$p")
    f=$(basename "$p")
    for v in 0 1; do
        rm -f "$tmp/$v.txt"
        (cd "$d" && RUSTYNAIL_SEED=0 RUSTYNAIL_JIT_RECDUMP="$tmp/$v.txt" RUSTYNAIL_JIT_TRACE_LIMITS="${lims[$v]}" \
            systemd-run --user --scope -q -p MemoryMax=8G -p MemorySwapMax=0 timeout "${ORACLE_TIMEOUT:-300}" \
            setarch -R "${bins[$v]}" "$f" </dev/null >"$tmp/$v.out" 2>&1)
        echo "exit $?" >>"$tmp/$v.out"
        touch "$tmp/$v.txt"
        sed -E -i 's/0x[0-9a-f]+/0xA/g' "$tmp/$v.txt" "$tmp/$v.out"
    done
    n=$(grep -c '^== ' "$tmp/0.txt")
    if cmp -s "$tmp/0.txt" "$tmp/1.txt" && cmp -s "$tmp/0.out" "$tmp/1.out"; then
        echo "SAME $p ($n recordings)"
    else
        bad=1
        echo "DIFF $p ($n recordings): $(diff "$tmp/0.txt" "$tmp/1.txt" | grep -c '^[<>]') dump lines, output $(cmp -s "$tmp/0.out" "$tmp/1.out" && echo same || echo differs)"
        diff "$tmp/0.txt" "$tmp/1.txt" | head -"${ORACLE_SHOW:-10}"
    fi
    if [ -n "$keep" ]; then
        mkdir -p "$keep"
        cp "$tmp/0.txt" "$keep/$(echo "$p" | tr / _).0.txt"
        cp "$tmp/1.txt" "$keep/$(echo "$p" | tr / _).1.txt"
    fi
done
rm -rf "$tmp"
exit $bad
