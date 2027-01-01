//! Section 77.7 programs (`retf` bits 4-7). Kept out of `PROGS`: its `pcall` / `error` case uses a helper the emulator modes of
//! `twins_emulator_modes` do not model (`emuverify: unexpected helper`, also with `retf=3`).

use super::progs::Prog;

pub const S77_PROGS: &[Prog] = &[
    Prog {
        name: "s77_rself",
        small: true,
        // the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s77_rself.lua"),
    },
    Prog {
        name: "s77_tflat",
        small: true,
        // section 77.14 (`t1g` bit 2): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s77_tflat.lua"),
    },
    Prog {
        name: "s77_polyhead",
        small: true,
        // section 77.17 (`polyhead`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s77_polyhead.lua"),
    },
    Prog {
        name: "s82_pfam",
        small: true,
        // section 82.1 (`pfam`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s82_pfam.lua"),
    },
    Prog {
        name: "s86_tailf",
        small: true,
        // section 86.1 (TAILF, `retf` bit 10): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s86_tailf.lua"),
    },
    Prog {
        name: "s101_tailf0",
        small: true,
        // section 101.1 (`tailf0`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s101_tailf0.lua"),
    },
    Prog {
        name: "s102_gmtid",
        small: true,
        // section 102.2 (`gmtid`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s102_gmtid.lua"),
    },
    Prog {
        name: "s111_farr",
        small: true,
        // section 111A-L (`farr`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s111_farr.lua"),
    },
    Prog {
        name: "s116_farr",
        small: true,
        // section 116.4 (`farr` on by default: granted at array growth, clears after helper calls, `farrdup`): the vm-corpus program
        src: include_str!("../../../../tests/vm/s116_farr.lua"),
    },
    Prog {
        name: "s122b_gcphase",
        small: true,
        // section 122B.1 (`gcdefer` bits, `recq` on in a process): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s122b_gcphase.lua"),
    },
    Prog {
        name: "s127b_fnfam",
        small: true,
        // section 127B.1 (`pfam` bit 6): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s127b_fnfam.lua"),
    },
    Prog {
        name: "s129b_closrec",
        small: true,
        // section 129B.1 (`closrec`): closure factories inlined into hot loops: the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s129b_closrec.lua"),
    },
    Prog {
        name: "s131b_retf",
        small: true,
        // section 131B.1 (`retf` bits 13 / 14): function-entry side traces that pop into the caller: the vm-corpus program
        src: include_str!("../../../../tests/vm/s131b_retf.lua"),
    },
    Prog {
        name: "s131b_hdrbar",
        small: true,
        // section 131B.2 (`hdrbar` bit 4): peels across barriers declined before they are built, and remembered per head: the vm-corpus program
        src: include_str!("../../../../tests/vm/s131b_hdrbar.lua"),
    },
    Prog {
        name: "s221_small",
        small: true,
        // section 221 (`hdrbar` bit 5): which small loops keep their peel across barriers: the vm-corpus program
        src: include_str!("../../../../tests/vm/s221_small.lua"),
    },
    Prog {
        name: "s221_reflush",
        small: true,
        // section 221 (`hdrbar` bit 5): a flushed head is not exempted again: the vm-corpus program
        src: include_str!("../../../../tests/vm/s221_reflush.lua"),
    },
    Prog {
        name: "s221_gmatch",
        small: true,
        // section 221 (`hdrbar` bit 5): which small loops keep their peel across barriers: the vm-corpus program
        src: include_str!("../../../../tests/vm/s221_gmatch.lua"),
    },
    Prog {
        name: "s129b_fnloop",
        small: true,
        // section 129B.1 (`sidefnh`, `fnineff`): loops that start a function, left by a `return` at every call: the vm-corpus program
        src: include_str!("../../../../tests/vm/s129b_fnloop.lua"),
    },
    Prog {
        name: "s124b_lazyside",
        small: true,
        // section 124B.1 (a lazy-aware side trace of a parent that is not starts its own region): the vm-corpus program
        src: include_str!("../../../../tests/vm/s124b_lazyside.lua"),
    },
    Prog {
        name: "s111_lib",
        small: true,
        // section 111A-L (`streqx`, `bhcall`, `prunenil`, `caseid`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s111_lib.lua"),
    },
    Prog {
        name: "r111_tlpred",
        small: true,
        src: include_str!("../../../../tests/vm/r111_tlpred.lua"),
    },
    Prog {
        name: "s110_cloopsp",
        small: true,
        src: include_str!("../../../../tests/vm/s110_cloopsp.lua"),
    },
    Prog {
        name: "s111_sinkdead",
        small: true,
        // section 111A.3 (`sinkdead`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s111_sinkdead.lua"),
    },
    Prog {
        name: "s185_sinkdead_live",
        small: true,
        // section 185AT (`sinkdead`): sunk tables named by a live slot and a dead one at the same exit (the vm-corpus program)
        src: include_str!("../../../../tests/vm/s185_sinkdead_live.lua"),
    },
    Prog {
        name: "s111_sinkphi",
        small: true,
        // section 111A.5 (`sinkphi`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s111_sinkphi.lua"),
    },
    Prog {
        name: "s111_hdrbar",
        small: true,
        // section 111A.4 (`hdrbar`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s111_hdrbar.lua"),
    },
    Prog {
        name: "s111_bhtbar",
        small: true,
        // section 111B.8 (`budhoist` bit 1): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s111_bhtbar.lua"),
    },
    Prog {
        name: "s111_recx",
        small: true,
        // section 111B.6 (`recx`, `topstub`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s111_recx.lua"),
    },
    Prog {
        name: "s102_cloopmv",
        small: true,
        // section 102.3 (`cloop` bit 1): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s102_cloopmv.lua"),
    },
    Prog {
        name: "s108_numwiden",
        small: true,
        // section 108.1 (`numwiden`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s108_numwiden.lua"),
    },
    Prog {
        name: "s108_numwiden_rt",
        small: true,
        // section 108.1 (`numwiden`): raytrace at a small size plus the dynamic-number corner shapes (vm corpus too)
        src: include_str!("../../../../tests/vm/s108_numwiden_rt.lua"),
    },
    Prog {
        name: "s136q_snappol",
        small: true,
        // section 136Q.3 (`snappol`): re-executed steps between a merged snapshot and its guard (vm corpus too)
        src: include_str!("../../../../tests/vm/s136q_snappol.lua"),
    },
    Prog {
        name: "s151_tbar_dedupe",
        small: true,
        // section 151B.1 (`tbardedupe`): repeated barriers between collector steps (vm corpus too)
        src: include_str!("../../../../tests/vm/s151_tbar_dedupe.lua"),
    },
    Prog {
        name: "s151_tbar_count",
        small: true,
        // section 151B.1 (`tbardedupe`): the barrier shape of one loop (vm corpus too)
        src: include_str!("../../../../tests/vm/s151_tbar_count.lua"),
    },
    Prog {
        name: "s108_sidestop",
        small: true,
        // section 108.3 (`sidestop`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s108_sidestop.lua"),
    },
    Prog {
        name: "s104_abpred",
        small: true,
        // section 104.1 (`abpred`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s104_abpred.lua"),
    },
    Prog {
        name: "s104_tickjit",
        small: true,
        // section 104.2 (`tickjit`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s104_tickjit.lua"),
    },
    Prog {
        name: "s105_dynloop",
        small: true,
        // section 105.1 / 105.2 (`loopdebt`, `dynpol` bits 5 / 7): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s105_dynloop.lua"),
    },
    Prog {
        name: "s105_cowrap",
        small: true,
        // section 105.4 (`t1cowrap`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s105_cowrap.lua"),
    },
    Prog {
        name: "co_19_switch",
        small: true,
        // section 118 (`coent`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/co_19_switch.lua"),
    },
    Prog {
        name: "s156j_coswitch",
        small: true,
        // section 156J (`coswitch`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s156j_coswitch.lua"),
    },
    Prog {
        name: "s120d_lfp",
        small: true,
        // section 120D (S3, `lfp`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s120d_lfp.lua"),
    },
    Prog {
        name: "s121d_ic",
        small: true,
        // section 121D (`t1ic`): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s121d_ic.lua"),
    },
    Prog {
        name: "s121d_cosw",
        small: true,
        // section 121D (`coent` bits 10 / 11): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s121d_cosw.lua"),
    },
    Prog {
        name: "s121d_concat",
        small: true,
        // section 121D: the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s121d_concat.lua"),
    },
    Prog {
        name: "jit_concat_const",
        small: true,
        // `CONCAT` of constant strings folded by the recorder: the vm-corpus program
        src: include_str!("../../../../tests/vm/jit_concat_const.lua"),
    },
    Prog {
        name: "s123f_cold",
        small: true,
        // section 123F (`t1exit` bit 3): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s123f_cold.lua"),
    },
    Prog {
        name: "s120d_shift",
        small: true,
        // section 120D (S4, BMI2 shifts): the vm-corpus program, also compared with the reference there
        src: include_str!("../../../../tests/vm/s120d_shift.lua"),
    },
    Prog {
        name: "s111_tnew_pace",
        small: true,
        // section 111A-T: kept out of `PROGS`: its output follows the collector's pace, which the GC stress jobs of the `twins_*` tests change
        src: r####"
-- section 111A-T: the collector's pace with tables allocated by inline trace code: collections come exactly where the interpreter has them
-- (not run under GC stress: the stress modes collect elsewhere by design).
local out = {}
local function P(...) local t = table.pack(...) for i = 1, t.n do t[i] = tostring(t[i]) end out[#out + 1] = table.concat(t, ",") end
-- the weak values that are still there are counted while the loop allocates
local function weak(n)
  local w = setmetatable({}, { __mode = "v" })
  local alive = 0
  for i = 1, n do
    local t = { x = i, y = i }
    w[i % 97 + 1] = t
    if i % 64 == 0 then
      local c = 0
      for k = 1, 97 do if w[k] then c = c + 1 end end
      alive = alive + c
    end
  end
  return alive
end
if _VERSION == "Lua 5.5" then collectgarbage("param", "minormul", 3) end
P(weak(12000))
if _VERSION == "Lua 5.5" then collectgarbage("param", "minormul", 20) end
print(table.concat(out, "\n"))
"####,
    },
];
