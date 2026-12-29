#!/usr/bin/env python3
"""Section 134C.0: the compile microbenchmark, ours against LuaJIT (scripts/cmicro.sh drives it).

  cmicro.py ours  PHASE_LOG                    -> one line: recordings, IR, compile instructions, per IR / per recording
  cmicro.py lj    DUMP STAT GRP_FILE SYMFILE   -> one line: traces, IR, compile instructions (perf groups scaled to the stat total)
  cmicro.py ljgrp PERF_DATA SYMFILE            -> "group samples total" lines (one perf.data of LuaJIT, grouped by source file)
"""
import re
import subprocess
import sys


def ours(log):
    txt = open(log, errors="replace").read()
    m = re.search(r"^\[trace\] phases \(Minstr/calls\): (.*)$", txt, re.M)
    if not m:
        print("no phase line")
        return
    ph = {}
    for k, v, c in re.findall(r"(\w+) ([0-9.]+)/(\d+)", m.group(1)):
        ph[k] = (float(v), int(c))
    ins = int(re.search(r"sizes ins (\d+)", m.group(1)).group(1))
    snaps = int(re.search(r" snaps (\d+)", m.group(1)).group(1))
    rec = ph["rec_step"][0] + ph["rec_start"][0]
    steps = ph["rec_step"][1]
    pipe = ph["pipeline"][0]
    stub = ph["lazystub"][0]
    n = ph["pipeline"][1]
    comp = rec + pipe + stub
    print(
        "ours  traces=%d ir=%d (%.1f/trace) snaps=%d steps=%d | rec=%.2fM pipe=%.2fM stubs=%.2fM compile=%.2fM | "
        "per IR %.0f (rec %.0f pipe %.0f) per step(rec) %.0f per trace %.0fk"
        % (n, ins, ins / max(n, 1), snaps, steps, rec, pipe, stub, comp, comp * 1e6 / max(ins, 1), rec * 1e6 / max(ins, 1),
           pipe * 1e6 / max(ins, 1), rec * 1e6 / max(steps, 1), comp * 1e3 / max(n, 1))
    )


ANSI = re.compile(r"\x1b\[[0-9;]*m")
EXIT = {"lj_trace_exit", "lj_snap_restore", "lj_vm_exit_handler", "lj_vm_exit_interp"}


def grp_of(sym, f):
    if sym in EXIT:
        return "exit"
    if f in ("lj_record.c", "lj_ffrecord.c", "lj_crecord.c"):
        return "record"
    if f.startswith("lj_opt_") or f in ("lj_ir.c", "lj_snap.c"):
        return "opt"
    if f in ("lj_asm.c", "lj_asm_x86.h", "lj_emit_x86.h", "lj_mcode.c"):
        return "asm"
    if f == "lj_trace.c":
        return "mgmt"
    return "other"


def symfile(path):
    d = {}
    for line in open(path):
        a = line.split()
        if a:
            d[a[0]] = a[1] if len(a) > 1 else ""
    return d


def ljgrp(data, sf):
    f2 = symfile(sf)
    out = subprocess.run(["perf", "report", "-i", data, "--no-children", "--sort", "sym", "--stdio", "-F", "sample,sym", "-q"],
                         capture_output=True, text=True).stdout
    g = {}
    tot = 0
    for line in out.splitlines():
        m = re.match(r"\s*(\d+)\s+\[(.)\]\s+(\S+)", line)
        if not m:
            continue
        n = int(m.group(1))
        s = m.group(3)
        tot += n
        k = "other" if m.group(2) != "." else grp_of(s, f2.get(s, ""))
        g[k] = g.get(k, 0) + n
    for k in ("record", "opt", "asm", "mgmt", "exit", "other"):
        print(k, g.get(k, 0), tot)


def lj(dump, stat, grp, sf):
    start = stop = abort = bc = ir = 0
    sec = None
    for line in open(dump, errors="replace"):
        line = ANSI.sub("", line)
        if line.startswith("---- TRACE"):
            if " start " in line:
                start += 1
                sec = "bc"
            elif " stop " in line:
                stop += 1
                sec = None
            elif " abort " in line:
                abort += 1
                sec = None
            elif line.rstrip().endswith(" IR"):
                sec = "ir"
            else:
                sec = None
            continue
        if re.match(r"^\d{4} ", line):
            if sec == "bc":
                bc += 1
            elif sec == "ir" and not line.startswith("0000"):
                ir += 1
    tot = 0.0
    for line in open(stat):
        if "instructions" in line:
            tot = float(line.split(",")[0])
    g = {}
    T = 0
    for line in open(grp):
        a = line.split()
        g[a[0]] = g.get(a[0], 0) + int(a[1])
        if a[0] == "record":
            T += int(a[2])

    def M(k):
        return g.get(k, 0) / max(T, 1) * tot / 1e6

    rec, opt, asm, mg = M("record"), M("opt"), M("asm"), M("mgmt")
    comp = rec + opt + asm + mg
    print(
        "luajit traces=%d ir=%d (%.1f/trace) aborts=%d bc=%d | rec=%.2fM opt=%.2fM asm=%.2fM mgmt=%.2fM compile=%.2fM total=%.1fM | "
        "per IR %.0f (rec %.0f opt+asm %.0f) per bc(rec) %.0f per trace %.0fk [samples %d]"
        % (stop, ir, ir / max(stop, 1), abort, bc, rec, opt, asm, mg, comp, tot / 1e6, comp * 1e6 / max(ir, 1), rec * 1e6 / max(ir, 1),
           (opt + asm) * 1e6 / max(ir, 1), rec * 1e6 / max(bc, 1), comp * 1e3 / max(stop, 1), T)
    )


if __name__ == "__main__":
    if sys.argv[1] == "ours":
        ours(sys.argv[2])
    elif sys.argv[1] == "lj":
        lj(*sys.argv[2:6])
    elif sys.argv[1] == "ljgrp":
        ljgrp(sys.argv[2], sys.argv[3])
