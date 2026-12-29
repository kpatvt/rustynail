#!/usr/bin/env python3
"""Benchmark runner for bench/clx comparing rustynail (rnlua), LuaJIT, and standard PUC Lua.

Usage:
  python3 bench/clx/run.py [--runs 5] [--cpu 4] [--out bench/clx] [--only prog1,prog2]

Method:
  - Runs each program in a temporary working directory containing symlinks to bench/clx/*
    plus a generated fasta-output-20000.txt (required by knucleotide.lua and regexdna.lua).
  - Equal-length binary symlink paths and equal-length env vars (RUSTYNAIL_SEED=0 + padding)
    for rnlua columns so path/env length does not skew trace formation.
  - Verifies stdout of every engine against standard PUC Lua 5.5 before timing.
  - Runs RUNS interleaved executions per program (rotating column order each run), pinned to
    a single CPU via taskset under `perf stat -e cycles:u,instructions:u` with an 8 GB
    virtual-memory cap and per-run timeout.
  - Writes raw data to <out>/results.json and formatted tables to <out>/RESULTS.md.
"""

import argparse
import datetime
import json
import math
import os
import re
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))

PROGS = [
    "3ddist",
    "ackermann",
    "arraysum",
    "binarytrees",
    "bubble",
    "canada",
    "coro",
    "fannkuchredux",
    "fasta",
    "fib",
    "hashtable",
    "json",
    "knucleotide",
    "life",
    "mandelbrot",
    "nbody",
    "pi",
    "ray",
    "realworld",
    "regexdna",
    "sieve",
    "skynet",
    "spectralnorm",
]

STARTUP_PROG = "warmup"

LJ_VARIANTS = {
    "binarytrees": "binarytrees_luajit",
    "fasta": "fasta_luajit",
    "mandelbrot": "mandelbrot_luajit",
}

PROG_NOTES = {
    "3ddist": "8M math.sqrt loop, modulo coords",
    "ackermann": "deep recursion ackermann(3, 9)",
    "arraysum": "15M integer array fill + sum",
    "binarytrees": "GC allocation tree stress (N=14)",
    "bubble": "O(N^2) bubble sort of 5,000 ints",
    "canada": "dkjson decode 2.25 MB GeoJSON + walk",
    "coro": "5M coroutine yield/resume",
    "fannkuchredux": "permutation flips (N=10)",
    "fasta": "DNA sequence generator (N=200k)",
    "fib": "recursive fib(34)",
    "hashtable": "500k string-key insert + lookup",
    "json": "recursive string-concat JSON encode (11k)",
    "knucleotide": "substring frequency hash + sort",
    "life": "Game of Life 40x20, 1200 gens",
    "mandelbrot": "Mandelbrot 600x600 float + bitwise",
    "nbody": "N-body physics (N=100k)",
    "pi": "4M Monte Carlo Pi (math.fmod)",
    "ray": "recursive sphere raytracer (256x256)",
    "realworld": "mixed tokenizer/AST/GC/table/string suite",
    "regexdna": "Lua pattern match/gmatch/gsub",
    "sieve": "Sieve of Eratosthenes up to 8M",
    "skynet": "1M coroutine spawn tree",
    "spectralnorm": "dense matrix-vector multiply (N=500)",
}

NUM_RE = re.compile(r"[-+]?(?:\d+\.?\d*|\.\d+)(?:[eE][-+]?\d+)?")


def numeq(a: str, b: str, rtol: float = 1e-9) -> bool:
    """True if two strings match up to numeric formatting (e.g. Lua 5.5 int/float vs LuaJIT double)."""
    pa, pb = NUM_RE.split(a), NUM_RE.split(b)
    if pa != pb:
        return False
    na, nb = NUM_RE.findall(a), NUM_RE.findall(b)
    if len(na) != len(nb):
        return False
    for xa, xb in zip(na, nb):
        if xa == xb:
            continue
        try:
            fa, fb = float(xa), float(xb)
        except ValueError:
            return False
        if not math.isclose(fa, fb, rel_tol=rtol, abs_tol=1e-12):
            return False
    return True


def geomean(xs):
    vals = [x for x in xs if x is not None and x > 0]
    if not vals:
        return float("nan")
    return math.exp(sum(math.log(x) for x in vals) / len(vals))


def find_lua55():
    for cand in (
        os.path.join(ROOT, "ref/55/build-seed0/lua"),
        os.path.join(ROOT, "ref/55/build/lua"),
        shutil.which("lua"),
    ):
        if cand and os.path.isfile(cand) and os.access(cand, os.X_OK):
            return cand
    return None


def get_version(bin_path, args):
    try:
        p = subprocess.run(
            [bin_path] + args,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            stdin=subprocess.DEVNULL,
            timeout=5,
        )
        lines = [ln.strip() for ln in p.stdout.decode(errors="replace").splitlines() if ln.strip()]
        for ln in lines:
            if ln.startswith("rnlua "):
                return ln
        return lines[0] if lines else "unknown"
    except Exception:
        return "unknown"


def get_cpu_model():
    try:
        with open("/proc/cpuinfo") as f:
            for line in f:
                if line.startswith("model name"):
                    return line.split(":", 1)[1].strip()
    except OSError:
        pass
    return "unknown"


def get_git_head():
    try:
        p = subprocess.run(
            ["git", "rev-parse", "--short", "HEAD"],
            cwd=ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        return p.stdout.strip() or "unknown"
    except Exception:
        return "unknown"


def make_preexec(cpu, mem_bytes=8 * 1024 * 1024 * 1024):
    def _setup():
        os.sched_setaffinity(0, {cpu})
        resource.setrlimit(resource.RLIMIT_AS, (mem_bytes, mem_bytes))
    return _setup


def verify_once(cmd, cwd, cpu, env, timeout_s=120):
    """Run one pinned execution capturing stdout/stderr for output verification."""
    try:
        p = subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            stdin=subprocess.DEVNULL,
            preexec_fn=make_preexec(cpu),
            timeout=timeout_s,
        )
    except subprocess.TimeoutExpired:
        return -9, b"", "timeout"
    return p.returncode, p.stdout, p.stderr.decode(errors="replace")[-300:]


def run_perf_once(cmd, cwd, cpu, env, timeout_s=120):
    """Run one pinned execution under perf stat (cycles:u, instructions:u) with stdout/stderr discarded."""
    with tempfile.NamedTemporaryFile("r", suffix=".perf") as pf:
        wrapped = [
            "perf", "stat", "-x,", "-o", pf.name,
            "-e", "cycles:u,instructions:u", "--",
        ] + cmd
        timed_out = [False]
        p = subprocess.Popen(
            wrapped,
            cwd=cwd,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            stdin=subprocess.DEVNULL,
            preexec_fn=make_preexec(cpu),
        )
        def _kill():
            timed_out[0] = True
            try:
                p.kill()
            except OSError:
                pass
        tm = threading.Timer(timeout_s, _kill)
        tm.start()
        try:
            rc = p.wait()
        finally:
            tm.cancel()
        if timed_out[0]:
            return -9, {}
        counters = {}
        for line in pf.read().splitlines():
            fld = line.split(",")
            if len(fld) > 2 and fld[0].isdigit():
                counters[fld[2].split(":")[0]] = int(fld[0])
        return rc, counters


def run_wall_once(cmd, cwd, cpu, env, timeout_s=120):
    """Run one pinned direct execution measuring wall-clock time (no perf/shell wrapper, blocking waitpid)."""
    timed_out = [False]
    t0 = time.perf_counter()
    p = subprocess.Popen(
        cmd,
        cwd=cwd,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        stdin=subprocess.DEVNULL,
        preexec_fn=make_preexec(cpu),
    )
    def _kill():
        timed_out[0] = True
        try:
            p.kill()
        except OSError:
            pass
    tm = threading.Timer(timeout_s, _kill)
    tm.start()
    try:
        rc = p.wait()
    finally:
        tm.cancel()
    wall = time.perf_counter() - t0
    return (-9 if timed_out[0] else rc), wall


def format_ratio(r):
    if r is None or math.isnan(r):
        return "-"
    return f"{r:.2f}x"


def write_report(data, out_md):
    cols = data["engines"]
    has_pgo = "rnlua_pgo" in cols
    has_int = "rnlua_int" in cols
    progs = data["programs"]
    startup = data.get("startup", {})

    def metric(p, eng, key):
        e = progs[p].get(eng, {})
        vals = e.get(key)
        return min(vals) if vals else None

    def ratio(p, num_eng, den_eng, key):
        a = metric(p, num_eng, key)
        b = metric(p, den_eng, key)
        if a and b:
            return a / b
        return None

    lines = []
    lines.append("# `bench/clx` Benchmark Results: Rustynail vs LuaJIT vs Standard Lua 5.5")
    lines.append("")
    lines.append(f"- **Date**: {data['date']}")
    lines.append(f"- **Commit**: `{data['git_head']}`")
    lines.append(f"- **CPU**: {data['cpu_model']} (pinned to CPU {data['cpu']} via `sched_setaffinity`)")
    lines.append(
        f"- **Method**: min of {data['runs']} interleaved runs per program (column order rotated per run), "
        f"`perf stat -e cycles:u,instructions:u` for hardware counters + separate direct wall-clock pass "
        f"(no `perf` wrapper overhead, `stdout`/`stderr` to `/dev/null`), `RUSTYNAIL_SEED=0`, equal-length "
        f"binary/env padding for Rustynail columns, 8 GiB `RLIMIT_AS` cap."
    )
    lines.append("- **Engines**:")
    for eng, meta in cols.items():
        lines.append(f"  - `{eng}`: {meta['version']} (`{meta['path']}`)")
    lines.append(
        "- **Programs**: 23 standalone benchmarks in `bench/clx/` (`warmup.lua` is reported separately as startup; "
        "`dkjson.lua`, `run_load_shim.lua`, and `canada.json` are library/helper/data files). "
        "LuaJIT uses the provided `*_luajit.lua` variants for `binarytrees`, `fasta`, and `mandelbrot` (marked `*`), "
        "since LuaJIT 2.1 lacks Lua 5.3+ `<<`, `|`, and `//` operators. "
        "`fasta-output-20000.txt` is generated via `fasta.lua` (`N=20000`) for `knucleotide` and `regexdna`."
    )
    lines.append("")

    # Headline summary
    lines.append("## Headline Summary (23 programs, geometric mean)")
    lines.append("")
    lines.append("Ratios are **engine / baseline** (below `1.00x` means the row engine is faster; e.g., `0.25x` = 4x faster).")
    lines.append("")
    lines.append("| Engine | vs LuaJIT 2.1 (cycles) | vs LuaJIT 2.1 (wall) | vs Lua 5.5 (cycles) | vs Lua 5.5 (wall) | vs Lua 5.5 (instr) |")
    lines.append("|---|---:|---:|---:|---:|---:|")

    summary_order = ["rnlua"]
    if has_pgo:
        summary_order.append("rnlua_pgo")
    if has_int:
        summary_order.append("rnlua_int")
    summary_order.extend(["luajit", "lua55"])

    labels = {
        "rnlua": "Rustynail 5.5 (plain, JIT on)",
        "rnlua_pgo": "Rustynail 5.5 (PGO, JIT on)",
        "rnlua_int": "Rustynail 5.5 (JIT off / interpreter)",
        "luajit": "LuaJIT 2.1 (JIT on)",
        "lua55": "Standard Lua 5.5.1 (PUC)",
    }

    for eng in summary_order:
        if eng not in cols:
            continue
        r_lj_c = geomean([ratio(p, eng, "luajit", "cyc") for p in PROGS])
        r_lj_w = geomean([ratio(p, eng, "luajit", "wall") for p in PROGS])
        r_l5_c = geomean([ratio(p, eng, "lua55", "cyc") for p in PROGS])
        r_l5_w = geomean([ratio(p, eng, "lua55", "wall") for p in PROGS])
        r_l5_i = geomean([ratio(p, eng, "lua55", "ins") for p in PROGS])
        lines.append(
            f"| {labels[eng]} | {format_ratio(r_lj_c)} | {format_ratio(r_lj_w)} | "
            f"{format_ratio(r_l5_c)} | {format_ratio(r_l5_w)} | {format_ratio(r_l5_i)} |"
        )
    lines.append("")

    # Quick bullet highlights
    rn_vs_lua = geomean([ratio(p, "rnlua", "lua55", "cyc") for p in PROGS])
    rn_vs_lj = geomean([ratio(p, "rnlua", "luajit", "cyc") for p in PROGS])
    lines.append(
        f"- **Rustynail (plain) vs Standard Lua 5.5**: **{1.0 / rn_vs_lua:.2f}x faster** "
        f"(geomean `{rn_vs_lua:.3f}` cycles; faster on {sum(1 for p in PROGS if (ratio(p, 'rnlua', 'lua55', 'cyc') or 9) < 1)}/{len(PROGS)} programs)."
    )
    if has_pgo:
        pgo_vs_lua = geomean([ratio(p, "rnlua_pgo", "lua55", "cyc") for p in PROGS])
        pgo_vs_lj = geomean([ratio(p, "rnlua_pgo", "luajit", "cyc") for p in PROGS])
        lines.append(
            f"- **Rustynail (PGO) vs Standard Lua 5.5**: **{1.0 / pgo_vs_lua:.2f}x faster** "
            f"(geomean `{pgo_vs_lua:.3f}` cycles; faster on {sum(1 for p in PROGS if (ratio(p, 'rnlua_pgo', 'lua55', 'cyc') or 9) < 1)}/{len(PROGS)} programs)."
        )
        lines.append(
            f"- **Rustynail vs LuaJIT 2.1**: plain `{rn_vs_lj:.3f}` cycles, PGO `{pgo_vs_lj:.3f}` cycles "
            f"(PGO faster than LuaJIT on {sum(1 for p in PROGS if (ratio(p, 'rnlua_pgo', 'luajit', 'cyc') or 9) < 1)}/{len(PROGS)} programs)."
        )
    else:
        lines.append(
            f"- **Rustynail vs LuaJIT 2.1**: plain `{rn_vs_lj:.3f}` cycles "
            f"(faster than LuaJIT on {sum(1 for p in PROGS if (ratio(p, 'rnlua', 'luajit', 'cyc') or 9) < 1)}/{len(PROGS)} programs)."
        )
    if has_int:
        jit_gain = geomean([ratio(p, "rnlua", "rnlua_int", "cyc") for p in PROGS])
        lines.append(
            f"- **Rustynail JIT speedup** (`rnlua` vs `RUSTYNAIL_JIT=off`): **{1.0 / jit_gain:.2f}x faster** (geomean `{jit_gain:.3f}` cycles)."
        )
    lines.append("")

    # Per-program cycles table
    lines.append("## Per-Program Results: CPU Cycles (`cycles:u`, min of " + str(data["runs"]) + " runs)")
    lines.append("")
    lines.append("Lower is better. Ratios `< 1.00x` mean Rustynail is faster. `*` = LuaJIT uses `*_luajit.lua` variant.")
    lines.append("")
    if has_pgo:
        lines.append("| Program | rnlua plain (Mcyc) | rnlua PGO (Mcyc) | LuaJIT (Mcyc) | Lua 5.5 (Mcyc) | plain / LuaJIT | PGO / LuaJIT | PGO / Lua 5.5 | Notes |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---|")
    else:
        lines.append("| Program | rnlua plain (Mcyc) | LuaJIT (Mcyc) | Lua 5.5 (Mcyc) | plain / LuaJIT | plain / Lua 5.5 | Notes |")
        lines.append("|---|---:|---:|---:|---:|---:|---|")

    for p in PROGS:
        c_rn = metric(p, "rnlua", "cyc")
        c_pgo = metric(p, "rnlua_pgo", "cyc") if has_pgo else None
        c_lj = metric(p, "luajit", "cyc")
        c_l5 = metric(p, "lua55", "cyc")
        star = "*" if p in LJ_VARIANTS else ""
        note = PROG_NOTES.get(p, "")
        if has_pgo:
            lines.append(
                f"| `{p}`{star} | {c_rn/1e6:.1f} | {c_pgo/1e6:.1f} | {c_lj/1e6:.1f} | {c_l5/1e6:.1f} | "
                f"{format_ratio(ratio(p, 'rnlua', 'luajit', 'cyc'))} | "
                f"{format_ratio(ratio(p, 'rnlua_pgo', 'luajit', 'cyc'))} | "
                f"{format_ratio(ratio(p, 'rnlua_pgo', 'lua55', 'cyc'))} | {note} |"
            )
        else:
            lines.append(
                f"| `{p}`{star} | {c_rn/1e6:.1f} | {c_lj/1e6:.1f} | {c_l5/1e6:.1f} | "
                f"{format_ratio(ratio(p, 'rnlua', 'luajit', 'cyc'))} | "
                f"{format_ratio(ratio(p, 'rnlua', 'lua55', 'cyc'))} | {note} |"
            )
    # Geomean row
    if has_pgo:
        lines.append(
            f"| **Geomean (23)** | — | — | — | — | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua', 'luajit', 'cyc') for p in PROGS]))}** | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua_pgo', 'luajit', 'cyc') for p in PROGS]))}** | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua_pgo', 'lua55', 'cyc') for p in PROGS]))}** | |"
        )
    else:
        lines.append(
            f"| **Geomean (23)** | — | — | — | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua', 'luajit', 'cyc') for p in PROGS]))}** | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua', 'lua55', 'cyc') for p in PROGS]))}** | |"
        )
    lines.append("")

    # Per-program wall-clock table
    lines.append("## Per-Program Results: Wall-Clock Time (ms, min of " + str(data["runs"]) + " runs)")
    lines.append("")
    if has_pgo and has_int:
        lines.append("| Program | rnlua plain (ms) | rnlua PGO (ms) | rnlua JIT off (ms) | LuaJIT (ms) | Lua 5.5 (ms) | PGO / LuaJIT | PGO / Lua 5.5 |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|---:|")
    elif has_pgo:
        lines.append("| Program | rnlua plain (ms) | rnlua PGO (ms) | LuaJIT (ms) | Lua 5.5 (ms) | PGO / LuaJIT | PGO / Lua 5.5 |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|")
    else:
        lines.append("| Program | rnlua plain (ms) | LuaJIT (ms) | Lua 5.5 (ms) | plain / LuaJIT | plain / Lua 5.5 |")
        lines.append("|---|---:|---:|---:|---:|---:|")

    for p in PROGS:
        w_rn = metric(p, "rnlua", "wall")
        w_pgo = metric(p, "rnlua_pgo", "wall") if has_pgo else None
        w_int = metric(p, "rnlua_int", "wall") if has_int else None
        w_lj = metric(p, "luajit", "wall")
        w_l5 = metric(p, "lua55", "wall")
        star = "*" if p in LJ_VARIANTS else ""
        if has_pgo and has_int:
            lines.append(
                f"| `{p}`{star} | {w_rn*1e3:.1f} | {w_pgo*1e3:.1f} | {w_int*1e3:.1f} | "
                f"{w_lj*1e3:.1f} | {w_l5*1e3:.1f} | "
                f"{format_ratio(ratio(p, 'rnlua_pgo', 'luajit', 'wall'))} | "
                f"{format_ratio(ratio(p, 'rnlua_pgo', 'lua55', 'wall'))} |"
            )
        elif has_pgo:
            lines.append(
                f"| `{p}`{star} | {w_rn*1e3:.1f} | {w_pgo*1e3:.1f} | "
                f"{w_lj*1e3:.1f} | {w_l5*1e3:.1f} | "
                f"{format_ratio(ratio(p, 'rnlua_pgo', 'luajit', 'wall'))} | "
                f"{format_ratio(ratio(p, 'rnlua_pgo', 'lua55', 'wall'))} |"
            )
        else:
            lines.append(
                f"| `{p}`{star} | {w_rn*1e3:.1f} | {w_lj*1e3:.1f} | {w_l5*1e3:.1f} | "
                f"{format_ratio(ratio(p, 'rnlua', 'luajit', 'wall'))} | "
                f"{format_ratio(ratio(p, 'rnlua', 'lua55', 'wall'))} |"
            )
    if has_pgo and has_int:
        lines.append(
            f"| **Geomean (23)** | — | — | — | — | — | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua_pgo', 'luajit', 'wall') for p in PROGS]))}** | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua_pgo', 'lua55', 'wall') for p in PROGS]))}** |"
        )
    elif has_pgo:
        lines.append(
            f"| **Geomean (23)** | — | — | — | — | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua_pgo', 'luajit', 'wall') for p in PROGS]))}** | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua_pgo', 'lua55', 'wall') for p in PROGS]))}** |"
        )
    else:
        lines.append(
            f"| **Geomean (23)** | — | — | — | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua', 'luajit', 'wall') for p in PROGS]))}** | "
            f"**{format_ratio(geomean([ratio(p, 'rnlua', 'lua55', 'wall') for p in PROGS]))}** |"
        )
    lines.append("")

    # Startup baseline
    if startup:
        lines.append("## Startup Baseline (`warmup.lua`: `local x = 5`)")
        lines.append("")
        lines.append("| Engine | cycles:u (kcyc, min) | instructions:u (kins, min) | wall (ms, min) |")
        lines.append("|---|---:|---:|---:|")
        for eng in summary_order:
            s = startup.get(eng)
            if not s or not s.get("cyc"):
                continue
            lines.append(
                f"| {labels[eng]} | {min(s['cyc'])/1e3:.1f} | {min(s['ins'])/1e3:.1f} | {min(s['wall'])*1e3:.2f} |"
            )
        lines.append("")

    # Biggest wins and gaps vs LuaJIT
    cmp_eng = "rnlua_pgo" if has_pgo else "rnlua"
    cmp_label = "Rustynail PGO" if has_pgo else "Rustynail plain"
    ranked = sorted(
        [(p, ratio(p, cmp_eng, "luajit", "cyc")) for p in PROGS if ratio(p, cmp_eng, "luajit", "cyc") is not None],
        key=lambda x: x[1],
    )
    lines.append(f"## Largest Wins and Gaps ({cmp_label} vs LuaJIT 2.1, cycles)")
    lines.append("")
    wins = [(p, r) for p, r in ranked if r < 1.0]
    gaps = [(p, r) for p, r in reversed(ranked) if r > 1.0]
    if wins:
        lines.append("- **Faster than LuaJIT**: " + ", ".join(f"`{p}` ({r:.2f}x)" for p, r in wins[:8]))
    if gaps:
        lines.append("- **Slower than LuaJIT**: " + ", ".join(f"`{p}` ({r:.2f}x)" for p, r in gaps[:8]))
    lines.append("")

    # Output verification summary
    lines.append("## Output Verification")
    lines.append("")
    rn_exact = sum(1 for p in PROGS if progs[p].get("rnlua", {}).get("out") == "same")
    lj_same = [p for p in PROGS if progs[p].get("luajit", {}).get("out") == "same"]
    lj_numeq = [p for p in PROGS if progs[p].get("luajit", {}).get("out") == "numeq"]
    lj_diff = [p for p in PROGS if progs[p].get("luajit", {}).get("out") not in ("same", "numeq")]
    lines.append(f"- **Rustynail vs Standard Lua 5.5**: byte-for-byte identical stdout on **{rn_exact}/{len(PROGS)}** programs.")
    lines.append(
        f"- **LuaJIT 2.1 vs Standard Lua 5.5**: exact stdout match on {len(lj_same)}/{len(PROGS)}, "
        f"numerically equivalent (Lua 5.1 double vs Lua 5.5 int/float `tostring` formatting) on {len(lj_numeq)}/{len(PROGS)}"
        + (f" ({', '.join(f'`{p}`' for p in lj_numeq)})" if lj_numeq else "")
        + (f", diffs on {', '.join(lj_diff)}" if lj_diff else "")
        + "."
    )
    lines.append("")
    lines.append("## Reproduce")
    lines.append("")
    lines.append("```sh")
    lines.append("python3 bench/clx/run.py --runs 5 --cpu 4")
    lines.append("```")
    lines.append("")

    with open(out_md, "w") as f:
        f.write("\n".join(lines))


def main():
    ap = argparse.ArgumentParser(description="Run bench/clx benchmarks comparing rnlua, LuaJIT, and PUC Lua.")
    ap.add_argument("--runs", type=int, default=5, help="Number of timed runs per (program, engine) (default: 5)")
    ap.add_argument("--cpu", type=int, default=4, help="CPU core to pin via taskset (default: 4)")
    ap.add_argument("--out", default=HERE, help="Output directory for results.json and RESULTS.md (default: bench/clx)")
    ap.add_argument("--rnlua", default=os.path.join(ROOT, "target/release/rnlua"), help="Path to plain rnlua binary")
    ap.add_argument(
        "--rnlua-pgo",
        default=os.path.join(ROOT, "target/pgo-jit/pgo/release/rnlua"),
        help="Path to PGO rnlua binary (optional)",
    )
    ap.add_argument("--luajit", default=shutil.which("luajit") or "/usr/bin/luajit", help="Path to luajit binary")
    ap.add_argument("--lua55", default=find_lua55(), help="Path to standard PUC Lua 5.5 binary")
    ap.add_argument("--no-int", action="store_true", help="Skip rnlua JIT-off (interpreter) column")
    ap.add_argument("--only", default="", help="Comma-separated subset of programs to run")
    args = ap.parse_args()

    if not os.path.isfile(args.rnlua):
        sys.exit(f"rnlua binary not found at {args.rnlua}; build with: cargo build --release -p rn-cli")
    if not args.luajit or not os.path.isfile(args.luajit):
        sys.exit(f"luajit binary not found at {args.luajit}")
    if not args.lua55 or not os.path.isfile(args.lua55):
        sys.exit("PUC Lua 5.5 binary not found; build with: cargo xtask ref-build --all")

    selected = [p for p in PROGS if not args.only or p in set(args.only.split(","))]

    with tempfile.TemporaryDirectory(prefix="rn_clx_") as workdir:
        # Symlink all files from bench/clx into workdir
        for fn in os.listdir(HERE):
            if fn in ("run.py", "RESULTS.md", "results.json"):
                continue
            os.symlink(os.path.join(HERE, fn), os.path.join(workdir, fn))

        # Generate fasta-output-20000.txt required by knucleotide.lua and regexdna.lua
        fasta_out = os.path.join(workdir, "fasta-output-20000.txt")
        with open(fasta_out, "wb") as fout:
            subprocess.run(
                [args.lua55, "-e", "N=20000", "fasta.lua"],
                cwd=workdir,
                stdout=fout,
                stdin=subprocess.DEVNULL,
                check=True,
            )

        # Create equal-length binary symlink paths for rnlua columns to avoid path-length trace skew
        bindir = os.path.join(workdir, "b")
        os.makedirs(bindir, exist_ok=True)
        raw_engines = [
            ("rnlua", args.rnlua, "rnp", {"RUSTYNAIL_SEED": "0"}, ["--version"]),
        ]
        if args.rnlua_pgo and os.path.isfile(args.rnlua_pgo):
            raw_engines.append(("rnlua_pgo", args.rnlua_pgo, "rng", {"RUSTYNAIL_SEED": "0"}, ["--version"]))
        if not args.no_int:
            raw_engines.append(
                ("rnlua_int", args.rnlua, "rni", {"RUSTYNAIL_SEED": "0", "RUSTYNAIL_JIT": "off"}, ["--version"])
            )
        raw_engines.append(("luajit", args.luajit, "ljt", {}, ["-v"]))
        raw_engines.append(("lua55", args.lua55, "l55", {}, ["-v"]))

        # Pad rnlua envs to equal total byte length
        base_env = dict(os.environ)
        for k in list(base_env.keys()):
            if k.startswith("RUSTYNAIL_"):
                del base_env[k]

        rn_env_lens = [
            sum(len(k) + len(v) + 2 for k, v in extra.items())
            for name, _, _, extra, _ in raw_engines
            if name.startswith("rnlua")
        ]
        max_rn_env = max(rn_env_lens) if rn_env_lens else 0

        engines = []
        engines_meta = {}
        for name, real_path, short_name, extra_env, ver_args in raw_engines:
            link_path = os.path.join(bindir, short_name)
            os.symlink(real_path, link_path)
            e = dict(base_env)
            e.update(extra_env)
            if name.startswith("rnlua"):
                cur_len = sum(len(k) + len(v) + 2 for k, v in extra_env.items())
                e["RUSTYNAIL_PAD"] = "x" * (max_rn_env - cur_len + 8)
            ver = get_version(real_path, ver_args)
            if name == "rnlua_int":
                ver = ver.replace("JIT: on", "JIT: off")
            engines.append((name, link_path, e))
            engines_meta[name] = {"path": os.path.relpath(real_path, ROOT) if real_path.startswith(ROOT) else real_path, "version": ver}

        def script_for(eng_name, prog):
            if eng_name == "luajit" and prog in LJ_VARIANTS:
                return LJ_VARIANTS[prog] + ".lua"
            return prog + ".lua"

        def bench_program(prog, runs, wall_runs=None):
            if wall_runs is None:
                wall_runs = runs
            outs = {}
            res = {name: {"cyc": [], "ins": [], "wall": [], "out": "", "err": ""} for name, _, _ in engines}
            # Warm-up & output verification
            for name, bpath, env in engines:
                rc, so, se = verify_once([bpath, script_for(name, prog)], workdir, args.cpu, env)
                if rc != 0:
                    res[name]["err"] = f"rc{rc}: {se.strip()}"
                else:
                    outs[name] = so
            ref = outs.get("lua55")
            for name, _, _ in engines:
                o = outs.get(name)
                if o is None:
                    continue
                if ref is None:
                    res[name]["out"] = "ok"
                elif o == ref:
                    res[name]["out"] = "same"
                elif numeq(o.decode(errors="replace"), ref.decode(errors="replace")):
                    res[name]["out"] = "numeq"
                else:
                    res[name]["out"] = "diff"
            # Interleaved perf stat runs (cycles:u, instructions:u) with rotated column order
            active = [(n, b, e) for n, b, e in engines if not res[n]["err"]]
            for r in range(runs):
                k = r % len(active)
                for name, bpath, env in active[k:] + active[:k]:
                    rc, counters = run_perf_once([bpath, script_for(name, prog)], workdir, args.cpu, env)
                    if rc != 0:
                        res[name]["err"] = f"perf rc{rc}"
                        continue
                    if "cycles" in counters:
                        res[name]["cyc"].append(counters["cycles"])
                    if "instructions" in counters:
                        res[name]["ins"].append(counters["instructions"])
            # Interleaved direct wall-clock runs (no perf wrapper overhead) with rotated column order
            for r in range(wall_runs):
                k = r % len(active)
                for name, bpath, env in active[k:] + active[:k]:
                    rc, wall = run_wall_once([bpath, script_for(name, prog)], workdir, args.cpu, env)
                    if rc != 0:
                        res[name]["err"] = f"wall rc{rc}"
                        continue
                    res[name]["wall"].append(round(wall, 6))
            return res

        # Brief spin on pinned CPU to wake boost clocks before first measurement
        subprocess.run(
            [sys.executable, "-c", "import time; t=time.monotonic()\nwhile time.monotonic()-t<0.2: pass"],
            preexec_fn=make_preexec(args.cpu),
            stdin=subprocess.DEVNULL,
        )

        t0 = time.monotonic()
        print(f"Benchmarking {len(selected)} programs + startup ({STARTUP_PROG}) on CPU {args.cpu}, {args.runs} runs each...", flush=True)

        startup_res = bench_program(STARTUP_PROG, args.runs, wall_runs=max(args.runs, 15))
        print(
            f"[{time.monotonic()-t0:5.1f}s] startup({STARTUP_PROG}): "
            + " ".join(f"{n}={min(v['cyc'])/1e3:.0f}k" for n, v in startup_res.items() if v.get("cyc")),
            flush=True,
        )

        prog_results = {}
        for idx, p in enumerate(selected, 1):
            r = bench_program(p, args.runs)
            prog_results[p] = r
            summary = " ".join(
                f"{n}={min(v['cyc'])/1e6:.1f}M({v['out']})" if v.get("cyc") else f"{n}=ERR"
                for n, v in r.items()
            )
            print(f"[{time.monotonic()-t0:5.1f}s {idx:2d}/{len(selected)}] {p:<14} {summary}", flush=True)

    data = {
        "date": datetime.datetime.now().strftime("%Y-%m-%d %H:%M"),
        "git_head": get_git_head(),
        "cpu": args.cpu,
        "cpu_model": get_cpu_model(),
        "runs": args.runs,
        "engines": engines_meta,
        "startup": startup_res,
        "programs": prog_results,
    }

    os.makedirs(args.out, exist_ok=True)
    out_json = os.path.join(args.out, "results.json")
    out_md = os.path.join(args.out, "RESULTS.md")
    with open(out_json, "w") as f:
        json.dump(data, f, indent=1)
    if not args.only:
        write_report(data, out_md)
        print(f"\nWrote {out_json} and {out_md}", flush=True)
    else:
        print(f"\nWrote {out_json} (partial run; RESULTS.md skipped)", flush=True)


if __name__ == "__main__":
    main()
